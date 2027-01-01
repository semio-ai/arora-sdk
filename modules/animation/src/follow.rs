//! Latest destination per input. The device graph supplies fresh feedback
//! after step_values, including while the driving browser is unreachable.
use crate::{driver::Contact, AnimationModule, StepValues};
use arora_types::value::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Beyond 40 ms a servo may already stand at the last command.
pub(crate) const MAX_STEP_NS: u64 = 40_000_000;
/// At most 60 ms of travel at the profile speed may separate command and reading.
const LEAD_SECONDS: f64 = 0.06;
/// A normal cancellation brakes from the cap in at most this many seconds.
const BRAKE_SECONDS: f64 = 0.375;
/// Express distances as travel at the supplied speed cap. The profile
/// carries neither encoder resolution nor a unit tag.
const SETTLE_SECONDS: f64 = 0.0001;
const STILL_SECONDS: f64 = 0.0000001;
/// Unlike Studio's 10/s host curve this also governs available lead.
/// At 10/s a low-speed approach can outlast a one-second contact.
const FOLLOWING_RATE: f64 = 12.0;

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
    /// Seconds left to brake. A zero deadline holds the last command.
    braking: Option<f64>,
}

impl Motion {
    /// Keep a destination only while its graph steps and samples the input.
    pub(crate) fn begin_tick(
        &mut self,
        contact: Option<&Contact>,
        stop_ns: Option<i64>,
        skipped: bool,
    ) {
        if contact.is_some_and(|c| c.name() != self.driver) {
            // The successor owns its own targets. Never write over them.
            self.joints.clear();
        } else if !self.joints.is_empty() {
            let before = self.joints.len();
            self.joints.retain(|key, _| self.observed.contains(key));
            if skipped || self.joints.len() != before || contact.is_none() {
                self.hold(contact);
            } else if let Some(remaining) = stop_ns {
                self.interrupt(remaining.max(0) as f64 * 1e-9);
                self.failed = true;
            }
        }
        self.observed.clear();
    }

    fn fail(&mut self, contact: Option<&Contact>) {
        self.failed = true;
        self.blocked_through = contact.map_or(0, Contact::latest_beat);
    }

    /// A discontinuity leaves no reliable velocity for a braking trajectory.
    /// On the next sample write the measured position once, then release it.
    fn hold(&mut self, contact: Option<&Contact>) {
        self.fail(contact);
        for joint in self.joints.values_mut() {
            *joint = Joint {
                braking: Some(0.),
                ..Joint::default()
            };
        }
    }

    /// A repeated interruption may shorten, but never extend, the brake.
    fn interrupt(&mut self, seconds: f64) {
        for joint in self.joints.values_mut() {
            joint.braking = Some(joint.braking.unwrap_or(BRAKE_SECONDS).min(seconds));
        }
    }
}
impl Joint {
    fn settled(&self, distance: f64) -> bool {
        distance <= self.limit * SETTLE_SECONDS
    }

    /// Return the command and whether the joint needs no more commands.
    fn step(&mut self, measured: f64, dt: f64) -> (f64, bool) {
        let at = *self.at.get_or_insert(measured);
        if self
            .measured
            .replace(measured)
            .is_some_and(|last| (measured - last).abs() <= self.limit * STILL_SECONDS)
        {
            self.still += dt;
        } else {
            self.still = 0.;
        }
        if let Some(left) = self.braking {
            // A repeated sample is normal for a slower feedback stream.
            // Brake from the last command, then watch the final reading so a
            // jammed actuator cannot retain a target to pursue when freed.
            if self.speed == 0. || left == 0. {
                self.speed = 0.;
                return (at, self.settled((measured - at).abs()));
            }
            let over =
                left.min(self.speed.abs() / self.acceleration.max(self.limit / BRAKE_SECONDS));
            let elapsed = dt.min(over);
            let next = if elapsed >= over {
                0.
            } else {
                self.speed * (1. - elapsed / over)
            };
            let pos = at + (self.speed + next) * elapsed * 0.5;
            self.braking = Some(over - elapsed);
            self.at = Some(pos);
            self.speed = next;
            return (pos, next == 0. && self.settled((measured - pos).abs()));
        }
        if dt == 0. {
            return (at, false);
        }
        let left = self.goal - at;
        // Reserve the stopping distance *after* this tick. Near the goal
        // join the braking curve to an exponential approach, as in Studio.
        let direction = left.signum();
        let accel = self.acceleration;
        let half = 0.5 * dt;
        let rate = FOLLOWING_RATE;
        // Apply the same braking curve to the available lead as to the
        // goal, so a slow actuator limits speed without repeated hard stops.
        let room = self.limit * LEAD_SECONDS - direction * (at - measured);
        let remaining = left.abs().min(room) - direction * self.speed * half;
        let close = rate * remaining / (1.0 + rate * half);
        let desired = if close <= accel / rate {
            close.clamp(0., self.limit) * direction
        } else {
            let distance = remaining - accel / (2.0 * rate * rate);
            let safe = accel * ((half * half + 2.0 * distance / accel).sqrt() - half);
            safe.min(self.limit) * direction
        };
        let change = accel * dt;
        let next = desired.clamp(self.speed - change, self.speed + change);
        let mut pos = at + (self.speed + next) * half;
        // The last tick's mean velocity must be reachable from both the
        // incoming velocity and rest within half a tick of acceleration.
        let mean = left / dt;
        if left.abs() <= self.limit * SETTLE_SECONDS / 2.
            && mean.abs() <= self.limit.min(change / 2.)
            && (mean - self.speed).abs() <= change / 2.
        {
            pos = self.goal;
            self.speed = 0.;
        } else {
            self.speed = next;
        }
        self.at = Some(pos);
        (
            pos,
            pos == self.goal && self.speed == 0. && self.settled((measured - pos).abs()),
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
            motion.interrupt(BRAKE_SECONDS);
            for (key, p) in inputs.into_iter().zip(profile.chunks_exact(3)) {
                let j = motion.joints.entry(key).or_default();
                j.goal = p[0];
                j.limit = p[1];
                j.acceleration = p[2];
                j.braking = None;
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
                // A lower cap takes effect at the profile deceleration. Only
                // the speed still carried into this tick can extend the guard.
                let allowance = j.limit.max(j.speed.abs()) * LEAD_SECONDS;
                let (pos, done) = j.step(measured, dt_ns.min(MAX_STEP_NS) as f64 * 1e-9);
                let lead = (pos - measured).abs();
                let discontinuity = dt_ns > MAX_STEP_NS || !pos.is_finite() || lead > allowance;
                let stalled = j.still >= 0.25 && !j.settled(lead);
                if discontinuity || stalled {
                    if discontinuity {
                        self.motion.hold(self.drivers.contact());
                    } else {
                        // Only this joint stalled. Brake the others from their
                        // commands rather than reversing to trailing readings.
                        self.motion.fail(self.drivers.contact());
                        self.motion.interrupt(BRAKE_SECONDS);
                    }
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
    /// Replace the current destination, or poll it by repeating its sequence
    /// without changing the inputs. A new sequence must be positive and greater
    /// than every accepted sequence for this driver. Empty inputs and profile
    /// brake all joints. Omitted joints brake when a pose replaces another.
    ///
    /// Supply at most 256 distinct, nonempty input names sampled by the latest
    /// graph tick. For each, in order, supply three finite numbers in the
    /// joint's units: goal, positive speed cap and positive acceleration.
    ///
    /// Returns 0 for invalid inputs, an old or failed sequence, or a driver
    /// without live contact. Echo an answer from this contact after any loss.
    /// After a feedback failure or clock gap, motion also needs an answer
    /// newer than the failure. Returns 1 while commands remain and 2 when
    /// complete. Verify physical rest from feedback before releasing control.
    #[export(id = "76697a69-6a00-0000-0f00-000000000026")]
    fn follow_pose(
        &mut self,
        #[param(id = "76697a69-6a00-0000-0f26-000000000001")] driver: String,
        #[param(id = "76697a69-6a00-0000-0f26-000000000002")] acknowledged: u64,
        #[param(id = "76697a69-6a00-0000-0f26-000000000003")] sequence: u64,
        #[param(id = "76697a69-6a00-0000-0f26-000000000004")] inputs: Vec<String>,
        #[param(id = "76697a69-6a00-0000-0f26-000000000005")] profile: Vec<f64>,
    ) -> u32;
    /// Call once per bound joint after stepping the module, with the joint's
    /// current reading and this tick's duration in nanoseconds. A finite
    /// sample makes the input available to the next pose. The single returned
    /// array entry is an F64 command, or Unit when inactive or the reading is
    /// nonfinite. A graph gap, a tick over 40 ms or unreliable feedback
    /// cancels the pose. Hold the measured position when a reading is available.
    #[export(id = "76697a69-6a00-0000-0f00-000000000027")]
    fn follow_joint(
        &mut self,
        #[param(id = "76697a69-6a00-0000-0f27-000000000001")] input: String,
        #[param(id = "76697a69-6a00-0000-0f27-000000000002")] measured: f64,
        #[param(id = "76697a69-6a00-0000-0f27-000000000003")] dt_ns: u64,
    ) -> StepValues;
}
