//! Three devices loaded with the same text and fed the same inputs step after
//! step: the tree interpreter, the compiled flat program, and the generated
//! tree. Every raw store change, in order, every call the probe module
//! receives, in order, and every behavior error must be the same.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use arora::Arora;
use arora_behavior::BehaviorInterpreter;
use arora_behavior_tree::compiled::rt;
use arora_simple_data_store::SimpleDataStore;
use arora_types::data::{DataStore, Key, StateChange, Subscription};
use arora_types::value::Value;

use crate::generated::{Halts, Mixed, Robot, Robot40};
use crate::shared::{probe, robot_like, HALTS, MIXED};

/// How a device runs its behavior.
#[derive(Clone, Copy, Debug)]
enum Runner {
    Interpreted,
    Compiled,
    Generated,
}

type Log = Rc<RefCell<Vec<String>>>;

fn device(
    text: &str,
    runner: Runner,
    generated: fn() -> Box<dyn BehaviorInterpreter>,
) -> (Arora, SimpleDataStore, Subscription, Log) {
    let store = SimpleDataStore::new();
    let feed = store.subscribe();
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut builder = Arora::builder()
        .with_data_store(Box::new(store.clone()))
        .with_host_module(probe(log.clone()))
        .with_text(text);
    builder = match runner {
        Runner::Interpreted => builder,
        Runner::Compiled => {
            builder.with_behavior_interpreter(Box::new(arora::compiled_interpreter()))
        }
        Runner::Generated => builder.with_behavior_interpreter(generated()),
    };
    let arora = builder.build().expect("the text loads");
    (arora, store, feed, log)
}

fn generated<P: rt::Program + 'static>() -> Box<dyn BehaviorInterpreter> {
    Box::new(rt::Interpreter::<P>::default())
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

    fn input(&mut self) -> Option<Value> {
        Some(match self.next() % 20 {
            0 => return None,
            1 => Value::F32(self.unit() as f32),
            2 => Value::Boolean(self.next().is_multiple_of(2)),
            3 => Value::F64(f64::NAN),
            _ => Value::F64(self.unit()),
        })
    }

    /// The inputs of a step.
    fn inputs(&mut self) -> StateChange {
        let mut inputs = StateChange::new();
        for key in ["in/a", "in/b", "in/c", "in/flag"] {
            if self.next().is_multiple_of(3) {
                continue;
            }
            match self.input() {
                Some(value) => {
                    inputs.set.insert(Key::from(key), Some(value));
                }
                None => {
                    inputs.unset.insert(Key::from(key));
                }
            }
        }
        match self.next() % 3 {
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
        match self.next() % 5 {
            0 => {
                inputs.unset.insert(Key::from("in/v"));
            }
            1 => {
                inputs.set.insert(
                    Key::from("in/v"),
                    Some(Value::ArrayF32(vec![self.unit() as f32])),
                );
            }
            2 => {}
            _ => {
                inputs.set.insert(
                    Key::from("in/v"),
                    Some(Value::ArrayF32(
                        (0..3).map(|_| self.unit() as f32).collect(),
                    )),
                );
            }
        }
        if self.next().is_multiple_of(11) {
            inputs
                .set
                .insert(Key::from("in/flag"), Some(Value::Boolean(true)));
        }
        inputs
    }
}

/// Each change as text, its keys in order: NaN reads as itself, and an f32
/// apart from an f64.
fn drain(feed: &Subscription) -> Vec<String> {
    std::iter::from_fn(|| feed.try_recv())
        .map(|change| {
            let mut set: Vec<String> = change
                .set
                .iter()
                .map(|(key, value)| format!("{} = {value:?}", key.path))
                .collect();
            set.sort();
            let mut unset: Vec<String> = change.unset.iter().map(|key| key.path.clone()).collect();
            unset.sort();
            format!("set {set:?} unset {unset:?}")
        })
        .collect()
}

/// Run `text` on the three devices for `steps` steps of random inputs, and
/// compare everything they did.
fn same_on_all(
    text: &str,
    generated: fn() -> Box<dyn BehaviorInterpreter>,
    seed: u64,
    steps: usize,
) {
    let mut devices: Vec<_> = [Runner::Interpreted, Runner::Compiled, Runner::Generated]
        .into_iter()
        .map(|runner| (runner, device(text, runner, generated)))
        .collect();
    let mut rng = Rng(seed);
    for step in 0..steps {
        let inputs = rng.inputs();
        let mut seen = Vec::new();
        for (runner, (arora, store, feed, log)) in &mut devices {
            store.write(inputs.clone()).expect("write the inputs");
            let outcome = format!("{:?}", arora.step(Duration::from_millis(10)));
            seen.push((
                *runner,
                outcome,
                drain(feed),
                arora.behavior_error().borrow().clone(),
                log.borrow().clone(),
            ));
        }
        let (_, outcome, changes, error, calls) = &seen[0];
        for (runner, o, c, e, l) in &seen[1..] {
            assert_eq!(outcome, o, "step {step}, {runner:?}: the step's outcome");
            assert_eq!(changes, c, "step {step}, {runner:?}: the store's changes");
            assert_eq!(error, e, "step {step}, {runner:?}: the behavior's error");
            assert_eq!(calls, l, "step {step}, {runner:?}: the probe's calls");
        }
    }
}

#[test]
fn a_generated_tree_does_what_the_interpreter_does() {
    for seed in [1, 7, 42, 1234] {
        same_on_all(MIXED, generated::<Mixed>, seed, 400);
    }
}

#[test]
fn a_generated_tree_halts_as_the_interpreter_does() {
    for seed in [3, 9, 77] {
        same_on_all(HALTS, generated::<Halts>, seed, 400);
    }
}

#[test]
fn a_robot_like_generated_tree_does_what_the_interpreter_does() {
    same_on_all(&robot_like(12), generated::<Robot>, 5, 200);
}

/// The time a step takes, interpreted, compiled and generated, over a
/// 40-branch robot-like tree: `cargo test -p arora-behavior-tree-codegen-tests
/// --release -- --ignored --nocapture step_time`.
#[test]
#[ignore]
fn step_time() {
    let text = robot_like(40);
    for runner in [Runner::Interpreted, Runner::Compiled, Runner::Generated] {
        let (mut arora, store, _feed, _log) = device(&text, runner, generated::<Robot40>);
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
            "{runner:?}: {:.1} us per step",
            total.as_secs_f64() * 1e6 / steps as f64
        );
    }
}
