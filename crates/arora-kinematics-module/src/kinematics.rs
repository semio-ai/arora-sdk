//! Forward and inverse kinematics over a [`Chain`], the goal a chain solves
//! to, and the chain resolver.
//!
//! Poses are `[x, y, z, qx, qy, qz, qw]` in the chain's root frame; positions
//! are `[x, y, z]`, orientations `[qx, qy, qz, qw]`, and a direction's target
//! is the point `[x, y, z]` the tip looks at. Joint vectors index the chain's
//! degrees of freedom ([`Chain::joints`]). How the solver weighs orientation
//! against position, and when a target counts as reached, is the chain's
//! [`Solver`](crate::chain::Solver), which the rig states.
//!
//! The solver is a damped least-squares (Levenberg–Marquardt) descent that
//! keeps every iterate within the joint limits, so where a target is out of
//! reach it settles on the closest pose the limits allow rather than one
//! they forbid. It is a pure function of its inputs: the start vector is an
//! argument, and its restarts come from a fixed sequence, so one set of
//! inputs gives one answer, bit for bit.

use nalgebra::{DMatrix, DVector, Isometry3, Quaternion, Translation3, UnitQuaternion, Vector3};
use serde::{Deserialize, Serialize};

use crate::chain::{fixed_isometry, Chain, JointKind, Step};

const ITERATIONS: usize = 150;
const MAX_STEP: f64 = 0.4;
/// Restarts after the caller's start and the defaults, when neither reaches.
const RESTARTS: usize = 8;

/// The goal of an IK solve.
#[derive(Debug, Clone, Copy)]
pub enum Goal {
    Position(Vector3<f64>),
    Pose(Isometry3<f64>),
    Orientation(UnitQuaternion<f64>),
    /// The tip's `aim` axis (a unit vector in the tip's frame) pointing at
    /// `point`.
    Direction {
        point: Vector3<f64>,
        aim: Vector3<f64>,
    },
}

impl Goal {
    /// From a 3-vector (position) or a 7-vector (pose).
    pub fn from_slice(target: &[f64]) -> Option<Goal> {
        match target {
            [x, y, z] => Some(Goal::Position(Vector3::new(*x, *y, *z))),
            [x, y, z, qx, qy, qz, qw] => {
                Some(Goal::Pose(pose_from(&[*x, *y, *z, *qx, *qy, *qz, *qw])))
            }
            _ => None,
        }
    }
}

/// What a chain's target sets of its tip, as the rig's target entry types
/// it. A target's value is a vector in the chain root's frame: a pose
/// `[x, y, z, qx, qy, qz, qw]`, a position `[x, y, z]`, an orientation
/// `[qx, qy, qz, qw]`, or for a direction the point `[x, y, z]` the tip's
/// aim axis points at.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Target {
    Pose,
    Position,
    Orientation,
    /// A look-at: the tip's `aim` axis, in its own frame, points at the
    /// target. Shown from the joints, the target stands `distance` metres
    /// along that axis.
    Direction {
        aim: [f64; 3],
        distance: f64,
    },
}

impl Target {
    /// How many numbers a value of this target holds.
    // Target kinds have fixed positive arities; no kind can be empty.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        match self {
            Target::Pose => 7,
            Target::Position | Target::Direction { .. } => 3,
            Target::Orientation => 4,
        }
    }

    /// The goal a value of this target asks for; `None` for a value of
    /// another length or one that is not finite.
    pub fn goal(&self, value: &[f64]) -> Option<Goal> {
        if value.len() != self.len() || !value.iter().all(|v| v.is_finite()) {
            return None;
        }
        let v3 = || Vector3::new(value[0], value[1], value[2]);
        Some(match self {
            Target::Pose | Target::Position => Goal::from_slice(value)?,
            Target::Orientation => Goal::Orientation(quaternion(value)),
            Target::Direction { aim, .. } => Goal::Direction {
                point: v3(),
                aim: Vector3::from(*aim).try_normalize(1e-12)?,
            },
        })
    }

    /// The value this target has where the tip is at `tip`.
    pub fn of(&self, tip: &Isometry3<f64>) -> Vec<f64> {
        match self {
            Target::Pose => pose_to_array(tip).to_vec(),
            Target::Position => tip.translation.vector.as_slice().to_vec(),
            Target::Orientation => {
                let q = tip.rotation.quaternion();
                vec![q.i, q.j, q.k, q.w]
            }
            Target::Direction { aim, distance } => {
                let p = tip.translation.vector
                    + tip.rotation * Vector3::from(*aim).normalize() * *distance;
                p.as_slice().to_vec()
            }
        }
    }

    /// Where the tip at `tip` is, moved toward the value `target` by `blend`
    /// (0 the tip as it is, 1 the target): a position along the straight
    /// line, an orientation along the shorter arc, a direction's point along
    /// the line from where the tip looks, at the target's distance. A target
    /// that is missing, of another length, or not finite leaves the tip
    /// where it is.
    pub fn blend(&self, tip: &Isometry3<f64>, blend: f64, target: &[f64]) -> Vec<f64> {
        let w = weight(blend);
        let valid = target.len() == self.len() && target.iter().all(|v| v.is_finite());
        match self {
            Target::Pose | Target::Position => {
                blend_from(tip, w, if valid { target } else { &[] }, self.len())
            }
            Target::Orientation => {
                let to = if valid {
                    quaternion(target)
                } else {
                    tip.rotation
                };
                let q = tip
                    .rotation
                    .try_slerp(&to, w, 1e-9)
                    .unwrap_or(to)
                    .into_inner();
                vec![q.i, q.j, q.k, q.w]
            }
            Target::Direction { aim, distance } => {
                let at = tip.translation.vector;
                let to = if valid {
                    Vector3::new(target[0], target[1], target[2])
                } else {
                    at + tip.rotation * Vector3::from(*aim).normalize() * *distance
                };
                let looking =
                    at + tip.rotation * Vector3::from(*aim).normalize() * (to - at).norm();
                (looking + (to - looking) * w).as_slice().to_vec()
            }
        }
    }
}

/// The unit quaternion `[qx, qy, qz, qw]`.
fn quaternion(q: &[f64]) -> UnitQuaternion<f64> {
    UnitQuaternion::from_quaternion(Quaternion::new(q[3], q[0], q[1], q[2]))
}

/// What an IK solve returns.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Solution {
    pub joints: Vec<f64>,
    /// Distance from the tip to the target position, in metres.
    pub position_error: f64,
    /// Angle between the tip's and the target's orientation, in radians; 0
    /// for a position goal.
    pub rotation_error: f64,
    /// Whether the target was reached within tolerance.
    pub reached: bool,
}

pub fn pose_from(p: &[f64; 7]) -> Isometry3<f64> {
    Isometry3::from_parts(
        Translation3::new(p[0], p[1], p[2]),
        UnitQuaternion::from_quaternion(Quaternion::new(p[6], p[3], p[4], p[5])),
    )
}

pub fn pose_to_array(pose: &Isometry3<f64>) -> [f64; 7] {
    let t = pose.translation.vector;
    let q = pose.rotation.quaternion();
    [t.x, t.y, t.z, q.i, q.j, q.k, q.w]
}

/// The tip's pose in the root frame for `joints` (sanitized first).
pub fn fk(chain: &Chain, joints: &[f64]) -> Isometry3<f64> {
    forward(chain, &chain.sanitize(joints), None)
}

/// A joint step as the Jacobian needs it: its degree of freedom and
/// multiplier, its kind, and its axis and origin in the root frame.
type JointFrame = (usize, f64, JointKind, Vector3<f64>, Vector3<f64>);

/// FK that also records each joint step's [`JointFrame`], for the Jacobian.
fn forward(chain: &Chain, q: &[f64], mut frames: Option<&mut Vec<JointFrame>>) -> Isometry3<f64> {
    let mut t = Isometry3::identity();
    for step in &chain.steps {
        match step {
            Step::Fixed {
                translation,
                rotation,
            } => t *= fixed_isometry(translation, rotation),
            Step::Joint {
                kind,
                axis,
                dof,
                multiplier,
                offset,
                ..
            } => {
                let axis = Vector3::new(axis[0], axis[1], axis[2]);
                if let Some(frames) = frames.as_deref_mut() {
                    frames.push((
                        *dof,
                        *multiplier,
                        *kind,
                        t.rotation * axis,
                        t.translation.vector,
                    ));
                }
                let value = multiplier * q[*dof] + offset;
                t *= joint_motion(*kind, axis, value);
            }
        }
    }
    t
}

/// A joint's local transform at its driven value.
pub(crate) fn joint_motion(kind: JointKind, axis: Vector3<f64>, value: f64) -> Isometry3<f64> {
    match kind {
        JointKind::Revolute => Isometry3::from_parts(
            Translation3::identity(),
            UnitQuaternion::from_scaled_axis(axis * value),
        ),
        JointKind::Prismatic => {
            Isometry3::translation(axis.x * value, axis.y * value, axis.z * value)
        }
    }
}

/// The weighted error vector from the tip to the goal: the position error,
/// the rotation vector taking the tip's orientation to the goal's, or the
/// difference between the direction to a looked-at point and the aim axis,
/// each turn weighed by the solver's rotation weight.
pub(crate) fn error(chain: &Chain, tip: &Isometry3<f64>, goal: &Goal) -> DVector<f64> {
    let w = chain.solver.rotation_weight;
    let turn = |to: &UnitQuaternion<f64>| (to * tip.rotation.inverse()).scaled_axis() * w;
    match goal {
        Goal::Position(p) => {
            let e = p - tip.translation.vector;
            DVector::from_column_slice(&[e.x, e.y, e.z])
        }
        Goal::Pose(target) => {
            let e = target.translation.vector - tip.translation.vector;
            let r = turn(&target.rotation);
            DVector::from_column_slice(&[e.x, e.y, e.z, r.x, r.y, r.z])
        }
        Goal::Orientation(target) => {
            let r = turn(target);
            DVector::from_column_slice(&[r.x, r.y, r.z])
        }
        Goal::Direction { point, aim } => {
            let e = match (point - tip.translation.vector).try_normalize(1e-9) {
                Some(d) => (d - tip.rotation * aim) * w,
                None => Vector3::zeros(),
            };
            DVector::from_column_slice(&[e.x, e.y, e.z])
        }
    }
}

/// The errors, unweighted, of `joints` against `goal`: the position error in
/// metres and the orientation error in radians, each 0 where the goal does
/// not set it. A direction's orientation error is the angle between the aim
/// axis and the way to the point.
pub fn residual(chain: &Chain, joints: &[f64], goal: &Goal) -> (f64, f64) {
    let tip = fk(chain, joints);
    match goal {
        Goal::Position(p) => ((p - tip.translation.vector).norm(), 0.0),
        Goal::Pose(target) => (
            (target.translation.vector - tip.translation.vector).norm(),
            target.rotation.angle_to(&tip.rotation),
        ),
        Goal::Orientation(target) => (0.0, target.angle_to(&tip.rotation)),
        Goal::Direction { point, aim } => {
            match (point - tip.translation.vector).try_normalize(1e-9) {
                Some(d) => (0.0, (tip.rotation * aim).angle(&d)),
                None => (0.0, 0.0),
            }
        }
    }
}

/// The Jacobian of [`error`]'s quantity (what the tip has, of what the goal
/// sets) over the joints.
pub(crate) fn jacobian(chain: &Chain, q: &[f64], goal: &Goal) -> (Isometry3<f64>, DMatrix<f64>) {
    let mut frames = Vec::new();
    let tip = forward(chain, q, Some(&mut frames));
    let w = chain.solver.rotation_weight;
    let rows = match goal {
        Goal::Pose(_) => 6,
        _ => 3,
    };
    let mut j = DMatrix::zeros(rows, chain.dof());
    let p_tip = tip.translation.vector;
    // For a direction: the aim axis in the root's frame, and the unit vector
    // to the point and its distance. Turning the tip turns the aim; moving
    // the tip turns the way to the point the other way.
    let look = match goal {
        Goal::Direction { point, aim } => (point - p_tip)
            .try_normalize(1e-9)
            .map(|d| (tip.rotation * aim, d, (point - p_tip).norm())),
        _ => None,
    };
    for (dof, multiplier, kind, axis, origin) in frames {
        let (linear, angular) = match kind {
            JointKind::Revolute => (axis.cross(&(p_tip - origin)), axis),
            JointKind::Prismatic => (axis, Vector3::zeros()),
        };
        let column: Vec<f64> = match goal {
            Goal::Position(_) => linear.as_slice().to_vec(),
            Goal::Pose(_) => linear
                .iter()
                .copied()
                .chain(angular.iter().map(|a| a * w))
                .collect(),
            Goal::Orientation(_) => angular.iter().map(|a| a * w).collect(),
            Goal::Direction { .. } => match look {
                Some((a, d, r)) => ((angular.cross(&a) + (linear - d * d.dot(&linear)) / r) * w)
                    .as_slice()
                    .to_vec(),
                None => vec![0.0; 3],
            },
        };
        for (r, v) in column.iter().enumerate() {
            j[(r, dof)] += multiplier * v;
        }
    }
    // A held joint moves the tip, but no step moves it.
    for i in 0..chain.dof() {
        if chain.is_held(i) {
            j.column_mut(i).fill(0.0);
        }
    }
    (tip, j)
}

pub(crate) fn converged(chain: &Chain, q: &[f64], goal: &Goal) -> bool {
    let (p, r) = residual(chain, q, goal);
    reached(chain, p, r)
}

/// Whether errors `p` (m) and `r` (rad) are within the chain's tolerances.
fn reached(chain: &Chain, p: f64, r: f64) -> bool {
    p < chain.solver.position_tolerance && r < chain.solver.rotation_tolerance
}

/// Damped least squares from `q`, every iterate clamped to the limits.
pub(crate) fn descend(chain: &Chain, mut q: Vec<f64>, goal: &Goal) -> Vec<f64> {
    let n = chain.dof();
    let mut lambda = 1e-2;
    let mut cost = error(chain, &fk(chain, &q), goal).norm_squared();
    for _ in 0..ITERATIONS {
        if converged(chain, &q, goal) {
            break;
        }
        let (tip, mut j) = jacobian(chain, &q, goal);
        let e = error(chain, &tip, goal);
        // A joint at a limit that the descent would push past drops out of
        // this iteration, so the others take up the motion instead of the
        // step being clipped away.
        let gradient = j.transpose() * &e;
        for i in 0..n {
            let dof = &chain.joints[i];
            if (q[i] <= dof.min + 1e-12 && gradient[i] < 0.0)
                || (q[i] >= dof.max - 1e-12 && gradient[i] > 0.0)
            {
                j.column_mut(i).fill(0.0);
            }
        }
        let jt = j.transpose();
        let jjt = &j * &jt;
        let mut improved = false;
        for _ in 0..12 {
            let damped = &jjt + DMatrix::identity(jjt.nrows(), jjt.ncols()) * (lambda * lambda);
            let Some(solved) = damped.lu().solve(&e) else {
                lambda *= 4.0;
                continue;
            };
            let mut dq = &jt * solved;
            let largest = dq.amax();
            if largest > MAX_STEP {
                dq *= MAX_STEP / largest;
            }
            let candidate: Vec<f64> = (0..n)
                .map(|i| (q[i] + dq[i]).clamp(chain.joints[i].min, chain.joints[i].max))
                .collect();
            let candidate_cost = error(chain, &fk(chain, &candidate), goal).norm_squared();
            if candidate_cost < cost {
                q = candidate;
                cost = candidate_cost;
                lambda = (lambda / 3.0).max(1e-6);
                improved = true;
                break;
            }
            lambda *= 4.0;
        }
        if !improved {
            break;
        }
    }
    q
}

#[cfg(test)]
thread_local! {
    /// How many times this thread has drawn the restart seeds ([`seeds`]):
    /// what tests count to show a solve ran no restart search.
    pub(crate) static SEARCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The fixed sequence of restart seeds: a linear congruential generator over
/// each joint's range (a joint with no limits draws from one turn either way).
fn seeds(chain: &Chain) -> Vec<Vec<f64>> {
    #[cfg(test)]
    SEARCHES.with(|s| s.set(s.get() + 1));
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 11) as f64 / (1u64 << 53) as f64
    };
    let mut out = vec![chain
        .joints
        .iter()
        .map(|j| mid(j.min, j.max))
        .collect::<Vec<_>>()];
    for _ in 0..RESTARTS {
        out.push(
            chain
                .joints
                .iter()
                .map(|j| {
                    let (lo, hi) = range(j.min, j.max);
                    lo + (hi - lo) * next()
                })
                .collect(),
        );
    }
    out
}

fn range(min: f64, max: f64) -> (f64, f64) {
    let lo = if min.is_finite() {
        min
    } else {
        -std::f64::consts::PI
    };
    let hi = if max.is_finite() {
        max
    } else {
        std::f64::consts::PI
    };
    (lo, hi)
}

fn mid(min: f64, max: f64) -> f64 {
    let (lo, hi) = range(min, max);
    0.5 * (lo + hi)
}

/// Solve for the joints that bring the tip closest to `goal`, within the
/// limits, starting from `start`. When the start does not reach the goal the
/// solver restarts from the defaults, the middle of the ranges and a fixed
/// sequence of seeds, and returns the best; of equally good answers the
/// earliest wins, so a start that reaches keeps its branch. A held joint
/// stays where `start` has it in every restart.
pub fn ik(chain: &Chain, goal: &Goal, start: &[f64]) -> Solution {
    let cost = |q: &[f64]| {
        let (p, r) = residual(chain, q, goal);
        p * p + (r * chain.solver.rotation_weight).powi(2)
    };
    let start = chain.sanitize(start);
    let mut best = descend(chain, start.clone(), goal);
    if !converged(chain, &best, goal) {
        let mut best_cost = cost(&best);
        let starts = std::iter::once(chain.defaults()).chain(seeds(chain));
        for mut seed in starts {
            for (i, v) in seed.iter_mut().enumerate() {
                if chain.is_held(i) {
                    *v = start[i];
                }
            }
            let q = descend(chain, seed, goal);
            let c = cost(&q);
            if c < best_cost - 1e-15 {
                best = q;
                best_cost = c;
            }
            if converged(chain, &best, goal) {
                break;
            }
        }
    }
    let (position_error, rotation_error) = residual(chain, &best, goal);
    Solution {
        reached: reached(chain, position_error, rotation_error),
        joints: best,
        position_error,
        rotation_error,
    }
}

/// Metres of prismatic travel that count as one radian of revolute turn
/// where [`solve_near`] measures how far apart two joint vectors are.
pub const PRISMATIC_RADIAN: f64 = 0.1;

/// The kind of degree of freedom `i`: the kind of the first joint step it
/// drives (its leader; a mimic follows the same value).
pub(crate) fn dof_kind(chain: &Chain, i: usize) -> JointKind {
    chain
        .steps
        .iter()
        .find_map(|step| match step {
            Step::Joint { dof, kind, .. } if *dof == i => Some(*kind),
            _ => None,
        })
        .unwrap_or(JointKind::Revolute)
}

/// Whether degree of freedom `i` turns without limits, so that values a
/// whole turn apart are the same pose.
pub(crate) fn wraps(chain: &Chain, i: usize) -> bool {
    let j = &chain.joints[i];
    dof_kind(chain, i) == JointKind::Revolute
        && j.min == f64::NEG_INFINITY
        && j.max == f64::INFINITY
}

/// Solve afresh for joints that reach `goal`, choosing among the answers
/// the one nearest `reference`: for the moments a fresh solution is wanted,
/// such as a key or the release of a drag, where the next frames continue
/// from it ([`crate::tracking`]).
///
/// It runs eleven descents, from `reference`, from the defaults, from the
/// middle of each range, and from the eight fixed seeds [`ik`] restarts
/// from, and keeps every answer. A joint that turns without limits is moved
/// by whole turns to the value nearest `reference`. Of the answers that
/// reach the goal it returns the one nearest `reference`: the Euclidean
/// distance over the joints, a prismatic joint's metres divided by
/// [`PRISMATIC_RADIAN`]. When none reaches, it returns the one with the
/// least weighted error, the earliest of equals. A held joint stays where
/// `reference` has it. It runs every descent, so it costs several times
/// what [`ik`] does on a goal its start reaches.
pub fn solve_near(chain: &Chain, goal: &Goal, reference: &[f64]) -> Solution {
    solve_near_preferring(chain, goal, reference, |_| true)
}

/// Prefer the nearest reached answer that satisfies `preferred`. When
/// none do, keep the nearest reached answer as a witness that a declared
/// constraint separates the reference from an on-target endpoint.
pub(crate) fn solve_near_preferring(
    chain: &Chain,
    goal: &Goal,
    reference: &[f64],
    preferred: impl Fn(&[f64]) -> bool,
) -> Solution {
    let reference = chain.sanitize(reference);
    let cost = |q: &[f64]| {
        let (p, r) = residual(chain, q, goal);
        p * p + (r * chain.solver.rotation_weight).powi(2)
    };
    let scale: Vec<f64> = (0..chain.dof())
        .map(|i| match dof_kind(chain, i) {
            JointKind::Prismatic => 1.0 / PRISMATIC_RADIAN,
            JointKind::Revolute => 1.0,
        })
        .collect();
    let distance = |q: &[f64]| -> f64 {
        q.iter()
            .zip(&reference)
            .zip(&scale)
            .map(|((a, b), k)| ((a - b) * k).powi(2))
            .sum()
    };
    // A free-turning joint's value moved by whole turns to the nearest
    // `reference` has.
    let unwrap = |mut q: Vec<f64>| {
        let turn = 2.0 * std::f64::consts::PI;
        for (i, v) in q.iter_mut().enumerate() {
            if wraps(chain, i) {
                *v -= turn * ((*v - reference[i]) / turn).round();
            }
        }
        q
    };
    let starts = [reference.clone(), chain.defaults()]
        .into_iter()
        .chain(seeds(chain));
    // The nearest reached answer in each group, and the least-error answer
    // overall when no seed reaches the goal.
    let mut nearest_preferred: Option<(Vec<f64>, f64)> = None;
    let mut nearest: Option<(Vec<f64>, f64)> = None;
    let mut closest: Option<(Vec<f64>, f64)> = None;
    for mut seed in starts {
        for (i, v) in seed.iter_mut().enumerate() {
            if chain.is_held(i) {
                *v = reference[i];
            }
        }
        let q = unwrap(descend(chain, seed, goal));
        if converged(chain, &q, goal) {
            let d = distance(&q);
            let group = if preferred(&q) {
                &mut nearest_preferred
            } else {
                &mut nearest
            };
            if group.as_ref().is_none_or(|(_, best)| d < *best) {
                *group = Some((q.clone(), d));
            }
        }
        let c = cost(&q);
        if closest.as_ref().is_none_or(|(_, best)| c < best - 1e-15) {
            closest = Some((q, c));
        }
    }
    let best = nearest_preferred
        .or(nearest)
        .or(closest)
        .map(|(q, _)| q)
        .expect("at least the reference is tried");
    let (position_error, rotation_error) = residual(chain, &best, goal);
    Solution {
        reached: reached(chain, position_error, rotation_error),
        joints: best,
        position_error,
        rotation_error,
    }
}

/// How much a radian of joint motion away from the start costs, in metres of
/// tip error, in [`ik_near`].
pub const STAY_NEAR: f64 = 1e-2;
/// Past these errors [`ik_near`] treats its start as the wrong place to look
/// and solves as [`ik`] does, restarts included.
const NEAR_POSITION_LIMIT: f64 = 1e-2;
const NEAR_ROTATION_LIMIT: f64 = 0.1;
/// The most an exact finish may move any joint for [`ik_near`] to keep it.
const NEAR_FINISH: f64 = 0.05;

/// Solve for joints near `start` that bring the tip close to `goal`, within
/// the limits: the least of the tip's weighted error squared plus
/// ([`STAY_NEAR`] × the distance from the start) squared.
///
/// An exact descent then finishes from there, and is kept when it moves no
/// joint by more than [`NEAR_FINISH`]: away from singular poses that reaches
/// the goal. Near one, where reaching the goal exactly would swing joints by
/// a large angle for a small change in the goal, the finish is dropped and a
/// small error stays, so a goal that moves a little moves the joints a
/// little. A start
/// that leaves the tip further from the goal than [`NEAR_POSITION_LIMIT`] or
/// [`NEAR_ROTATION_LIMIT`] is in the wrong place, and the solve falls back to
/// [`ik`].
pub fn ik_near(chain: &Chain, goal: &Goal, start: &[f64]) -> Solution {
    let n = chain.dof();
    let q0 = chain.sanitize(start);
    let mu2 = STAY_NEAR * STAY_NEAR;
    let cost = |q: &[f64]| {
        let e = error(chain, &fk(chain, q), goal).norm_squared();
        let d: f64 = q.iter().zip(&q0).map(|(a, b)| (a - b) * (a - b)).sum();
        e + mu2 * d
    };
    let mut q = q0.clone();
    let mut c = cost(&q);
    let mut lambda = 1e-3;
    for _ in 0..ITERATIONS {
        let (tip, mut j) = jacobian(chain, &q, goal);
        let e = error(chain, &tip, goal);
        let pull = DVector::from_iterator(n, (0..n).map(|i| q0[i] - q[i]));
        let gradient = j.transpose() * &e + &pull * mu2;
        for i in 0..n {
            let dof = &chain.joints[i];
            if (q[i] <= dof.min + 1e-12 && gradient[i] < 0.0)
                || (q[i] >= dof.max - 1e-12 && gradient[i] > 0.0)
            {
                j.column_mut(i).fill(0.0);
            }
        }
        let jtj = j.transpose() * &j;
        let rhs = j.transpose() * &e + &pull * mu2;
        let mut improved = false;
        for _ in 0..12 {
            let m = &jtj + DMatrix::identity(n, n) * (mu2 + lambda * lambda);
            let Some(mut dq) = m.lu().solve(&rhs) else {
                lambda *= 4.0;
                continue;
            };
            let largest = dq.amax();
            if largest > MAX_STEP {
                dq *= MAX_STEP / largest;
            }
            let candidate: Vec<f64> = (0..n)
                .map(|i| (q[i] + dq[i]).clamp(chain.joints[i].min, chain.joints[i].max))
                .collect();
            let cc = cost(&candidate);
            if cc < c {
                let moved = dq.amax();
                q = candidate;
                c = cc;
                lambda = (lambda / 3.0).max(1e-9);
                improved = moved > 1e-12;
                break;
            }
            lambda *= 4.0;
        }
        if !improved {
            break;
        }
    }
    let finished = descend(chain, q.clone(), goal);
    if finished
        .iter()
        .zip(&q)
        .all(|(a, b)| (a - b).abs() <= NEAR_FINISH)
    {
        q = finished;
    }
    let (position_error, rotation_error) = residual(chain, &q, goal);
    if position_error > NEAR_POSITION_LIMIT || rotation_error > NEAR_ROTATION_LIMIT {
        return ik(chain, goal, start);
    }
    Solution {
        reached: reached(chain, position_error, rotation_error),
        joints: q,
        position_error,
        rotation_error,
    }
}

/// The step in blend weight [`ik_blend`] climbs by.
const BLEND_STEP: f64 = 0.05;

/// The joints for a chain whose goal is `target` blended with where `joints`
/// put the tip by `blend` ([`blend_goal`]), found by climbing the blend from
/// 0 in steps of [`BLEND_STEP`], each step's solve ([`ik_near`]) starting
/// from the last. It reads nothing but its arguments, so a frame solves the
/// same way whatever came before it; and since each step's goal is a small
/// move from the last, a swing a singular pose forces is spread across the
/// blend rather than taken at its first step.
pub fn ik_blend(
    chain: &Chain,
    kind: &Target,
    blend: f64,
    target: &[f64],
    joints: &[f64],
) -> Solution {
    let w = weight(blend);
    let steps = ((w / BLEND_STEP).ceil() as usize).max(1);
    let mut q = chain.sanitize(joints);
    let mut last = None;
    for k in 1..=steps {
        let wk = w * k as f64 / steps as f64;
        let goal = kind
            .goal(&blend_goal(chain, kind, wk, target, joints))
            .expect("a blended goal is a goal");
        let s = ik_near(chain, &goal, &q);
        q = s.joints.clone();
        last = Some((s, goal));
    }
    let (coarse, goal) = last.expect("at least one step");
    polish(chain, &goal, coarse)
}

/// Refine only the final blend result, without changing its selected branch
/// or the intermediate blend path. Convergence accuracy is separate from
/// the authored tolerances that report whether the result reached its goal.
fn polish(chain: &Chain, goal: &Goal, coarse: Solution) -> Solution {
    let mut precise = chain.clone();
    precise.solver.position_tolerance = precise.solver.position_tolerance.min(1e-10);
    precise.solver.rotation_tolerance = precise.solver.rotation_tolerance.min(1e-9);
    let candidate = descend(&precise, coarse.joints.clone(), goal);
    let safe = candidate.len() == chain.dof()
        && candidate
            .iter()
            .zip(&coarse.joints)
            .enumerate()
            .all(|(i, (a, b))| {
                a.is_finite()
                    && *a >= chain.joints[i].min
                    && *a <= chain.joints[i].max
                    && (a - b).abs() <= NEAR_FINISH
                    && (!chain.is_held(i) || a == b)
            });
    if !safe {
        return coarse;
    }
    let (position_error, rotation_error) = residual(chain, &candidate, goal);
    let cost = |p: f64, r: f64| p * p + (r * chain.solver.rotation_weight).powi(2);
    let candidate_cost = cost(position_error, rotation_error);
    let coarse_cost = cost(coarse.position_error, coarse.rotation_error);
    if !candidate_cost.is_finite() || !coarse_cost.is_finite() || candidate_cost >= coarse_cost {
        return coarse;
    }
    Solution {
        reached: reached(chain, position_error, rotation_error),
        joints: candidate,
        position_error,
        rotation_error,
    }
}

/// A blend weight clamped to `[0, 1]`; a missing or non-finite one is 0.
fn weight(blend: f64) -> f64 {
    if blend.is_finite() {
        blend.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// The goal a chain's IK solves to: where `joints` put the tip, moved toward
/// `target` by `blend` (0 the tip as the joints have it, 1 the target). A
/// position target moves the tip's position; a pose target also turns its
/// orientation, along the shorter arc. A target that is missing, of another
/// length, or not finite leaves the tip where the joints put it.
///
/// Blending goals, not the joint angles of two solves, keeps every blend a
/// pose the chain can be asked for: two solves can sit on different branches,
/// and their average is a pose neither would give.
pub fn blend_goal(
    chain: &Chain,
    kind: &Target,
    blend: f64,
    target: &[f64],
    joints: &[f64],
) -> Vec<f64> {
    kind.blend(&fk(chain, joints), blend, target)
}

/// [`blend_goal`] from a tip pose already worked out, for a mechanism whose
/// forward kinematics is not a serial chain's.
pub fn blend_from(tip: &Isometry3<f64>, blend: f64, target: &[f64], len: usize) -> Vec<f64> {
    let w = weight(blend);
    let at = tip.translation.vector;
    let valid = target.len() == len && target.iter().all(|v| v.is_finite());
    let to = if valid {
        Vector3::new(target[0], target[1], target[2])
    } else {
        at
    };
    let p = at + (to - at) * w;
    if len == 3 {
        return vec![p.x, p.y, p.z];
    }
    let q = if valid {
        let goal = UnitQuaternion::from_quaternion(Quaternion::new(
            target[6], target[3], target[4], target[5],
        ));
        tip.rotation.try_slerp(&goal, w, 1e-9).unwrap_or(goal)
    } else {
        tip.rotation
    };
    let q = q.quaternion();
    vec![p.x, p.y, p.z, q.i, q.j, q.k, q.w]
}

/// The chain's joints: exactly the keyed `joints` where `blend` is 0, and
/// otherwise `ik`, the solve to the blended goal ([`blend_goal`]). At 0 the
/// goal is where the joints already put the tip, so the solve would return
/// them anyway; taking them as they are keeps a joints-only stretch exact. A
/// missing or non-finite entry on one side takes the other side's value, so
/// a level that has not been written yet does not poison the result.
pub fn resolve(blend: f64, ik: &[f64], joints: &[f64]) -> Vec<f64> {
    let w = weight(blend);
    let n = ik.len().max(joints.len());
    (0..n)
        .map(|i| {
            let a = ik.get(i).copied().filter(|v| v.is_finite());
            let b = joints.get(i).copied().filter(|v| v.is_finite());
            match (a, b) {
                (Some(a), Some(b)) => {
                    if w > 0.0 {
                        a
                    } else {
                        b
                    }
                }
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => f64::NAN,
            }
        })
        .collect()
}

#[cfg(test)]
mod polish_tests {
    use super::*;
    use crate::chain::{Dof, Solver};

    fn chain() -> Chain {
        Chain {
            root: "root".into(),
            tip: "tip".into(),
            joints: vec![Dof {
                id: "turn".into(),
                name: "turn".into(),
                min: -1.5,
                max: 1.5,
                default: 0.0,
            }],
            steps: vec![
                Step::Joint {
                    name: "turn".into(),
                    kind: JointKind::Revolute,
                    axis: [0., 0., 1.],
                    dof: 0,
                    multiplier: 1.,
                    offset: 0.,
                },
                Step::Fixed {
                    translation: [1., 0., 0.],
                    rotation: [0., 0., 0., 1.],
                },
            ],
            held: Vec::new(),
            solver: Solver {
                rotation_weight: 0.2,
                position_tolerance: 1e-5,
                rotation_tolerance: 1e-4,
            },
        }
    }

    fn coarse(chain: &Chain, q: f64, goal: &Goal) -> Solution {
        let (p, r) = residual(chain, &[q], goal);
        Solution {
            joints: vec![q],
            position_error: p,
            rotation_error: r,
            reached: reached(chain, p, r),
        }
    }

    #[test]
    fn polish_keeps_coarse_when_finish_exceeds_branch_guard() {
        let c = chain();
        let goal = Goal::Pose(fk(&c, &[0.5]));
        let original = coarse(&c, 0., &goal);
        assert_eq!(polish(&c, &goal, original.clone()), original);
    }

    #[test]
    fn polish_keeps_held_and_nonimproving_results_exact() {
        let c = chain().holding(&["turn".into()]);
        let goal = Goal::Pose(fk(&c, &[0.01]));
        let original = coarse(&c, 0., &goal);
        assert_eq!(polish(&c, &goal, original.clone()), original);
        let c = chain();
        let goal = Goal::Pose(fk(&c, &[0.3]));
        let original = coarse(&c, 0.3, &goal);
        assert_eq!(polish(&c, &goal, original.clone()), original);
        let invalid = Goal::Position(Vector3::new(f64::NAN, 0., 0.));
        assert_eq!(polish(&c, &invalid, original.clone()), original);
    }

    #[test]
    fn polish_refines_with_original_diagnostic_tolerances_and_limits() {
        let c = chain();
        let goal = Goal::Pose(fk(&c, &[0.3]));
        let original = coarse(&c, 0.3 - 1e-6, &goal);
        assert!(original.reached);
        let result = polish(&c, &goal, original.clone());
        assert!(result.reached);
        assert!(result.position_error < 1e-10 && result.rotation_error < 1e-9);
        assert!((result.joints[0] - 0.3).abs() < 1e-9);
        assert_eq!(result, polish(&c, &goal, original));
    }
}
