//! Latest destination per input. The device graph supplies fresh feedback
//! after step_values, including while the driving browser is unreachable.
use crate::{driver::Contact, AnimationModule, StepValues};
use arora_types::value::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
pub(crate) struct Motion {
    driver: String,
    // An older graph can still be running after an upgrade. Only accept
    // destinations the active graph actually samples and writes.
    observed: BTreeSet<String>,
    sequence: u64,
    // A failed sequence must not report success when its joints disappear.
    failed: bool,
    blocked_through: u64,
    joints: BTreeMap<String, Joint>,
}
#[derive(Default)]
struct Joint {
    goal: f64,
    limit: f64,
    acceleration: f64,
    at: Option<f64>,
    speed: f64,
    measured: Option<f64>,
    still: f64,
    stopping: bool,
}

impl Motion {
    /// Keep a destination only while its graph steps and samples the input.
    pub(crate) fn begin_tick(&mut self, contact: Option<&Contact>, last: i64, skipped: bool) {
        if contact.is_some_and(|c| c.name() != self.driver) {
            // The successor owns its own targets. Never write over them.
            self.joints.clear();
        } else if !self.joints.is_empty() {
            let before = self.joints.len();
            self.joints.retain(|key, _| self.observed.contains(key));
            if skipped || self.joints.len() != before || contact.is_none_or(|c| c.at_rest(last)) {
                self.hold(contact);
            } else if !contact.is_some_and(|c| c.driving(&self.driver)) {
                self.interrupt();
                self.failed = true;
            }
        }
        self.observed.clear();
    }

    /// A discontinuity leaves no reliable velocity for a braking trajectory.
    /// On the next sample write the measured position once, then release it.
    fn hold(&mut self, contact: Option<&Contact>) {
        self.failed = true;
        self.blocked_through = contact.map_or(0, Contact::latest_beat);
        for joint in self.joints.values_mut() {
            *joint = Joint {
                stopping: true,
                ..Joint::default()
            };
        }
    }

    fn interrupt(&mut self) {
        for joint in self.joints.values_mut() {
            joint.stopping = true;
        }
    }
}
impl Joint {
    // Keep a bounded lead even if the actuator cannot follow. On interruption
    // discard that lead if the actuator has fallen behind.
    fn step(&mut self, measured: f64, dt: f64) -> (f64, bool) {
        let at = *self.at.get_or_insert(measured);
        let lead = self.limit * 0.06;
        let error = at - measured;
        // A moving servo normally trails its command by several ticks.
        // Snapping back to that reading on Stop would reverse it. Only
        // discard the lead when feedback actually stands still or the
        // actuator exceeds our allowance.
        if self
            .measured
            .replace(measured)
            .is_some_and(|last| (measured - last).abs() < 1e-7)
        {
            self.still += dt;
        } else {
            self.still = 0.;
        }
        if self.stopping && (self.still >= 0.025 || error.abs() >= lead || self.speed == 0.) {
            return (measured, true);
        }
        if dt == 0. {
            return (at, false);
        }
        if !self.stopping && error.abs() >= lead {
            self.speed = 0.;
            return (at, false);
        }
        let left = self.goal - at;
        // Reserve the stopping distance *after* this tick. Near the goal
        // join the braking curve to an exponential approach, as in Studio.
        let direction = left.signum();
        let accel = self.acceleration;
        let half = 0.5 * dt;
        let rate = 12.0;
        let remaining = left.abs() - direction * self.speed * half;
        let close = rate * remaining / (1.0 + rate * half);
        let desired = if self.stopping {
            0.
        } else if close <= accel / rate {
            close.clamp(0., self.limit) * direction
        } else {
            let distance = remaining - accel / (2.0 * rate * rate);
            let safe = accel * ((half * half + 2.0 * distance / accel).sqrt() - half);
            safe.min(self.limit) * direction
        };
        let rate = if self.stopping {
            accel.max(self.limit / 0.375)
        } else {
            accel
        };
        let next = desired.clamp(self.speed - rate * dt, self.speed + rate * dt);
        let mut pos = at + (self.speed + next) * dt * 0.5;
        self.speed = next;
        if !self.stopping && left.abs() <= (self.limit * dt).min(1e-5) && next.abs() < 0.001 {
            pos = self.goal;
            self.speed = 0.;
        }
        self.at = Some(pos);
        (
            pos,
            if self.stopping {
                next == 0.
            } else {
                pos == self.goal && self.speed == 0. && (measured - pos).abs() < 0.0001
            },
        )
    }
}

impl FollowContract for AnimationModule {
    fn follow_pose(
        &mut self,
        driver: String,
        acknowledged: u64,
        sequence: u64,
        inputs: Vec<String>,
        profile: Vec<f64>,
    ) -> u32 {
        let Some(contact) = self.drivers.contact() else {
            return 0;
        };
        if !contact.permits(&driver, acknowledged) || sequence == 0 {
            return 0;
        }
        let motion = &mut self.motion;
        if motion.driver != driver {
            motion.joints.clear();
            motion.driver = driver;
            motion.sequence = 0;
            motion.blocked_through = 0;
        }
        if sequence < motion.sequence
            || (sequence == motion.sequence && motion.failed)
            || (!inputs.is_empty() && acknowledged <= motion.blocked_through)
        {
            return 0;
        }
        if sequence > motion.sequence {
            if inputs.len() > 256
                || profile.len() != inputs.len() * 3
                || inputs
                    .iter()
                    .any(|k| k.is_empty() || !motion.observed.contains(k))
                || inputs.iter().collect::<BTreeSet<_>>().len() != inputs.len()
                || profile
                    .chunks_exact(3)
                    .any(|p| p.iter().any(|x| !x.is_finite()) || p[1] <= 0. || p[2] <= 0.)
            {
                return 0;
            }
            motion.sequence = sequence;
            motion.failed = false;
            motion.interrupt();
            for (key, p) in inputs.into_iter().zip(profile.chunks_exact(3)) {
                let j = motion.joints.entry(key).or_default();
                j.goal = p[0];
                j.limit = p[1];
                j.acceleration = p[2];
                j.stopping = false;
            }
        }
        if motion.joints.is_empty() {
            2
        } else {
            1
        }
    }
    fn follow_joint(&mut self, input: String, measured: f64, dt_ns: u64) -> StepValues {
        let mut value = Value::Unit;
        if let Some(j) = self.motion.joints.get_mut(&input) {
            if measured.is_finite() {
                let (pos, done) = j.step(measured, dt_ns.min(40_000_000) as f64 * 1e-9);
                // A quarter second of unchanged feedback with a command
                // still outstanding is a stall, even below the lead limit.
                if !pos.is_finite()
                    || (!j.stopping && j.still >= 0.25 && (pos - measured).abs() >= 0.0001)
                {
                    self.motion.hold(self.drivers.contact());
                    self.motion.joints.remove(&input);
                    value = Value::F64(measured);
                } else {
                    value = Value::F64(pos);
                    if done {
                        self.motion.joints.remove(&input);
                    }
                }
            } else {
                self.motion.hold(self.drivers.contact());
            }
        }
        if measured.is_finite() {
            self.motion.observed.insert(input);
        }
        StepValues {
            revision: 0,
            values: Value::ArrayValue(vec![value]),
        }
    }
}
/// One sequence per driver. The profile holds goal, maximum speed and
/// acceleration per input. Empty inputs interrupt. Repeating the sequence
/// only reads status (0 refused, 1 moving, 2 settled).
#[arora_module::contract(name = "follow")]
pub trait FollowContract {
    #[export(id = "76697a69-6a00-0000-0f00-000000000026")]
    fn follow_pose(
        &mut self,
        #[param(id = "76697a69-6a00-0000-0f26-000000000001")] driver: String,
        #[param(id = "76697a69-6a00-0000-0f26-000000000002")] acknowledged: u64,
        #[param(id = "76697a69-6a00-0000-0f26-000000000003")] sequence: u64,
        #[param(id = "76697a69-6a00-0000-0f26-000000000004")] inputs: Vec<String>,
        #[param(id = "76697a69-6a00-0000-0f26-000000000005")] profile: Vec<f64>,
    ) -> u32;
    #[export(id = "76697a69-6a00-0000-0f00-000000000027")]
    fn follow_joint(
        &mut self,
        #[param(id = "76697a69-6a00-0000-0f27-000000000001")] input: String,
        #[param(id = "76697a69-6a00-0000-0f27-000000000002")] measured: f64,
        #[param(id = "76697a69-6a00-0000-0f27-000000000003")] dt_ns: u64,
    ) -> StepValues;
}
