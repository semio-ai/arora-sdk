//! The compiled tree against the tree interpreter: two devices, one with each,
//! loaded with the same text and fed the same inputs step after step. Every
//! raw store change, in order, every call a module receives, in order, and
//! every behavior error must be the same.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use super::*;
use arora_behavior::Status;
use arora_types::data::{Key, StateChange};
use arora_types::record::module::frozen::{Function, Parameter};
use arora_types::record::ty::{FrozenOption, FrozenScalar, FrozenTy, PrimitiveKind};
use arora_types::record::{FrozenReference, Version};
use arora_types::value::StructureField;

const PROBE: Uuid = Uuid::from_u128(0x7072_6f62_6500_0000_0000_0000_0000_0001);
const WORK: Uuid = Uuid::from_u128(0x10);
const WORK_ACTIVATED: Uuid = Uuid::from_u128(0x11);
const WORK_DONE: Uuid = Uuid::from_u128(0x12);
const WORK_NEED: Uuid = Uuid::from_u128(0x13);
const HALF: Uuid = Uuid::from_u128(0x20);
const HALF_X: Uuid = Uuid::from_u128(0x21);
const MAYBE: Uuid = Uuid::from_u128(0x30);
const MAYBE_X: Uuid = Uuid::from_u128(0x31);
const BOOM: Uuid = Uuid::from_u128(0x40);
const BOOM_X: Uuid = Uuid::from_u128(0x41);

fn status() -> FrozenTy {
    FrozenTy::FrozenScalar(FrozenScalar {
        reference: FrozenReference {
            id: arora_behavior::STATUS_ENUMERATION_ID,
            version: Version::parse("1.0.0").expect("a valid version"),
        },
    })
}

fn signature(parameters: &[(Uuid, &str, FrozenTy, bool)], return_ty: FrozenTy) -> Function {
    Function {
        parameters: parameters
            .iter()
            .map(|(id, name, ty, mutable)| {
                (
                    *id,
                    Parameter {
                        name: name.to_string(),
                        ty: ty.clone(),
                        mutable: *mutable,
                    },
                )
            })
            .collect(),
        parameter_ordering: parameters.iter().map(|(id, ..)| *id).collect(),
        return_ty,
    }
}

fn arg(call: &Call, id: Uuid) -> Option<Value> {
    call.args
        .iter()
        .find(|field| field.id == id)
        .map(|field| (*field.value).clone())
}

fn generic(message: String) -> CallError {
    CallError::Generic { message }
}

/// The probe module: `work` runs for `need` ticks of an activation, counting
/// them in its mutable `done`; `half` halves an f64; `maybe` fails on an
/// absent optional; `boom` errs above 0.9. Every call is logged.
fn probe(log: Rc<RefCell<Vec<String>>>) -> HostModule {
    let f64_ty = || FrozenTy::from(PrimitiveKind::F64);
    let logged = |log: &Rc<RefCell<Vec<String>>>, call: &Call| {
        log.borrow_mut()
            .push(format!("{} {:?}", call.id, call.args));
    };
    ModuleBuilder::new(PROBE)
        .described_function(
            WORK,
            "work",
            signature(
                &[
                    (
                        WORK_ACTIVATED,
                        "activated",
                        FrozenTy::from(PrimitiveKind::Boolean),
                        false,
                    ),
                    (WORK_DONE, "done", FrozenTy::from(PrimitiveKind::U32), true),
                    (WORK_NEED, "need", f64_ty(), false),
                ],
                status(),
            ),
            {
                let log = log.clone();
                move |call| {
                    logged(&log, &call);
                    let mut done = match arg(&call, WORK_DONE) {
                        Some(Value::U32(done)) => done,
                        _ => 0,
                    };
                    if arg(&call, WORK_ACTIVATED) == Some(Value::Boolean(true)) {
                        done = 0;
                    }
                    done += 1;
                    let need = match arg(&call, WORK_NEED) {
                        Some(Value::F64(need)) => need,
                        other => return Err(generic(format!("work needs an f64, not {other:?}"))),
                    };
                    let status = if f64::from(done) >= need {
                        Status::Success
                    } else {
                        Status::Running
                    };
                    Ok(CallResult {
                        ret: status.into(),
                        mutated: vec![StructureField {
                            id: WORK_DONE,
                            value: Box::new(Value::U32(done)),
                        }],
                    })
                }
            },
        )
        .described_function(
            HALF,
            "half",
            signature(&[(HALF_X, "x", f64_ty(), false)], f64_ty()),
            {
                let log = log.clone();
                move |call| {
                    logged(&log, &call);
                    match arg(&call, HALF_X) {
                        Some(Value::F64(x)) => Ok(CallResult {
                            ret: Value::F64(x / 2.0),
                            mutated: Vec::new(),
                        }),
                        other => Err(generic(format!("half takes an f64, not {other:?}"))),
                    }
                }
            },
        )
        .described_function(
            MAYBE,
            "maybe",
            signature(
                &[(
                    MAYBE_X,
                    "x",
                    FrozenTy::FrozenOption(FrozenOption {
                        element: Box::new(f64_ty()),
                    }),
                    false,
                )],
                status(),
            ),
            {
                let log = log.clone();
                move |call| {
                    logged(&log, &call);
                    let status = match arg(&call, MAYBE_X) {
                        Some(Value::Option(None)) | None => Status::Failure,
                        _ => Status::Success,
                    };
                    Ok(CallResult {
                        ret: status.into(),
                        mutated: Vec::new(),
                    })
                }
            },
        )
        .described_function(
            BOOM,
            "boom",
            signature(&[(BOOM_X, "x", f64_ty(), false)], status()),
            move |call| {
                logged(&log, &call);
                match arg(&call, BOOM_X) {
                    Some(Value::F64(x)) if x > 0.9 => Err(generic(format!("boom at {x}"))),
                    _ => Ok(CallResult {
                        ret: Status::Success.into(),
                        mutated: Vec::new(),
                    }),
                }
            },
        )
        .build()
}

/// A device running `text` with the default interpreter, or the compiled
/// one; its store, its change feed and its probe's log.
fn device(
    text: &str,
    compiled: bool,
) -> (
    Arora,
    SimpleDataStore,
    arora_types::data::Subscription,
    Rc<RefCell<Vec<String>>>,
) {
    let store = SimpleDataStore::new();
    let feed = store.subscribe();
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut builder = Arora::builder()
        .with_data_store(Box::new(store.clone()))
        .with_host_module(probe(log.clone()))
        .with_text(text);
    if compiled {
        builder = builder.with_behavior_interpreter(Box::new(compiled_interpreter()));
    }
    let arora = builder.build().expect("the text loads");
    (arora, store, feed, log)
}

/// xorshift
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn unit(&mut self) -> f64 {
        (self.next() % 10_000) as f64 / 10_000.0
    }

    /// An input: mostly an f64, sometimes absent, another number type, a
    /// bool or NaN.
    fn input(&mut self) -> Option<Value> {
        Some(match self.next() % 20 {
            0 => return None,
            1 => Value::F32(self.unit() as f32),
            2 => Value::Boolean(self.next().is_multiple_of(2)),
            3 => Value::F64(f64::NAN),
            _ => Value::F64(self.unit()),
        })
    }
}

/// Run `text` on both devices for `steps` steps of random inputs, and
/// compare everything they did.
fn same_on_both(text: &str, seed: u64, steps: usize) {
    let (mut interpreted, interpreted_store, interpreted_feed, interpreted_log) =
        device(text, false);
    let (mut compiled, compiled_store, compiled_feed, compiled_log) = device(text, true);
    let mut rng = Rng(seed);
    for step in 0..steps {
        let mut inputs = StateChange::new();
        for key in ["in/a", "in/b", "in/c", "in/flag"] {
            if rng.next().is_multiple_of(3) {
                continue;
            }
            match rng.input() {
                Some(value) => {
                    inputs.set.insert(Key::from(key), Some(value));
                }
                None => {
                    inputs.unset.insert(Key::from(key));
                }
            }
        }
        match rng.next() % 3 {
            0 => {
                inputs
                    .set
                    .insert(Key::from("in/name"), Some(Value::String("hi".into())));
            }
            1 => {
                inputs
                    .set
                    .insert(Key::from("in/name"), Some(Value::String("ho".into())));
            }
            _ => {}
        }
        match rng.next() % 5 {
            0 => {
                inputs.unset.insert(Key::from("in/v"));
            }
            1 => {
                inputs.set.insert(
                    Key::from("in/v"),
                    Some(Value::ArrayF32(vec![rng.unit() as f32])),
                );
            }
            2 => {}
            _ => {
                inputs.set.insert(
                    Key::from("in/v"),
                    Some(Value::ArrayF32((0..3).map(|_| rng.unit() as f32).collect())),
                );
            }
        }
        if key_flag(&mut rng) {
            inputs
                .set
                .insert(Key::from("in/flag"), Some(Value::Boolean(true)));
        }
        interpreted_store
            .write(inputs.clone())
            .expect("write the inputs");
        compiled_store.write(inputs).expect("write the inputs");
        let a = interpreted.step(Duration::from_millis(10));
        let b = compiled.step(Duration::from_millis(10));
        assert_eq!(
            format!("{a:?}"),
            format!("{b:?}"),
            "step {step}: the step's outcome"
        );
        // Each change as text, its keys in order: NaN reads as itself, and
        // an f32 apart from an f64.
        let drain = |feed: &arora_types::data::Subscription| {
            std::iter::from_fn(|| feed.try_recv())
                .map(|change| {
                    let mut set: Vec<String> = change
                        .set
                        .iter()
                        .map(|(key, value)| format!("{} = {value:?}", key.path))
                        .collect();
                    set.sort();
                    let mut unset: Vec<String> =
                        change.unset.iter().map(|key| key.path.clone()).collect();
                    unset.sort();
                    format!("set {set:?} unset {unset:?}")
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            drain(&interpreted_feed),
            drain(&compiled_feed),
            "step {step}: the store's changes"
        );
        assert_eq!(
            *interpreted.behavior_error().borrow(),
            *compiled.behavior_error().borrow(),
            "step {step}: the behavior's error"
        );
        assert_eq!(
            *interpreted_log.borrow(),
            *compiled_log.borrow(),
            "step {step}: the probe's calls"
        );
    }
}

fn key_flag(rng: &mut Rng) -> bool {
    rng.next().is_multiple_of(11)
}

/// Control nodes, stars, retry, timeout, the activation of a module leaf,
/// its mutated state in a local and in a key, detached nodes read by the
/// tree and published to a key, errors from modules and from `is_true`.
const MIXED: &str = r#"parallel
  fallback
    sequence
      is_true(value: greaterthan(lhs: {in/a}, rhs: 0.5f64))
      work(need: 3f64, done: {.n1})
      set_string(variable: {out/mode}, value: "high")
    sequence_star
      maybe(x: {in/b})
      work(need: 2f64, done: {out/count})
      set_string(variable: {out/mode}, value: "low")
  retry(num_attempts: 2i32)
    sequence
      boom(x: {in/c})
      is_true(value: lessthan(lhs: @h._ret, rhs: 0.3f64))
  sequence
    {.sum} = add(operand_0: {in/a}, operand_1: {in/b})
    {out/scaled} = multiply(operand_0: {.sum}, operand_1: 2.0f32)
    {.far} = greaterthan(lhs: {out/scaled}, rhs: 1.5f32)
    is_true(value: {.far})
    {out/pick} = if(cond: {.far}, then: {in/a}, else: {in/c})
  sequence
    set_string(variable: {.said}, value: {in/name})
    equal(a: {.said}, b: "hi")
    set_string(variable: {out/heard}, value: {.said})
  sequence
    unpack(values: {in/v}, out_0: {.v0}, out_2: {out/v2})
    is_true(value: greaterthan(lhs: {.v0}, rhs: 0.5f32))
    set_string(variable: {out/mode}, value: "unpacked")
  timeout(seconds: 0.05, t: {arora/time})
    fallback_star
      inverter
        equal(a: {in/flag}, b: true)
      work(need: 4f64, done: {.n2})

h: half(x: {in/a})
level: {out/level} = add(operand_0: @h._ret, operand_1: {in/b})
"#;

/// A sequence that halts what it ran, the timeout's start in a key, and a
/// retry without a bound.
const HALTS: &str = r#"fallback
  sequence
    is_true(value: lessthan(lhs: {in/a}, rhs: 0.7f64))
    timeout(seconds: 0.03, t: {arora/time}, started: {out/started})
      retry
        sequence_star
          work(need: 2f64, done: {.n})
          boom(x: {in/c})
  sequence
    maybe(x: {in/b})
    set_string(variable: {out/mode}, value: {in/name})
  running
"#;

#[test]
fn a_compiled_tree_does_what_the_interpreter_does() {
    for seed in [1, 7, 42, 1234] {
        same_on_both(MIXED, seed, 400);
    }
}

#[test]
fn a_compiled_tree_halts_as_the_interpreter_does() {
    for seed in [3, 9, 77] {
        same_on_both(HALTS, seed, 400);
    }
}

/// A tree shaped like a robot's: a fallback of `branches` guarded branches,
/// each guard a comparison over arithmetic on sensor keys, each action a
/// module leaf and a published level.
fn robot_like(branches: usize) -> String {
    let mut text = String::from("parallel\n  fallback\n");
    for b in 0..branches {
        text.push_str(&format!(
            "    sequence\n      {{.d{b}}} = subtract(lhs: {{in/a}}, rhs: {{in/c}})\n      {{.e{b}}} = multiply(operand_0: {{.d{b}}}, operand_1: 0.{b}f32)\n      {{.f{b}}} = lessthan(lhs: {{.e{b}}}, rhs: 0.9f32)\n      is_true(value: {{.f{b}}})\n      is_true(value: greaterthan(lhs: subtract(lhs: multiply(operand_0: {{in/a}}, operand_1: {b}.5f64), rhs: @g{b}._ret), rhs: 0.5f32))\n      is_true(value: lessthan(lhs: add(operand_0: {{in/b}}, operand_1: 0.25f64), rhs: 0.75f32))\n      work(need: 3f64, done: {{.n{b}}})\n"
        ));
    }
    text.push_str("    running\n");
    text.push_str(
        "  sequence\n    maybe(x: {in/b})\n    set_string(variable: {out/mode}, value: \"on\")\n\n",
    );
    for b in 0..branches {
        text.push_str(&format!(
            "g{b}: max(operand_0: multiply(operand_0: {{in/c}}, operand_1: 0.{b}f64), operand_1: 0.1f32)\nl{b}: {{out/l{b}}} = add(operand_0: @g{b}._ret, operand_1: abs(in: subtract(lhs: {{in/a}}, rhs: 0.5f64)))\n"
        ));
    }
    text
}

#[test]
fn a_robot_like_compiled_tree_does_what_the_interpreter_does() {
    same_on_both(&robot_like(12), 5, 200);
}

/// The time a step takes, interpreted and compiled, over a robot-like tree:
/// `cargo test -p arora --release --lib -- --ignored --nocapture compiled_tests::step_time`.
#[test]
#[ignore]
fn step_time() {
    let text = robot_like(40);
    for compiled in [false, true] {
        let (mut arora, store, _feed, _log) = device(&text, compiled);
        arora.prepare_behavior();
        let mut rng = Rng(11);
        let steps = 3000;
        let mut total = Duration::ZERO;
        for _ in 0..steps {
            let mut inputs = StateChange::new();
            for key in ["in/a", "in/b", "in/c"] {
                inputs
                    .set
                    .insert(Key::from(key), Some(Value::F64(rng.unit())));
            }
            store.write(inputs).expect("write the inputs");
            let start = std::time::Instant::now();
            let _ = arora.step(Duration::from_millis(10));
            total += start.elapsed();
        }
        println!(
            "{}: {:.1} us per step",
            if compiled { "compiled" } else { "interpreted" },
            total.as_secs_f64() * 1e6 / steps as f64
        );
    }
}
