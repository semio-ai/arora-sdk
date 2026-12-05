//! A Stewart platform: a head carried on six rods, each pushed by a motor's
//! horn, read from a GLB's `RobotData`.
//!
//! The robot's inputs are the six motor angles. The head's pose is the level
//! an animator works at: inverse kinematics turns a pose into motor angles in
//! closed form, one rod at a time, and forward kinematics finds the pose six
//! angles assemble by a damped Newton search. The rods' ball joints (the
//! GLB's passive joints) are never inputs. They are worked out only so the
//! model can be drawn assembled.
//!
//! The rig file names, per rod and by `RobotData` id, the ball joint at the
//! horn's tip, the node at the rod's far end, and the node on the head side
//! that end meets. All
//! geometry comes from the GLB, read at its zero pose, where every loop is
//! closed:
//!
//! - **The motor's frame and axis** are the chain's steps up to the motor
//!   joint, and the joint's axis.
//! - **The horn** is the ball centre in the motor's frame: the fixed steps
//!   between the motor joint and the ball joint. It need not lie in the plane
//!   the horn turns in.
//! - **The rod's length** is the distance from the ball centre to the rod's
//!   end.
//! - **The anchor** is where the rod's end meets the head, in the head's
//!   (the tip's) frame.
//!
//! The per-rod solution is Pollen Robotics' closed form for Reachy Mini
//! (`reachy_mini_rust_kinematics`, Apache-2.0), written here for a horn with
//! an offset along the motor's axis. Of the two angles that put a horn's tip
//! at a rod's length from its anchor, a rod keeps the one the GLB's zero pose
//! takes, which is the branch the mechanism is assembled on.
//!
//! A solve returns the closest valid answer, repeatably. A pose is valid when
//! every rod reaches its anchor and every motor is within its limits. Asked
//! for a pose that is not, [`Stewart::closest`] finds the valid pose nearest
//! to it, distance weighing a radian of turn as the rig's solver weight in
//! metres, as the residuals do, by sliding along the edge of what is valid from a valid
//! start. Six motor angles that do not assemble a head settle, in
//! [`Stewart::fk`], on the nearest pose that does.
//! What the solve was asked for is never changed: [`Stewart::diagnose`]
//! reports how far the answer is from it.

use std::collections::HashMap;
use std::f64::consts::PI;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use anyhow::{anyhow, bail, Result};
use nalgebra::{
    DMatrix, DVector, Isometry3, Matrix6, Translation3, Unit, UnitQuaternion, Vector3, Vector6,
};
use serde::{Deserialize, Serialize};

use arora::HostModule;

use crate::chain::{chain_from_gltf, fixed_isometry, glb_json, Chain, Dof, Solver, Step};
use crate::kinematics::{self, pose_from, pose_to_array, Goal, Solution};
use crate::mechanism::{Answer, Info, Kind, Mechanism};
use crate::tracking::{track_problem, MarginSource, Options, PlatformProblem, Stall, TrackStatus};

mod sweep;

type ProjectionPredicate<'a> = &'a dyn Fn(&Isometry3<f64>) -> bool;

/// A Stewart platform as a rig file names it: every node by its `RobotData`
/// id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StewartSpec {
    /// The node the motors are fixed to; the head's pose is in its frame.
    pub root: String,
    /// The head's node: the pose a target sets.
    pub tip: String,
    pub rods: Vec<RodSpec>,
    /// How a solve weighs a turn against a move, and when a pose counts as
    /// reached.
    pub solver: Solver,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RodSpec {
    /// The first of the ball joint's nodes, whose origin is the horn's tip.
    pub ball: String,
    /// The node at the rod's far end.
    pub end: String,
    /// The node on the head side the rod's end meets.
    pub anchor: String,
}

/// One rod and the motor that pushes it.
#[derive(Debug, Clone)]
pub struct Rod {
    pub motor: Dof,
    /// The motor's frame in the root's.
    frame: Isometry3<f64>,
    axis: Unit<Vector3<f64>>,
    /// The ball centre in the motor's frame, at motor angle 0.
    horn: Vector3<f64>,
    pub length: f64,
    /// Where the rod's end meets the head, in the tip's frame.
    anchor: Vector3<f64>,
    /// Which of the two angles the rod takes: +1 or -1.
    branch: f64,
}

/// A loop drawn by solving its passive joints with its motor held.
#[derive(Debug, Clone)]
struct Loop {
    chain: Chain,
    /// The rod whose motor is the chain's first degree of freedom.
    rod: usize,
    /// For each of the chain's other degrees of freedom, its index among
    /// [`Stewart::drawn`].
    out: Vec<usize>,
    /// What the chain's tip has to reach: the anchor in the tip's frame, or
    /// the head's pose when the chain's tip is the head.
    reach: Reach,
}

#[derive(Debug, Clone, Copy)]
enum Reach {
    Point(Vector3<f64>),
    Head,
}

/// What a mechanism remembers between calls: where its last search ended,
/// to start the next one from.
#[derive(Debug, Clone)]
struct Memory {
    pose: Isometry3<f64>,
    drawn: Vec<f64>,
}

#[derive(Debug)]
pub struct Stewart {
    pub rods: Vec<Rod>,
    /// The passive joints, drawn only: every loop's degrees of freedom but
    /// its motor, in the order the loops first meet them.
    pub drawn: Vec<Dof>,
    /// The head's pose at the GLB's zero pose, where every loop closes.
    pub zero: Isometry3<f64>,
    loops: Vec<Loop>,
    memory: Mutex<Memory>,
    solver: Solver,
}

/// How far a set of motor angles falls short, as diagnostics.
#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Diagnosis {
    /// Distance from where the motors put the head to the goal, in metres.
    pub position_error: f64,
    /// Angle between the head's and the goal's orientation, in radians.
    pub rotation_error: f64,
    /// The most any rod's anchor, at the goal, sits off the rod's length
    /// from its horn's tip, in metres: 0 when the motors assemble the goal.
    pub rod_error: f64,
    /// The most any motor angle lies outside its limits, in radians.
    pub limit_excess: f64,
}

/// The answer of [`Stewart::project_with_budget`].
#[derive(Debug, Clone, PartialEq)]
pub struct Projection {
    /// The projected pose. It passes the platform's limits, the extra
    /// margins and the caller's predicate.
    pub pose: Isometry3<f64>,
    /// Its closed-form motor angles.
    pub motors: Vec<f64>,
    /// Whether the request itself was returned.
    pub reached: bool,
    /// Whether the evaluation budget ran out. The search stopped there, and
    /// the pose is the best one found before it did.
    pub budget_exhausted: bool,
    /// How many times the extra margins were evaluated: values, and
    /// gradients where the source supplies them.
    pub evaluations: usize,
}

/// Counts the evaluations of a caller's margins against a budget, and
/// replaces an answer with a changed row count by non-finite rows, which
/// every check rejects.
struct Budgeted<'a> {
    source: &'a dyn MarginSource<Isometry3<f64>>,
    used: std::cell::Cell<usize>,
    budget: Option<usize>,
    rows: usize,
    broken: std::cell::Cell<bool>,
}

impl Budgeted<'_> {
    fn exhausted(&self) -> bool {
        self.broken.get() || self.budget.is_some_and(|budget| self.used.get() >= budget)
    }
}

impl MarginSource<Isometry3<f64>> for Budgeted<'_> {
    fn values(&self, pose: &Isometry3<f64>) -> DVector<f64> {
        self.used.set(self.used.get() + 1);
        let values = self.source.values(pose);
        if values.len() == self.rows {
            values
        } else {
            self.broken.set(true);
            DVector::from_element(self.rows, f64::NAN)
        }
    }

    fn gradients(&self, pose: &Isometry3<f64>, rows: &[usize]) -> Option<DMatrix<f64>> {
        let gradients = self.source.gradients(pose, rows)?;
        self.used.set(self.used.get() + 1);
        if gradients.shape() == (rows.len(), 6) {
            Some(gradients)
        } else {
            self.broken.set(true);
            Some(DMatrix::from_element(rows.len(), 6, f64::NAN))
        }
    }

    fn difference_step(&self) -> f64 {
        self.source.difference_step()
    }
}

/// How many rods carry the head.
pub const RODS: usize = 6;
const FK_TOLERANCE: f64 = 1e-12;
/// How far past a limit a motor angle still counts as within it, for
/// [`Stewart::valid`] and the tracking problem's motor margins alike.
pub(crate) const MOTOR_SLACK: f64 = 1e-12;
/// How near its bound a constraint counts as one a step must not push into:
/// a rod's reach ratio within this of 1, a motor within this many radians of
/// its limit.
const ACTIVE: f64 = 1e-3;
/// How far outside what is valid, in the residuals' distance, a request may
/// be and still be brought straight back onto the edge near it: enough for a
/// pose keyed on the edge and rounded as the timeline stores it.
const HAIR: f64 = 2e-3;
/// Steps [`Stewart::closest`] takes at most.
const SLIDE_STEPS: usize = 200;
/// Bounded tracking calls in a single pose projection.
const PROJECT_STEPS: usize = 12;
/// The allowed excess in a projection's weighted error, in metres.
const PROJECTION_DISTANCE_ALLOWANCE: f64 = 1e-6;
const FK_ITERATIONS: usize = 60;

fn finite_pose(pose: &Isometry3<f64>) -> bool {
    pose.to_homogeneous().iter().all(|v| v.is_finite())
}

fn wrap(angle: f64) -> f64 {
    angle - 2.0 * PI * ((angle + PI) / (2.0 * PI)).floor()
}

impl Stewart {
    pub fn from_glb(glb: &[u8], spec: &StewartSpec) -> Result<Stewart> {
        // Six rods pin the head's six degrees of freedom: FK solves six rod
        // lengths for six pose coordinates, and IK and the slide along the
        // edge of reach take one motor per rod. Fewer leave the head free to
        // move with the motors held, and more over-constrain it.
        if spec.rods.len() != RODS {
            bail!(
                "a Stewart platform has {RODS} rods; the rig names {}",
                spec.rods.len()
            );
        }
        let gltf = glb_json(glb)?;
        let chain = |root: &str, tip: &str| chain_from_gltf(&gltf, root, tip, spec.solver);
        let zeros = |c: &Chain| vec![0.0; c.dof()];
        let head = chain(&spec.root, &spec.tip)?;
        let zero = kinematics::fk(&head, &zeros(&head));

        let mut rods = Vec::new();
        let mut loops = Vec::new();
        let mut drawn: Vec<Dof> = Vec::new();
        let drawn_index =
            |dof: &Dof, drawn: &mut Vec<Dof>| match drawn.iter().position(|d| d.id == dof.id) {
                Some(i) => i,
                None => {
                    drawn.push(Dof {
                        min: f64::NEG_INFINITY,
                        max: f64::INFINITY,
                        ..dof.clone()
                    });
                    drawn.len() - 1
                }
            };
        for r in &spec.rods {
            let arm = chain(&spec.root, &r.ball)?;
            let (frame, axis, horn) =
                horn_of(&arm).map_err(|e| anyhow!("rod to `{}`: {e}", r.ball))?;
            let motor = arm.joints[0].clone();
            let ball_at_zero = kinematics::fk(&arm, &zeros(&arm)).translation.vector;
            let end_chain = chain(&spec.root, &r.end)?;
            let end = kinematics::fk(&end_chain, &zeros(&end_chain))
                .translation
                .vector;
            let anchor_chain = chain(&spec.root, &r.anchor)?;
            let anchor_root = kinematics::fk(&anchor_chain, &zeros(&anchor_chain))
                .translation
                .vector;
            if (end - anchor_root).norm() > 1e-4 {
                bail!(
                    "rod to `{}`: at the GLB's zero pose its end `{}` is {:.5} m from `{}`, so the loop is not closed there",
                    r.ball,
                    r.end,
                    (end - anchor_root).norm(),
                    r.anchor
                );
            }
            let mut rod = Rod {
                motor,
                frame,
                axis,
                horn,
                length: (end - ball_at_zero).norm(),
                anchor: zero.inverse_transform_point(&anchor_root.into()).coords,
                branch: 1.0,
            };
            // The branch the zero pose is assembled on: the angle nearer 0.
            let up = rod.angle(&zero).0;
            rod.branch = -1.0;
            let down = rod.angle(&zero).0;
            rod.branch = if up.abs() <= down.abs() { 1.0 } else { -1.0 };
            let index = rods.len();
            rods.push(rod);

            // The head hangs from one rod's end: that loop is drawn by the
            // chain to the head, the others by the chain to their own end.
            let on_head_path =
                head.joints.first().map(|d| d.id.as_str()) == Some(rods[index].motor.id.as_str());
            let (loop_chain, reach) = if on_head_path {
                (head.clone(), Reach::Head)
            } else {
                (end_chain, Reach::Point(rods[index].anchor))
            };
            if loop_chain.joints.first().map(|d| &d.id) != Some(&rods[index].motor.id) {
                bail!("rod to `{}`: its chain does not start at its motor", r.ball);
            }
            let out = loop_chain.joints[1..]
                .iter()
                .map(|d| drawn_index(d, &mut drawn))
                .collect();
            loops.push(Loop {
                chain: loop_chain,
                rod: index,
                out,
                reach,
            });
        }
        if !loops.iter().any(|l| matches!(l.reach, Reach::Head)) {
            bail!(
                "no rod carries `{}` on its chain from `{}`",
                spec.tip,
                spec.root
            );
        }
        let memory = Mutex::new(Memory {
            pose: zero,
            drawn: vec![0.0; drawn.len()],
        });
        Ok(Stewart {
            rods,
            drawn,
            zero,
            loops,
            memory,
            solver: spec.solver,
        })
    }

    pub fn defaults(&self) -> Vec<f64> {
        self.rods.iter().map(|r| r.motor.default).collect()
    }

    /// The tolerances and rotation weight for this platform.
    pub(crate) fn solver(&self) -> &Solver {
        &self.solver
    }

    /// `pose` moved by `d`: `d[0..3]` metres in the root's frame, and `d[3..6]` a
    /// turn in the root's frame, in radians scaled by the solver's rotation weight, so a
    /// step's length is the residuals' distance.
    fn nudge(&self, pose: &Isometry3<f64>, d: &Vector6<f64>) -> Isometry3<f64> {
        let turn = UnitQuaternion::from_scaled_axis(
            Vector3::new(d[3], d[4], d[5]) / self.solver.rotation_weight,
        );
        Isometry3::from_parts(
            Translation3::from(pose.translation.vector + Vector3::new(d[0], d[1], d[2])),
            turn * pose.rotation,
        )
    }

    /// The step, in [`Stewart::nudge`]'s coordinates, that takes `pose` to `to`.
    fn toward(&self, pose: &Isometry3<f64>, to: &Isometry3<f64>) -> Vector6<f64> {
        let t = to.translation.vector - pose.translation.vector;
        let r = (to.rotation * pose.rotation.inverse()).scaled_axis() * self.solver.rotation_weight;
        Vector6::new(t.x, t.y, t.z, r.x, r.y, r.z)
    }

    /// The residuals' distance between two poses.
    fn distance(&self, a: &Isometry3<f64>, b: &Isometry3<f64>) -> f64 {
        self.toward(a, b).norm()
    }

    /// The motor angles that put the head at `pose`, and the most any rod's
    /// anchor is out of its reach (0 when every rod reaches).
    pub fn ik(&self, pose: &Isometry3<f64>) -> (Vec<f64>, f64) {
        let mut short = 0.0f64;
        let angles = self
            .rods
            .iter()
            .map(|r| {
                let (angle, miss) = r.angle(pose);
                short = short.max(miss);
                angle
            })
            .collect();
        (angles, short)
    }

    /// The motor angles for `pose` when it is valid: every rod reaches its
    /// anchor and every motor is within its limits.
    pub fn valid(&self, pose: &Isometry3<f64>) -> Option<Vec<f64>> {
        let (motors, short) = self.ik(pose);
        let within = self
            .rods
            .iter()
            .zip(&motors)
            .all(|(r, &m)| m >= r.motor.min - MOTOR_SLACK && m <= r.motor.max + MOTOR_SLACK);
        (short == 0.0 && within).then_some(motors)
    }

    /// The furthest valid pose on the way from `from` to `request`, and its
    /// motors: `request` itself when it is valid. The way runs the position
    /// in a straight line and the orientation along the shorter arc. A `from`
    /// that is not valid is replaced by the zero pose, which is. The search
    /// halves the way 40 times, so the same question gets the same answer.
    pub fn reach(
        &self,
        request: &Isometry3<f64>,
        from: &Isometry3<f64>,
    ) -> (Isometry3<f64>, Vec<f64>, bool) {
        self.reach_in(request, from, &|pose| self.valid(pose))
    }

    fn reach_in<V>(
        &self,
        request: &Isometry3<f64>,
        from: &Isometry3<f64>,
        valid: &V,
    ) -> (Isometry3<f64>, Vec<f64>, bool)
    where
        V: Fn(&Isometry3<f64>) -> Option<Vec<f64>>,
    {
        if let Some(m) = valid(request) {
            return (*request, m, true);
        }
        let from = if valid(from).is_some() {
            *from
        } else {
            self.zero
        };
        let at = |s: f64| {
            let t = from.translation.vector.lerp(&request.translation.vector, s);
            let q = from
                .rotation
                .try_slerp(&request.rotation, s, 1e-9)
                .unwrap_or(request.rotation);
            Isometry3::from_parts(Translation3::from(t), q)
        };
        let (mut lo, mut hi) = (0.0, 1.0);
        for _ in 0..40 {
            let mid = 0.5 * (lo + hi);
            if valid(&at(mid)).is_some() {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let pose = at(lo);
        let motors = valid(&pose).unwrap_or_else(|| self.ik(&pose).0);
        (pose, motors, false)
    }

    /// The valid pose nearest to `request`, from the valid start `from`, and
    /// its motors; `request` itself when it is valid.
    ///
    /// Distance is the residuals' own: metres of position, and radians of
    /// turn weighed by the solver's rotation weight. The search starts where the
    /// straight way from `from` leaves what is valid ([`Stewart::reach`]),
    /// then slides along that edge: each step aims at the request, takes out
    /// whatever part of it pushes into a constraint that is already at its
    /// bound (a rod at full reach, a motor at a limit), measured by the
    /// constraint's gradient over the pose, and keeps the rest; where the
    /// edge curves away, the step is cut back to the last valid pose on it.
    /// A step is taken only if it brings the pose nearer the request. Every
    /// pose on the way is valid, and the same start and request give the
    /// same answer.
    pub fn closest(
        &self,
        request: &Isometry3<f64>,
        from: &Isometry3<f64>,
    ) -> (Isometry3<f64>, Vec<f64>, bool) {
        let path = self.slide(request, from);
        let (pose, motors) = path.last().cloned().expect("a path holds its start");
        let reached = path.len() == 1 && self.distance(&pose, request) == 0.0;
        (pose, motors, reached)
    }

    /// Project a pose from `from` using bounded tracking with the platform's
    /// weighted pose distance. A valid `request` is returned exactly. The
    /// returned tuple holds the pose, its closed-form motor angles and whether
    /// the requested pose was reached exactly.
    ///
    /// `extra` supplies enforced margins in addition to the platform limits.
    /// It must return the same number of finite values at every evaluation.
    /// `accept` optionally checks the caller's exact validity rule at the start
    /// and on the returned pose. For an invalid request, both tracking and the
    /// boundary slide start from `from`. A valid tracker result is preferred
    /// when its weighted distance to the request is at most one micrometre
    /// greater than the valid slide result. If neither candidate passes, the
    /// slide can retry with the exact predicate enforced throughout its search.
    ///
    /// Returns `None` for a non-finite request, an invalid start, or a failed
    /// projection. All search state is local to the call.
    pub fn project_with_tracking(
        &self,
        request: &Isometry3<f64>,
        from: &Isometry3<f64>,
        extra: Option<&dyn MarginSource<Isometry3<f64>>>,
        accept: Option<ProjectionPredicate<'_>>,
    ) -> Option<(Isometry3<f64>, Vec<f64>, bool)> {
        self.project_with_budget(request, from, extra, accept, None)
            .map(|projection| (projection.pose, projection.motors, projection.reached))
    }

    /// [`Self::project_with_tracking`] with a bound on how many times the
    /// extra margins are evaluated, values and supplied gradients each
    /// counting once. The budget is checked before each tracking iteration and each
    /// of the slide's trial poses, so a call can exceed it by what one of
    /// those costs: one margin evaluation and one gradient (thirteen
    /// evaluations for a source without gradients) plus one per trial step
    /// in a tracking iteration, or the slide's first bisection toward the
    /// request (about forty) and one restoration (at most fifty-six without
    /// gradients). When it runs out, the search stops, the answer is the
    /// better of the poses tracking and the slide had reached, and
    /// `budget_exhausted` is set; it stays false when nothing was cut
    /// short. Without extra margins the budget bounds nothing; the
    /// platform's own limits are cheap to evaluate. A source whose number
    /// of rows changes between evaluations gives `None`.
    pub fn project_with_budget(
        &self,
        request: &Isometry3<f64>,
        from: &Isometry3<f64>,
        extra: Option<&dyn MarginSource<Isometry3<f64>>>,
        accept: Option<ProjectionPredicate<'_>>,
        budget: Option<usize>,
    ) -> Option<Projection> {
        if !finite_pose(from) || !finite_pose(request) || !self.distance(from, request).is_finite()
        {
            return None;
        }
        let counted = extra.map(|source| Budgeted {
            source,
            used: std::cell::Cell::new(1),
            budget,
            rows: source.values(from).len(),
            broken: std::cell::Cell::new(false),
        });
        let broken = || counted.as_ref().is_some_and(|source| source.broken.get());
        let cut = std::cell::Cell::new(false);
        let exhausted = || {
            let stop = counted.as_ref().is_some_and(Budgeted::exhausted);
            cut.set(cut.get() || (stop && !broken()));
            stop
        };
        let extra = counted
            .as_ref()
            .map(|source| source as &dyn MarginSource<Isometry3<f64>>);
        let accepted = |pose: &Isometry3<f64>| accept.is_none_or(|check| check(pose));
        let extras = |pose: &Isometry3<f64>| {
            extra.map_or_else(Vec::new, |source| source.values(pose).as_slice().to_vec())
        };
        let initial = extras(from);
        let margins_valid = |values: &[f64]| values.iter().all(|v| v.is_finite() && *v >= 0.0);
        if !margins_valid(&initial) || self.valid(from).is_none() || !accepted(from) {
            return None;
        }
        let valid = |pose: &Isometry3<f64>| {
            let motors = self.valid(pose)?;
            let values = extras(pose);
            (values.len() == initial.len() && margins_valid(&values) && accepted(pose))
                .then_some(motors)
        };
        let answer = |(pose, motors, reached): (Isometry3<f64>, Vec<f64>, bool)| Projection {
            pose,
            motors,
            reached,
            budget_exhausted: cut.get(),
            evaluations: counted.as_ref().map_or(0, |source| source.used.get()),
        };
        if let Some(motors) = valid(request) {
            return Some(answer((*request, motors, true)));
        }
        if broken() {
            return None;
        }

        let track = || {
            let mut pose = *from;
            let mut stall = Stall::default();
            let defaults = Options::default();
            let options = Options {
                max_slide: defaults.max_step * self.solver.rotation_weight,
                ..defaults
            };
            // Each call stops between iterations once the budget is spent,
            // and a call that cannot move ends the loop.
            for _ in 0..PROJECT_STEPS {
                let mut problem = PlatformProblem::new(self, request, &pose)
                    .for_projection()
                    .with_halt(&exhausted);
                if let Some(source) = extra {
                    problem = problem.with_margins(source);
                }
                let step = track_problem(&problem, problem.start(), &options, &mut stall)?;
                pose = problem.pose(&step.variables);
                if step.status != TrackStatus::Lagging {
                    break;
                }
            }
            Some((pose, valid(&pose)?, false))
        };
        let tracked = track();
        let reference = (!exhausted())
            .then(|| self.closest_within(request, from, extras, |_| true, &exhausted))
            .flatten()
            .and_then(|(pose, _, _)| Some((pose, valid(&pose)?, false)));
        if broken() {
            return None;
        }
        if let Some(reference) = reference.filter(|(pose, _, _)| {
            tracked.as_ref().is_none_or(|(tracked_pose, _, _)| {
                self.distance(tracked_pose, request)
                    > self.distance(pose, request) + PROJECTION_DISTANCE_ALLOWANCE
            })
        }) {
            return Some(answer(reference));
        }
        tracked
            .or_else(|| {
                accept?;
                let (pose, _, _) =
                    self.closest_within(request, from, extras, accepted, &exhausted)?;
                Some((pose, valid(&pose)?, false))
            })
            .filter(|_| !broken())
            .map(answer)
    }

    /// Slide toward `request` while satisfying both mechanism constraints
    /// and caller-supplied scalar margins. Every extra margin must be >= 0
    /// at a valid pose. The callback must be deterministic and return the
    /// same number of finite values on every evaluation, including numerical
    /// gradient probes outside the valid set.
    ///
    /// `from` must satisfy both sets of constraints; there is no fallback
    /// start. Non-finite poses or margin evaluations, a changed margin count,
    /// or an invalid start return `None`. Otherwise the answer is a local
    /// valid slide result, with the same weighted pose distance as [`Self::closest`].
    /// Margins participate in finite gradients, projection and restoration;
    /// their scale therefore affects numerical conditioning. Choose smooth,
    /// consistently scaled margins rather than discontinuous validity flags.
    /// Empty extras reproduce `closest` for a valid start. The completion
    /// flag retains its exact weighted-distance comparison, so quaternion
    /// roundoff can leave it false even when the returned pose is unchanged.
    /// No search memory is read or changed.
    pub fn closest_with_margins<F>(
        &self,
        request: &Isometry3<f64>,
        from: &Isometry3<f64>,
        extra: F,
    ) -> Option<(Isometry3<f64>, Vec<f64>, bool)>
    where
        F: Fn(&Isometry3<f64>) -> Vec<f64>,
    {
        self.closest_within(request, from, extra, |_| true, &|| false)
    }

    /// The slide of [`Self::closest_with_margins`], also checking `accept`
    /// on every pose and stopping early, with the pose reached so far, once
    /// `halt` holds.
    fn closest_within<F, V>(
        &self,
        request: &Isometry3<f64>,
        from: &Isometry3<f64>,
        extra: F,
        accept: V,
        halt: &dyn Fn() -> bool,
    ) -> Option<(Isometry3<f64>, Vec<f64>, bool)>
    where
        F: Fn(&Isometry3<f64>) -> Vec<f64>,
        V: Fn(&Isometry3<f64>) -> bool,
    {
        if !finite_pose(request) || !finite_pose(from) {
            return None;
        }
        let initial = extra(from);
        if !initial.iter().all(|v| v.is_finite()) {
            return None;
        }
        let count = initial.len();
        let failed = std::cell::Cell::new(false);
        let margins = |pose: &Isometry3<f64>| {
            let invalid = || {
                failed.set(true);
                vec![-1.0; self.rods.len() * 3 + count]
            };
            if !finite_pose(pose) {
                return invalid();
            }
            let mut values = self.margins(pose);
            let extras = extra(pose);
            if extras.len() != count || !values.iter().chain(&extras).all(|v| v.is_finite()) {
                return invalid();
            }
            values.extend(extras);
            values
        };
        let valid = |pose: &Isometry3<f64>| {
            let values = margins(pose);
            if failed.get() || values[self.rods.len() * 3..].iter().any(|v| *v < 0.0) {
                return None;
            }
            self.valid(pose).filter(|_| accept(pose))
        };
        valid(from)?;
        let path = self.slide_in(request, from, &valid, &margins, Some(&failed), halt);
        if failed.get() {
            return None;
        }
        let (pose, motors) = path.last()?.clone();
        let reached = path.len() == 1 && self.distance(&pose, request) == 0.0;
        Some((pose, motors, reached))
    }

    /// Every pose [`Stewart::closest`] passes through, with its motors: the
    /// last is its answer.
    pub fn slide(
        &self,
        request: &Isometry3<f64>,
        from: &Isometry3<f64>,
    ) -> Vec<(Isometry3<f64>, Vec<f64>)> {
        self.slide_in(
            request,
            from,
            &|pose| self.valid(pose),
            &|pose| self.margins(pose),
            None,
            &|| false,
        )
    }

    fn slide_in<V, M>(
        &self,
        request: &Isometry3<f64>,
        from: &Isometry3<f64>,
        valid: &V,
        margins: &M,
        failure: Option<&std::cell::Cell<bool>>,
        halt: &dyn Fn() -> bool,
    ) -> Vec<(Isometry3<f64>, Vec<f64>)>
    where
        V: Fn(&Isometry3<f64>) -> Option<Vec<f64>>,
        M: Fn(&Isometry3<f64>) -> Vec<f64>,
    {
        // A request only a hair outside, such as a pose a drag keyed on the
        // edge and the timeline rounded, is brought straight back onto the
        // edge near it, wherever the start is.
        if valid(request).is_none() {
            if let Some(near) = self.restore_in(request, valid, margins, failure) {
                if self.distance(&near, request) < HAIR {
                    let m = valid(&near).expect("restored poses are valid");
                    return vec![(near, m)];
                }
            }
        }
        let (mut pose, mut motors, reached) = self.reach_in(request, from, valid);
        let mut path = vec![(pose, motors.clone())];
        if reached {
            return path;
        }
        let mut gap = self.distance(&pose, request);
        for _ in 0..SLIDE_STEPS {
            if halt() {
                break;
            }
            let step = self.project_in(&pose, &self.toward(&pose, request), margins, failure);
            if step.norm() < 1e-12 {
                break;
            }
            let mut moved = false;
            let mut scale = 1.0;
            while scale > 1e-6 && !halt() {
                if let Some(next) =
                    self.restore_in(&self.nudge(&pose, &(step * scale)), valid, margins, failure)
                {
                    let d = self.distance(&next, request);
                    // A step is local: the restoration may not carry the pose
                    // further than the step itself went.
                    if d < gap - 1e-12 && self.distance(&next, &pose) <= 2.0 * scale * step.norm() {
                        let m = valid(&next).expect("restored poses are valid");
                        (pose, motors, gap, moved) = (next, m, d, true);
                        path.push((pose, motors.clone()));
                        break;
                    }
                }
                scale *= 0.5;
            }
            if !moved {
                break;
            }
        }
        path
    }

    /// Each constraint's value at `pose`, as `bound − value`, so a valid pose
    /// has every one of them non-negative: per rod, how far its reach ratio is
    /// inside 1, and how far its motor is inside each limit.
    pub(crate) fn margins(&self, pose: &Isometry3<f64>) -> Vec<f64> {
        self.rods
            .iter()
            .flat_map(|r| {
                let (angle, ratio) = r.solution(pose);
                [1.0 - ratio.abs(), angle - r.motor.min, r.motor.max - angle]
            })
            .collect()
    }

    /// `pose` brought back to what is valid, when a step along the edge has
    /// carried it just past: each constraint it breaks is moved back to its
    /// bound by the smallest change of pose that does it (Gauss-Newton on
    /// the broken constraints), a few times over. `None` when that does not
    /// give a valid pose.
    fn restore_in<V, M>(
        &self,
        pose: &Isometry3<f64>,
        valid: &V,
        margins: &M,
        failure: Option<&std::cell::Cell<bool>>,
    ) -> Option<Isometry3<f64>>
    where
        V: Fn(&Isometry3<f64>) -> Option<Vec<f64>>,
        M: Fn(&Isometry3<f64>) -> Vec<f64>,
    {
        let mut pose = *pose;
        for _ in 0..8 {
            if valid(&pose).is_some() {
                return Some(pose);
            }
            let here = margins(&pose);
            let broken: Vec<usize> = (0..here.len()).filter(|&i| here[i] < 0.0).collect();
            if failure.is_some() && broken.is_empty() {
                return None;
            }
            let h = 1e-7;
            let rows: Vec<Vector6<f64>> = broken
                .iter()
                .map(|&i| {
                    Vector6::from_fn(|c, _| {
                        let mut d = Vector6::zeros();
                        d[c] = h;
                        (margins(&self.nudge(&pose, &d))[i] - here[i]) / h
                    })
                })
                .collect();
            let g = nalgebra::DMatrix::from_fn(rows.len(), 6, |r, c| rows[r][c]);
            // Aim a hair inside each bound, so rounding does not leave it out.
            let want = nalgebra::DVector::from_iterator(
                broken.len(),
                broken.iter().map(|&i| 1e-10 - here[i]),
            );
            if !finite_arithmetic(&[g.norm_squared(), want.norm_squared()], failure) {
                return None;
            }
            let d = g.clone().pseudo_inverse(1e-12).ok()? * want;
            if !finite_arithmetic(&[d.norm_squared()], failure) {
                return None;
            }
            pose = self.nudge(&pose, &Vector6::from_iterator(d.iter().copied()));
        }
        valid(&pose).is_some().then_some(pose)
    }

    /// `step` (in [`nudge`]'s coordinates) with the part removed that pushes
    /// any constraint at its bound further out, by projecting onto the cone
    /// of directions that keep every such constraint where it is or inside.
    fn project_in<M>(
        &self,
        pose: &Isometry3<f64>,
        step: &Vector6<f64>,
        margins: &M,
        failure: Option<&std::cell::Cell<bool>>,
    ) -> Vector6<f64>
    where
        M: Fn(&Isometry3<f64>) -> Vec<f64>,
    {
        if !finite_arithmetic(&[step.norm_squared()], failure) {
            return Vector6::zeros();
        }
        let here = margins(pose);
        let h = 1e-7;
        let gradients: Vec<Vector6<f64>> = (0..here.len())
            .filter(|&i| here[i] < ACTIVE)
            .map(|i| {
                Vector6::from_fn(|c, _| {
                    let mut d = Vector6::zeros();
                    d[c] = h;
                    (margins(&self.nudge(pose, &d))[i] - here[i]) / h
                })
            })
            .collect();
        if gradients
            .iter()
            .any(|g| !finite_arithmetic(&[g.norm_squared()], failure))
        {
            return Vector6::zeros();
        }
        let gradients: Vec<_> = gradients.into_iter().filter(|g| g.norm() > 1e-12).collect();
        // Cyclic projection onto each half-space g·v ≥ 0, repeated until the
        // step no longer changes, with Dykstra's corrections so it lands on
        // the nearest direction in their intersection.
        let mut v = *step;
        let mut corrections = vec![Vector6::zeros(); gradients.len()];
        for _ in 0..50 {
            let before = v;
            for (g, p) in gradients.iter().zip(corrections.iter_mut()) {
                let y = v + *p;
                let along = g.dot(&y);
                if !finite_arithmetic(&[y.norm_squared(), along], failure) {
                    return Vector6::zeros();
                }
                v = if along < 0.0 {
                    y - g * (along / g.norm_squared())
                } else {
                    y
                };
                *p = y - v;
                if !finite_arithmetic(&[v.norm_squared(), p.norm_squared()], failure) {
                    return Vector6::zeros();
                }
            }
            if !finite_arithmetic(&[(v - before).norm_squared()], failure) {
                return Vector6::zeros();
            }
            if (v - before).norm() < 1e-14 {
                break;
            }
        }
        v
    }

    /// The head's pose the motor angles `motors` assemble. A Stewart platform
    /// can assemble one set of angles more than one way, so a search result
    /// counts only when the closed form gives back the same angles from it,
    /// each rod on the branch the GLB's zero pose takes. The search starts
    /// from the zero pose, then from where the last one ended, then from the
    /// rest pose. Angles that assemble no valid head settle on the nearest
    /// valid pose: the pose the searches came closest to, slid to from the
    /// zero pose.
    pub fn fk(&self, motors: &[f64]) -> Isometry3<f64> {
        self.fk_near(motors, None)
    }

    /// [`Stewart::fk`], taking of the ways `motors` can assemble the one
    /// nearest `near` when one is given: the search starts there first. A
    /// head drawn from a solve's motors starts at the solve's goal, so it is
    /// drawn as the assembly that was asked for.
    pub fn fk_near(&self, motors: &[f64], near: Option<&Isometry3<f64>>) -> Isometry3<f64> {
        let motors = self.motors(motors);
        let last = self.memory.lock().unwrap().pose;
        let rest = self.rest_pose();
        let assembles = |pose: &Isometry3<f64>| {
            let (back, short) = self.ik(pose);
            short == 0.0 && back.iter().zip(&motors).all(|(a, b)| (a - b).abs() < 1e-6)
        };
        let mut best: Option<(Isometry3<f64>, f64)> = None;
        let mut found = None;
        for start in near.into_iter().copied().chain([self.zero, last, rest]) {
            let (pose, cost) = self.search(&motors, start);
            if cost <= FK_TOLERANCE && assembles(&pose) {
                found = Some(pose);
                break;
            }
            if best.is_none_or(|(_, c)| cost < c) {
                best = Some((pose, cost));
            }
        }
        let pose = match found {
            Some(pose) if self.valid(&pose).is_some() => pose,
            Some(pose) => self.closest(&pose, &self.zero).0,
            None => {
                self.closest(&best.expect("the searches ran").0, &self.zero)
                    .0
            }
        };
        self.memory.lock().unwrap().pose = pose;
        pose
    }

    /// Find the assembly of exactly six finite motor angles, without applying
    /// motor limits or projecting the pose onto the valid set. The search
    /// starts at `near`, or the GLB's zero pose when absent; it neither reads
    /// nor updates the previous-search memory.
    ///
    /// Returns `None` for malformed inputs, a non-finite seed, or a search
    /// that does not close the rods on the GLB's assembly branch. A returned
    /// pose's closed-form IK agrees with every motor angle to less than
    /// 1e-8 radians. Its motors may exceed their limits: a caller observing
    /// servo overshoot can retain the assembled pose and check its own
    /// operating envelope separately.
    pub fn fk_unchecked_near(
        &self,
        motors: &[f64],
        near: Option<&Isometry3<f64>>,
    ) -> Option<Isometry3<f64>> {
        if motors.len() != RODS || !motors.iter().all(|m| m.is_finite()) {
            return None;
        }
        let start = near.copied().unwrap_or(self.zero);
        if !start.to_homogeneous().iter().all(|v| v.is_finite()) {
            return None;
        }
        let (pose, cost) = self.search_with_tolerance(motors, start, 1e-24);
        if !cost.is_finite() || cost > FK_TOLERANCE {
            return None;
        }
        let (back, short) = self.ik(&pose);
        (short == 0.0 && back.iter().zip(motors).all(|(a, b)| (a - b).abs() < 1e-8)).then_some(pose)
    }

    /// The head's pose at the motors' defaults, searched from the zero pose.
    fn rest_pose(&self) -> Isometry3<f64> {
        self.search(&self.defaults(), self.zero).0
    }

    /// The passive joints that draw the mechanism assembled with `motors`
    /// and the head at `pose`, each loop's solve starting from the last.
    pub fn drawn(&self, motors: &[f64], pose: &Isometry3<f64>) -> Vec<f64> {
        let motors = self.motors(motors);
        let mut out = self.memory.lock().unwrap().drawn.clone();
        for l in &self.loops {
            let mut chain = l.chain.clone();
            let held = motors[l.rod];
            chain.joints[0] = Dof {
                min: held,
                max: held,
                default: held,
                ..chain.joints[0].clone()
            };
            let start: Vec<f64> = std::iter::once(held)
                .chain(l.out.iter().map(|&i| out[i]))
                .collect();
            let goal = match l.reach {
                Reach::Point(anchor) => Goal::Position(pose.transform_point(&anchor.into()).coords),
                Reach::Head => Goal::Pose(*pose),
            };
            let s = kinematics::ik(&chain, &goal, &start);
            for (k, &i) in l.out.iter().enumerate() {
                out[i] = wrap(s.joints[k + 1]);
            }
        }
        self.memory.lock().unwrap().drawn = out.clone();
        out
    }

    /// How far `motors` fall short of the goal `goal`.
    pub fn diagnose(&self, motors: &[f64], goal: &Isometry3<f64>) -> Diagnosis {
        let motors = self.motors(motors);
        let at = self.fk(&motors);
        let rod_error = self
            .rods
            .iter()
            .zip(&motors)
            .map(|(r, &m)| {
                ((r.ball(m) - goal.transform_point(&r.anchor.into()).coords).norm() - r.length)
                    .abs()
            })
            .fold(0.0, f64::max);
        let limit_excess = self
            .rods
            .iter()
            .zip(&motors)
            .map(|(r, &m)| (r.motor.min - m).max(m - r.motor.max).max(0.0))
            .fold(0.0, f64::max);
        Diagnosis {
            position_error: (at.translation.vector - goal.translation.vector).norm(),
            rotation_error: at.rotation.angle_to(&goal.rotation),
            rod_error,
            limit_excess,
        }
    }

    /// Solve to `target` as an IK call answers: the motors of the valid pose
    /// nearest it, slid to from where `start`'s motors put the head, and how
    /// far that pose is from the target.
    pub fn solve(&self, target: &Isometry3<f64>, start: &[f64]) -> Solution {
        let (_, joints, reached) = self.closest(target, &self.fk_near(start, Some(target)));
        let d = self.diagnose(&joints, target);
        Solution {
            reached,
            joints,
            position_error: d.position_error,
            rotation_error: d.rotation_error,
        }
    }

    /// The goal a blend solves to: where `joints` put the head, moved toward
    /// `target` by `blend`, as [`kinematics::blend_goal`] does for a chain.
    pub fn blend_goal(&self, blend: f64, target: &[f64], joints: &[f64]) -> Vec<f64> {
        kinematics::blend_from(&self.fk(joints), blend, target, 7)
    }

    /// Rod `rod`'s ball centre in the root's frame at motor angle `angle`.
    pub fn ball_of(&self, rod: usize, angle: f64) -> Vector3<f64> {
        self.rods[rod].ball(angle)
    }

    /// Rod `rod`'s anchor in the tip's frame.
    pub fn anchor_of(&self, rod: usize) -> Vector3<f64> {
        self.rods[rod].anchor
    }

    /// `motors` with a missing or non-finite angle taking its default.
    fn motors(&self, motors: &[f64]) -> Vec<f64> {
        self.rods
            .iter()
            .enumerate()
            .map(|(i, r)| {
                motors
                    .get(i)
                    .copied()
                    .filter(|v| v.is_finite())
                    .unwrap_or(r.motor.default)
            })
            .collect()
    }

    /// Each rod's length error at `pose`.
    fn errors(&self, motors: &[f64], pose: &Isometry3<f64>) -> Vector6<f64> {
        Vector6::from_iterator(self.rods.iter().zip(motors).map(|(r, &m)| {
            (r.ball(m) - pose.transform_point(&r.anchor.into()).coords).norm() - r.length
        }))
    }

    /// Damped Newton from `start`: the pose, and its summed squared error.
    fn search(&self, motors: &[f64], start: Isometry3<f64>) -> (Isometry3<f64>, f64) {
        self.search_with_tolerance(motors, start, FK_TOLERANCE * 1e-6)
    }

    /// The same Newton solve with an explicit squared rod-error stopping
    /// threshold, so observed motor angles can require tighter closure.
    fn search_with_tolerance(
        &self,
        motors: &[f64],
        start: Isometry3<f64>,
        tolerance: f64,
    ) -> (Isometry3<f64>, f64) {
        let step = |pose: &Isometry3<f64>, d: &Vector6<f64>| {
            pose * Isometry3::from_parts(
                Translation3::new(d[0], d[1], d[2]),
                UnitQuaternion::from_scaled_axis(Vector3::new(d[3], d[4], d[5])),
            )
        };
        let mut pose = start;
        let mut e = self.errors(motors, &pose);
        let mut cost = e.norm_squared();
        let mut damping = 1e-6;
        for _ in 0..FK_ITERATIONS {
            if cost < tolerance {
                break;
            }
            let h = 1e-7;
            let mut j = Matrix6::zeros();
            for c in 0..6 {
                let mut d = Vector6::zeros();
                d[c] = h;
                let col = (self.errors(motors, &step(&pose, &d)) - e) / h;
                j.set_column(c, &col);
            }
            let jt = j.transpose();
            let mut improved = false;
            for _ in 0..12 {
                let a = jt * j + Matrix6::identity() * damping;
                let Some(d) = a.lu().solve(&(-(jt * e))) else {
                    break;
                };
                let next = step(&pose, &d);
                let ne = self.errors(motors, &next);
                if ne.norm_squared() < cost {
                    pose = next;
                    e = ne;
                    cost = e.norm_squared();
                    damping = (damping * 0.3).max(1e-12);
                    improved = true;
                    break;
                }
                damping *= 10.0;
            }
            if !improved {
                break;
            }
        }
        (pose, cost)
    }
}

/// Mark arithmetic failures for a constrained search; legacy searches leave
/// the guard absent and retain their numerical policy.
fn finite_arithmetic(values: &[f64], failure: Option<&std::cell::Cell<bool>>) -> bool {
    if let Some(failure) = failure {
        if values.iter().any(|v| !v.is_finite()) {
            failure.set(true);
            return false;
        }
    }
    true
}

impl Rod {
    /// The motor angle in radians on this rod's assembly branch, and the
    /// distance in metres by which the anchor at `pose` is out of reach.
    /// A reachable anchor has zero shortfall, even if the angle exceeds this
    /// motor's limits. Angles are wrapped to [-pi, pi).
    ///
    /// This neither enforces motor limits nor projects the pose. A result
    /// with non-finite angle or shortfall is reported as `(NaN, NaN)`, so
    /// callers checking rods in order can identify an invalid calculation
    /// without an aggregate maximum hiding it.
    pub fn angle_unchecked(&self, pose: &Isometry3<f64>) -> (f64, f64) {
        let (angle, shortfall) = self.angle(pose);
        if angle.is_finite() && shortfall.is_finite() {
            (angle, shortfall)
        } else {
            (f64::NAN, f64::NAN)
        }
    }

    /// The ball centre in the root's frame at motor angle `angle`.
    fn ball(&self, angle: f64) -> Vector3<f64> {
        let turned = UnitQuaternion::from_axis_angle(&self.axis, angle) * self.horn;
        self.frame.transform_point(&turned.into()).coords
    }

    /// The angle that puts the ball centre at the rod's length from the
    /// anchor with the head at `pose`, and by how much the anchor is out of
    /// reach (0 when it is in reach). With `q` the anchor in the motor's
    /// frame, and the horn split along and across the axis, the condition
    /// `|R(θ)·horn − q| = length` reads `a cos θ + b sin θ = c`.
    /// The angle this rod's branch takes at `pose`, and the ratio whose size
    /// says whether it reaches: within 1 when it does.
    fn solution(&self, pose: &Isometry3<f64>) -> (f64, f64) {
        let q = self
            .frame
            .inverse_transform_point(&pose.transform_point(&self.anchor.into()))
            .coords;
        let along = self.axis.into_inner() * self.axis.dot(&self.horn);
        let across = self.horn - along;
        let a = q.dot(&across);
        let b = q.dot(&self.axis.cross(&across));
        let c = (self.horn.norm_squared() + q.norm_squared() - self.length * self.length) / 2.0
            - q.dot(&along);
        let ratio = c / a.hypot(b);
        (
            wrap(b.atan2(a) + self.branch * ratio.clamp(-1.0, 1.0).acos()),
            ratio,
        )
    }

    fn angle(&self, pose: &Isometry3<f64>) -> (f64, f64) {
        let q = self
            .frame
            .inverse_transform_point(&pose.transform_point(&self.anchor.into()))
            .coords;
        let along = self.axis.into_inner() * self.axis.dot(&self.horn);
        let across = self.horn - along;
        let a = q.dot(&across);
        let b = q.dot(&self.axis.cross(&across));
        let c = (self.horn.norm_squared() + q.norm_squared() - self.length * self.length) / 2.0
            - q.dot(&along);
        let ratio = c / a.hypot(b);
        let angle = wrap(b.atan2(a) + self.branch * ratio.clamp(-1.0, 1.0).acos());
        let anchor = self.frame.transform_point(&q.into()).coords;
        let miss = if ratio.abs() > 1.0 {
            ((self.ball(angle) - anchor).norm() - self.length).abs()
        } else {
            0.0
        };
        (angle, miss)
    }
}

/// The motor's frame, its axis, and the ball centre in its frame, from the
/// chain from the root to the ball joint: fixed steps, the motor joint,
/// fixed steps, the ball joint.
#[allow(clippy::type_complexity)]
fn horn_of(arm: &Chain) -> Result<(Isometry3<f64>, Unit<Vector3<f64>>, Vector3<f64>)> {
    let mut frame = Isometry3::identity();
    let mut steps = arm.steps.iter();
    let axis = loop {
        match steps.next() {
            Some(Step::Fixed {
                translation,
                rotation,
            }) => frame *= fixed_isometry(translation, rotation),
            Some(Step::Joint {
                axis,
                dof: 0,
                multiplier,
                ..
            }) if *multiplier == 1.0 => {
                break Unit::new_normalize(Vector3::new(axis[0], axis[1], axis[2]))
            }
            _ => bail!("the chain does not start with fixed steps and then its motor"),
        }
    };
    let mut horn = Isometry3::identity();
    loop {
        match steps.next() {
            Some(Step::Fixed {
                translation,
                rotation,
            }) => horn *= fixed_isometry(translation, rotation),
            Some(Step::Joint { dof: 1, .. }) | None => break,
            _ => bail!("a second moving joint between the motor and the ball"),
        }
    }
    Ok((frame, axis, horn.translation.vector))
}

pub const KIND: Kind = Kind {
    targets: &["pose"],
    functions: &[
        "stewart_blend_goal",
        "stewart_ik",
        "stewart_fk",
        "stewart_residual",
        "stewart_drawn",
    ],
    residuals: &[
        "position_error",
        "rotation_error",
        "rod_error",
        "limit_excess",
    ],
    constraint: crate::mechanism::Constraint::Coupled,
    name: "stewart",
    module: || HostModule::of::<levels_stewart::Module>(),
    register: |id, glb, spec| {
        let spec: StewartSpec = serde_json::from_value(spec.clone()).map_err(|e| anyhow!("{e}"))?;
        Ok(register_stewart(id, glb, &spec)? as Arc<dyn Mechanism>)
    },
};

impl Mechanism for Stewart {
    fn info(&self) -> Info {
        Info {
            kind: KIND.name,
            joints: self.rods.iter().map(|r| r.motor.clone()).collect(),
            drawn: self.drawn.clone(),
        }
    }

    fn fk(&self, joints: &[f64]) -> Vec<f64> {
        pose_to_array(&Stewart::fk(self, joints)).to_vec()
    }

    fn tip(&self, joints: &[f64]) -> [f64; 7] {
        pose_to_array(&Stewart::fk(self, joints))
    }

    fn goal(&self, blend: f64, target: &[f64], joints: &[f64]) -> Vec<f64> {
        self.blend_goal(blend, target, joints)
    }

    /// The motors for the head pose `target`, or for the valid pose nearest
    /// to it, slid to from where the motors `start` put the head, with that
    /// pose.
    fn ik(&self, target: &[f64], start: &[f64]) -> Answer {
        let Ok(target) = <[f64; 7]>::try_from(target).map(|t| pose_from(&t)) else {
            let joints = self.motors(start);
            return Answer {
                solution: Solution {
                    joints,
                    position_error: f64::NAN,
                    rotation_error: f64::NAN,
                    reached: false,
                },
                pose: None,
            };
        };
        let (pose, joints, reached) = self.closest(&target, &self.fk_near(start, Some(&target)));
        let d = self.diagnose(&joints, &target);
        let solution = Solution {
            joints,
            position_error: d.position_error,
            rotation_error: d.rotation_error,
            reached,
        };
        Answer {
            solution,
            pose: Some(pose_to_array(&pose)),
        }
    }

    fn solve(&self, blend: f64, target: &[f64], joints: &[f64]) -> Solution {
        let goal = pose_from(
            &<[f64; 7]>::try_from(self.blend_goal(blend, target, joints).as_slice())
                .expect("a blended goal is a pose"),
        );
        let mut s = Stewart::solve(self, &goal, joints);
        s.joints = kinematics::resolve(blend, &s.joints, joints);
        s
    }
}

fn registry() -> &'static RwLock<HashMap<String, Arc<Stewart>>> {
    static MECHANISMS: OnceLock<RwLock<HashMap<String, Arc<Stewart>>>> = OnceLock::new();
    MECHANISMS.get_or_init(Default::default)
}

/// Build the mechanism `spec` names from `glb` and store it under `id`,
/// replacing what was there.
pub fn register_stewart(id: &str, glb: &[u8], spec: &StewartSpec) -> Result<Arc<Stewart>> {
    let s = Arc::new(Stewart::from_glb(glb, spec)?);
    registry()
        .write()
        .unwrap()
        .insert(id.to_string(), s.clone());
    Ok(s)
}

/// The mechanism stored under `id`.
pub fn stewart(id: &str) -> Option<Arc<Stewart>> {
    registry().read().unwrap().get(id).cloned()
}

#[arora_module::module(
    id = "973d0e80-c1a7-44e0-82c3-ee4ab16d0000",
    name = "levels-stewart",
    version = "0.1.0",
    author = "Semio",
    license = "Apache-2.0",
    description = "A Stewart platform's IK, FK, diagnostics and drawn joints, read from a GLB's RobotData"
)]
pub mod levels_stewart {
    use super::*;

    /// The head pose goal (`[x, y, z, qx, qy, qz, qw]`, the mechanism's
    /// root frame) a Stewart platform solves to: where the motor angles
    /// `joints` put the head, moved toward `target` by `blend`, 0 to 1.
    #[export(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c01")]
    pub fn stewart_blend_goal(
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c02")] mechanism: String,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c03")] blend: Option<f64>,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c04")] target: Vec<f64>,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c05")] joints: Vec<f64>,
    ) -> Vec<f64> {
        match stewart(&mechanism) {
            Some(s) => s.blend_goal(blend.unwrap_or(0.0), &target, &joints),
            None => Vec::new(),
        }
    }

    /// The motor angles that put a Stewart platform's head at `target`, in
    /// closed form, or, where `target` is out of reach or past a motor's
    /// limits, at the valid pose nearest to it, slid to along the edge of
    /// what is valid from where the motor angles `start` put the head. `stewart_residual` reports how far
    /// that is from the target.
    #[export(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c11")]
    pub fn stewart_ik(
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c12")] mechanism: String,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c13")] target: Vec<f64>,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c14")] start: Vec<f64>,
    ) -> Vec<f64> {
        match (stewart(&mechanism), <[f64; 7]>::try_from(target.as_slice())) {
            (Some(s), Ok(t)) => {
                let t = pose_from(&t);
                s.closest(&t, &s.fk_near(&start, Some(&t))).1
            }
            _ => Vec::new(),
        }
    }

    /// The head pose a Stewart platform's motor angles `joints` assemble:
    /// where they can assemble more than one way, the one nearest the pose
    /// `near`, which may be empty.
    #[export(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c21")]
    pub fn stewart_fk(
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c22")] mechanism: String,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c23")] joints: Vec<f64>,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c24")] near: Vec<f64>,
    ) -> Vec<f64> {
        let near = <[f64; 7]>::try_from(near.as_slice())
            .ok()
            .map(|n| pose_from(&n));
        match stewart(&mechanism) {
            Some(s) => pose_to_array(&s.fk_near(&joints, near.as_ref())).to_vec(),
            None => Vec::new(),
        }
    }

    /// How far a Stewart platform's motor angles `joints` fall short of the
    /// pose `goal`: `[position error in m, rotation error in rad, the most a
    /// rod is off its length in m, the most a motor is past its limits in
    /// rad]`.
    #[export(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c31")]
    pub fn stewart_residual(
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c32")] mechanism: String,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c33")] joints: Vec<f64>,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c34")] goal: Vec<f64>,
    ) -> Vec<f64> {
        match (stewart(&mechanism), <[f64; 7]>::try_from(goal.as_slice())) {
            (Some(s), Ok(g)) => {
                let d = s.diagnose(&joints, &pose_from(&g));
                vec![
                    d.position_error,
                    d.rotation_error,
                    d.rod_error,
                    d.limit_excess,
                ]
            }
            _ => Vec::new(),
        }
    }

    /// The passive joints that draw a Stewart platform assembled, its motors
    /// at `joints` and its head at `pose`, in the order the mechanism lists
    /// them. They are for drawing only: no robot input reads them.
    #[export(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c41")]
    pub fn stewart_drawn(
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c42")] mechanism: String,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c43")] joints: Vec<f64>,
        #[param(id = "6c0b5f1e-2d7a-4c3e-9a51-3f8e2b7d4c44")] pose: Vec<f64>,
    ) -> Vec<f64> {
        match (stewart(&mechanism), <[f64; 7]>::try_from(pose.as_slice())) {
            (Some(s), Ok(p)) => s.drawn(&joints, &pose_from(&p)),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nalgebra::{DMatrix, DVector};
    use std::cell::Cell;

    fn platform() -> Stewart {
        let mut body = include_bytes!("../tests/data/pollen_geometry.gltf.json").to_vec();
        body.resize(body.len().next_multiple_of(4), b' ');
        let mut glb = b"glTF".to_vec();
        glb.extend(2u32.to_le_bytes());
        glb.extend(((20 + body.len()) as u32).to_le_bytes());
        glb.extend((body.len() as u32).to_le_bytes());
        glb.extend(b"JSON");
        glb.extend(body);
        let spec = serde_json::from_str(include_str!("../tests/data/pollen_spec.json")).unwrap();
        Stewart::from_glb(&glb, &spec).unwrap()
    }

    struct HorizontalLimit {
        bound: f64,
        gradients: Cell<usize>,
    }

    impl MarginSource<Isometry3<f64>> for HorizontalLimit {
        fn values(&self, pose: &Isometry3<f64>) -> DVector<f64> {
            DVector::from_element(1, self.bound - pose.translation.x)
        }

        fn gradients(&self, _: &Isometry3<f64>, rows: &[usize]) -> Option<DMatrix<f64>> {
            self.gradients.set(self.gradients.get() + 1);
            Some(DMatrix::from_fn(rows.len(), 6, |_, col| {
                if col == 0 {
                    -1.0
                } else {
                    0.0
                }
            }))
        }
    }

    #[test]
    fn platform_sweep_bounds_enclose_a_rotation() {
        use crate::tracking::Problem;
        let platform = platform();
        let start = platform.zero;
        let problem = PlatformProblem::new(&platform, &start, &start);
        let from = [0.0; 6];
        for axis in 3..6 {
            let mut to = [0.0; 6];
            to[axis] = 0.08;
            let bounds = problem.mechanism_sweep_lower_bounds(&from, &to).unwrap();
            for sample in 0..=40 {
                let fraction = sample as f64 / 40.0;
                let x: Vec<f64> = to.iter().map(|v| v * fraction).collect();
                let margins = problem.mechanism_margins(&x);
                for (row, (&margin, &bound)) in margins.iter().zip(bounds.iter()).enumerate() {
                    assert!(
                        margin >= bound,
                        "axis {axis}, row {row}: {margin} < {bound}"
                    );
                }
            }
        }
    }

    #[test]
    fn projection_returns_a_valid_request_verbatim() {
        let platform = platform();
        let mut desired = platform.zero;
        desired.translation.x += 0.005;
        desired.rotation *= UnitQuaternion::from_euler_angles(0.06, -0.05, 0.04);
        let expected = platform.valid(&desired).unwrap();
        let projected = platform
            .project_with_tracking(&desired, &platform.zero, None, None)
            .unwrap();
        assert_eq!(projected, (desired, expected, true));
        let mut invalid = platform.zero;
        invalid.translation.z += 0.25;
        assert!(platform
            .project_with_tracking(&desired, &invalid, None, None)
            .is_none());
        invalid.translation.z = f64::NAN;
        assert!(platform
            .project_with_tracking(&invalid, &platform.zero, None, None)
            .is_none());
    }

    #[test]
    fn projection_tracks_along_a_declared_limit() {
        let platform = platform();
        let limit = HorizontalLimit {
            bound: platform.zero.translation.x + 0.002,
            gradients: Cell::new(0),
        };
        let mut desired = platform.zero;
        desired.translation.vector += Vector3::new(0.018, 0.006, 0.002);
        desired.rotation *= UnitQuaternion::from_euler_angles(0.08, 0.04, -0.09);
        let (actual, motors, reached) = platform
            .project_with_tracking(&desired, &platform.zero, Some(&limit), None)
            .unwrap();
        let (baseline, _, _) = platform
            .closest_with_margins(&desired, &platform.zero, |pose| {
                limit.values(pose).as_slice().to_vec()
            })
            .unwrap();
        assert!(limit.gradients.get() > 0);
        assert!(!reached);
        assert_eq!(platform.valid(&actual), Some(motors));
        assert!(limit.values(&actual)[0] >= 0.0);
        let measured = platform.distance(&actual, &desired);
        let expected = platform.distance(&baseline, &desired);
        assert!(
            measured <= expected + 1e-6,
            "tracking {measured:.9}, slide {expected:.9}"
        );
    }

    #[test]
    fn projection_improves_past_playback_tolerance() {
        let mut platform = platform();
        platform.solver.position_tolerance = 1e-3;
        let mut desired = platform.zero;
        desired.translation.x += 0.0002;
        let limit = HorizontalLimit {
            bound: platform.zero.translation.x + 0.0001,
            gradients: Cell::new(0),
        };
        let (actual, _, _) = platform
            .project_with_tracking(&desired, &platform.zero, Some(&limit), None)
            .unwrap();
        assert!(limit.values(&actual)[0] >= 0.0);
        assert!((actual.translation.x - limit.bound).abs() <= 1e-6);
    }

    #[test]
    fn projection_chooses_a_closer_valid_legacy_result() {
        struct Gap {
            left: f64,
            right: f64,
        }

        impl MarginSource<Isometry3<f64>> for Gap {
            fn values(&self, pose: &Isometry3<f64>) -> DVector<f64> {
                let x = pose.translation.x;
                DVector::from_element(1, (x - self.left) * (x - self.right))
            }
        }

        let platform = platform();
        let start = platform.zero;
        let gap = Gap {
            left: start.translation.x + 0.001,
            right: start.translation.x + 0.006,
        };
        let mut desired = start;
        desired.translation.x += 0.0055;
        let reference = platform
            .closest_with_margins(&desired, &start, |pose| {
                gap.values(pose).as_slice().to_vec()
            })
            .unwrap();
        let problem = PlatformProblem::new(&platform, &desired, &start).with_margins(&gap);
        let step = track_problem(
            &problem,
            problem.start(),
            &Options::default(),
            &mut Stall::default(),
        )
        .unwrap();
        assert!(problem.pose(&step.variables).translation.x <= gap.left);
        assert!(reference.0.translation.x >= gap.right);
        assert_eq!(
            platform.project_with_tracking(&desired, &start, Some(&gap), None),
            Some(reference),
        );
    }

    #[test]
    fn projection_retries_when_the_exact_predicate_rejects_tracking() {
        let platform = platform();
        let limit = platform.zero.translation.x + 0.002;
        let accept = |pose: &Isometry3<f64>| pose.translation.x <= limit;
        let mut desired = platform.zero;
        desired.translation.x += 0.006;
        assert!(platform.valid(&desired).is_some());
        let (actual, motors, reached) = platform
            .project_with_tracking(&desired, &platform.zero, None, Some(&accept))
            .unwrap();
        assert!(accept(&actual));
        assert!(!reached);
        assert_eq!(platform.valid(&actual), Some(motors));
        assert!((actual.translation.x - limit).abs() <= 1e-9);
    }

    #[test]
    fn a_projection_budget_ends_the_search_with_the_best_pose_so_far() {
        /// A declared x limit that counts its own evaluations.
        struct Counted {
            bound: f64,
            analytic: bool,
            calls: Cell<usize>,
        }
        impl MarginSource<Isometry3<f64>> for Counted {
            fn values(&self, pose: &Isometry3<f64>) -> DVector<f64> {
                self.calls.set(self.calls.get() + 1);
                DVector::from_element(1, self.bound - pose.translation.x)
            }
            fn gradients(&self, _: &Isometry3<f64>, rows: &[usize]) -> Option<DMatrix<f64>> {
                self.analytic.then(|| {
                    self.calls.set(self.calls.get() + 1);
                    DMatrix::from_fn(rows.len(), 6, |_, col| if col == 0 { -1.0 } else { 0.0 })
                })
            }
        }
        let platform = platform();
        let source = |analytic| Counted {
            bound: platform.zero.translation.x + 0.002,
            analytic,
            calls: Cell::new(0),
        };
        let mut far = platform.zero;
        far.translation.vector += Vector3::new(0.3, 0.2, 0.25);
        far.rotation *= UnitQuaternion::from_euler_angles(0.9, -0.7, 0.5);
        let project = |source: &Counted, budget| {
            source.calls.set(0);
            let answer = platform
                .project_with_budget(&far, &platform.zero, Some(source), None, budget)
                .unwrap();
            // Every evaluation is counted, gradients included.
            assert_eq!(answer.evaluations, source.calls.get());
            answer
        };
        for analytic in [false, true] {
            let source = source(analytic);
            let full = project(&source, None);
            assert!(!full.budget_exhausted);
            let mut previous = platform.distance(&platform.zero, &far);
            // One budget spent inside tracking, one inside the slide.
            for budget in [40, 2000] {
                let cut = project(&source, Some(budget));
                assert!(cut.budget_exhausted);
                assert!(
                    (budget..budget + 120).contains(&cut.evaluations),
                    "budget {budget} used {}",
                    cut.evaluations
                );
                assert!(!cut.reached);
                assert_eq!(platform.valid(&cut.pose), Some(cut.motors.clone()));
                assert!(source.values(&cut.pose)[0] >= 0.0);
                let distance = platform.distance(&cut.pose, &far);
                assert!(distance < previous);
                assert!(platform.distance(&full.pose, &far) <= distance + 1e-9);
                previous = distance;
            }
            // Without a budget the call answers as project_with_tracking does.
            let (pose, motors, reached) = platform
                .project_with_tracking(&far, &platform.zero, Some(&source), None)
                .unwrap();
            assert_eq!(
                (pose, motors, reached),
                (full.pose, full.motors, full.reached)
            );
        }
        // A request that is already valid is returned whatever the budget,
        // and nothing was cut short.
        let near = Translation3::new(0.001, 0.0, 0.0) * platform.zero;
        let verbatim = platform
            .project_with_budget(&near, &platform.zero, Some(&source(true)), None, Some(0))
            .unwrap();
        assert!(verbatim.reached);
        assert!(!verbatim.budget_exhausted);
    }

    /// The largest motor step along an arc carried past reach, each request
    /// projected from the previous answer as a drag does.
    fn largest_motor_step_on_arc(
        platform: &Stewart,
        steps: usize,
        project: impl Fn(&Isometry3<f64>, &Isometry3<f64>) -> (Isometry3<f64>, Vec<f64>),
    ) -> f64 {
        let radius = 0.04;
        let at = |t: f64| {
            let mut pose = platform.zero;
            pose.translation.vector +=
                Vector3::new(radius * (t.cos() - 1.0), radius * t.sin(), 0.0);
            pose
        };
        let (from, to) = (1.0, 3.4);
        let mut pose = at(from);
        let mut motors = platform.valid(&pose).expect("the arc starts in reach");
        let mut largest: f64 = 0.0;
        for i in 1..=steps {
            let request = at(from + (to - from) * i as f64 / steps as f64);
            let (next, next_motors) = project(&request, &pose);
            let step = motors
                .iter()
                .zip(&next_motors)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f64::max);
            largest = largest.max(step);
            (pose, motors) = (next, next_motors);
        }
        largest
    }

    #[test]
    fn projection_moves_continuously_with_a_smoothly_moving_request() {
        let platform = platform();
        let project = |request: &Isometry3<f64>, from: &Isometry3<f64>| {
            let (pose, motors, _) = platform
                .project_with_tracking(request, from, None, None)
                .unwrap();
            (pose, motors)
        };
        // Quartering the request's step quarters the largest motor step:
        // the answer has no jump that a finer drag would still see.
        let coarse = largest_motor_step_on_arc(&platform, 240, project);
        let fine = largest_motor_step_on_arc(&platform, 960, project);
        assert!(fine < 0.4 * coarse, "coarse {coarse}, fine {fine}");
        assert!(coarse < 0.03, "coarse {coarse}");
    }

    #[test]
    fn a_margin_source_that_changes_its_row_count_projects_to_nothing() {
        struct Alternating(Cell<usize>);
        impl MarginSource<Isometry3<f64>> for Alternating {
            fn values(&self, _: &Isometry3<f64>) -> DVector<f64> {
                self.0.set(self.0.get() + 1);
                DVector::from_element(1 + self.0.get() % 2, 1.0)
            }
        }
        let platform = platform();
        let mut far = platform.zero;
        far.translation.vector += Vector3::new(0.3, 0.2, 0.25);
        let source = Alternating(Cell::new(0));
        assert!(platform
            .project_with_tracking(&far, &platform.zero, Some(&source), None)
            .is_none());
        source.0.set(0);
        assert!(platform
            .closest_with_margins(&far, &platform.zero, |pose| source
                .values(pose)
                .as_slice()
                .to_vec())
            .is_none());
    }

    #[test]
    fn a_pose_the_slide_reaches_is_a_valid_tracking_start() {
        let platform = platform();
        let mut refused = 0;
        for i in 0..24 {
            let angle = i as f64 * std::f64::consts::TAU / 24.0;
            let mut request = platform.zero;
            request.translation.vector +=
                Vector3::new(0.05 * angle.cos(), 0.05 * angle.sin(), 0.01);
            request.rotation *=
                UnitQuaternion::from_euler_angles(0.6 * angle.sin(), 0.6 * angle.cos(), 0.4);
            let (edge, motors, _) = platform.closest(&request, &platform.zero);
            assert_eq!(platform.valid(&edge), Some(motors));
            let problem = PlatformProblem::new(&platform, &request, &edge);
            if track_problem(
                &problem,
                problem.start(),
                &Options::default(),
                &mut Stall::default(),
            )
            .is_none()
            {
                refused += 1;
            }
        }
        assert_eq!(refused, 0);
    }
}
