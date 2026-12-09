// The probe module and the test trees: shared by the build script, which
// generates the trees against the probe's function index, and the tests.
// Included with `include!`, so its paths are absolute.

use std::cell::RefCell;
use std::rc::Rc;

use arora_behavior::Status;
use arora_engine::module::{HostModule, ModuleBuilder};
use arora_types::call::{Call, CallError, CallResult};
use arora_types::record::module::frozen::{Function, Parameter};
use arora_types::record::ty::{FrozenOption, FrozenScalar, FrozenTy, PrimitiveKind};
use arora_types::record::{FrozenReference, Version};
use arora_types::value::{StructureField, Value};
use uuid::Uuid;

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
pub fn probe(log: Rc<RefCell<Vec<String>>>) -> HostModule {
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

/// Control nodes, stars, retry, timeout, the activation of a module leaf,
/// its mutated state in a local and in a key, detached nodes read by the
/// tree and published to a key, errors from modules and from `is_true`.
pub const MIXED: &str = r#"parallel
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
pub const HALTS: &str = r#"fallback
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


/// A tree shaped like a robot's: a fallback of `branches` guarded branches,
/// each guard a comparison over arithmetic on sensor keys, each action a
/// module leaf and a published level.
pub fn robot_like(branches: usize) -> String {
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

