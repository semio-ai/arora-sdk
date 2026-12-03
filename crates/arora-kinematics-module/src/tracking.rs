//! Inverse kinematics that follows a moving target continuously.
//!
//! [`track`] takes one bounded step from the previous answer toward a goal:
//! a damped least-squares solve within the joint limits that moves no
//! revolute joint further than [`Options::max_step`] and no prismatic joint
//! further than [`Options::max_slide`], in at most [`Options::iterations`]
//! iterations. It never restarts and draws no seeds, so a small move of the
//! goal is a small move of the joints wherever a nearby solution exists;
//! where none does (out of reach, at a limit, through a singular pose) the
//! joints lag behind the goal by at most the cap a call and say so
//! ([`Status`]).
//!
//! [`Continuation`] walks a path of goals on a grid fixed in the path's own
//! parameter, so callers that sample the same path at different rates, or
//! seek on it, get the same joints at the same parameter.
//!
//! [`crate::kinematics::solve_near`] is the fresh solve for the moments a
//! new answer is wanted (a key, the release of a drag): it searches, and
//! picks the answer nearest a reference.
//!
//! Every function here is a pure function of its arguments: no clock, no
//! randomness, no threads. One set of inputs gives one answer bit for bit
//! on one platform; native and `wasm32` builds can differ in the last bit,
//! as their math libraries do.

use nalgebra::{DMatrix, DVector, Isometry3, Translation3};
use serde::Serialize;

use crate::chain::{Chain, JointKind};
use crate::kinematics::{self, Goal};

/// How a tracking step and a continuation behave. [`Options::default`] is
/// what a chain playing an animation wants. A field that is not finite, or
/// is out of its range, takes its default.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    /// The most a revolute joint may turn in one call of [`track`], in
    /// radians (positive).
    pub max_step: f64,
    /// The most a prismatic joint may slide in one call of [`track`], in
    /// metres (positive).
    pub max_slide: f64,
    /// The most damped least-squares iterations one call runs; the next call
    /// continues where it stopped.
    pub iterations: usize,
    /// An iteration that moves no joint by more than this ends the call
    /// (non-negative).
    pub min_step: f64,
    /// The most a [`Continuation`]'s goal moves, in metres, between two
    /// points of its grid (positive).
    pub position_spacing: f64,
    /// The most a [`Continuation`]'s goal turns, in radians, between two
    /// points of its grid (positive).
    pub rotation_spacing: f64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_step: 0.1,
            max_slide: 0.01,
            iterations: 20,
            min_step: 1e-6,
            position_spacing: 0.01,
            rotation_spacing: 0.05,
        }
    }
}

impl Options {
    /// These options with each field that is not finite or is out of its
    /// range replaced by its default.
    fn checked(&self) -> Options {
        let d = Options::default();
        let positive = |v: f64, default: f64| if v.is_finite() && v > 0.0 { v } else { default };
        let non_negative = |v: f64, default: f64| {
            if v.is_finite() && v >= 0.0 {
                v
            } else {
                default
            }
        };
        Options {
            max_step: positive(self.max_step, d.max_step),
            max_slide: positive(self.max_slide, d.max_slide),
            iterations: self.iterations,
            min_step: non_negative(self.min_step, d.min_step),
            position_spacing: positive(self.position_spacing, d.position_spacing),
            rotation_spacing: positive(self.rotation_spacing, d.rotation_spacing),
        }
    }
}

/// How a tracking step left the goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    /// Within the chain's tolerances.
    OnTarget,
    /// Not within tolerance, and the call brought the error down (by at
    /// least a thousandth of its square): it was held back by the per-call
    /// cap, the iteration budget, a joint limit or a singular pose, and the
    /// next call continues toward the goal.
    Lagging,
    /// Not within tolerance, and the call did not bring the error down: from
    /// here no small move brings the tip nearer (the goal is out of reach,
    /// or limits pin the joints), or the goal is not finite. The joints stay
    /// where they are or barely move. A caller that wants an answer
    /// elsewhere asks for one with [`kinematics::solve_near`].
    NoProgress,
}

/// What a tracking step returns.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Tracked {
    /// The joints, indexed as [`Chain::joints`], within the limits.
    pub joints: Vec<f64>,
    /// Distance from the tip to the goal's position, in metres; 0 where the
    /// goal sets no position.
    pub position_error: f64,
    /// Angle between the tip's and the goal's orientation, in radians; 0
    /// where the goal sets no orientation.
    pub rotation_error: f64,
    pub status: Status,
    /// The damped least-squares iterations the call ran.
    pub iterations: usize,
}

/// One tracking step for `chain` toward `goal` from `previous` (sanitized
/// first: a missing or non-finite joint takes its default, every joint is
/// clamped to its limits). A held joint stays where `previous` has it.
///
/// Each iteration is a damped least-squares step on the tip's weighted
/// error squared, with every joint within its limits. It starts from
/// `previous` and takes the least motion that serves (a minimum-norm step,
/// where a prismatic joint's cap counts as a revolute one's), so of nearly
/// equal answers it stays near the one it had; it adds no pull toward
/// `previous` that could hold the tip off a goal it can reach. A
/// joint at a limit that the step would push past drops out of the
/// iteration and the others take up the motion, so the chain slides along
/// the limit. The iterations themselves are not capped. When the call's answer lies further from `previous` than the
/// caps ([`Options::max_step`], [`Options::max_slide`]), the joints move
/// along the straight line toward it as far as the first cap allows: a
/// chain far from its goal moves straight toward the answer, a cap at a
/// time, and the next call aims at the same answer again. Where the
/// error's gradient vanishes short of the goal (a stretched, singular
/// pose), a step along the direction of the error's most negative
/// curvature lets the descent leave it. A call that would lower the error
/// squared by less than a thousandth returns `previous` unchanged. The call stops at the chain's
/// tolerances, when an iteration moves no joint more than
/// [`Options::min_step`], at the cap, or after [`Options::iterations`]
/// iterations. A goal that is not finite moves nothing.
pub fn track(chain: &Chain, goal: &Goal, previous: &[f64], options: &Options) -> Tracked {
    let start = chain.sanitize(previous);
    let (joints, status, iterations) = if goal_is_finite(goal) {
        let problem = SerialProblem {
            chain,
            goal,
            start: &start,
        };
        step(&problem, &start, options)
    } else {
        (start, Status::NoProgress, 0)
    };
    let (position_error, rotation_error) = kinematics::residual(chain, &joints, goal);
    Tracked {
        joints,
        position_error,
        rotation_error,
        status,
        iterations,
    }
}

/// Whether every number of `goal` is finite.
fn goal_is_finite(goal: &Goal) -> bool {
    match goal {
        Goal::Position(p) => p.iter().all(|v| v.is_finite()),
        Goal::Pose(p) => p.to_homogeneous().iter().all(|v| v.is_finite()),
        Goal::Orientation(q) => q.coords.iter().all(|v| v.is_finite()),
        Goal::Direction { point, aim } => point.iter().chain(aim.iter()).all(|v| v.is_finite()),
    }
}

/// The straight path from `from` to `to`, as a function of its parameter
/// from 0 to 1: positions along the line, orientations along the shorter
/// arc, a direction's point along the line with `from`'s aim. At exactly
/// half a turn apart the two arcs are equally short, and the orientation
/// turns whichever way the quaternions' signs make shorter. `None` when the
/// two goals are of different kinds or aim different axes.
pub fn line(from: &Goal, to: &Goal) -> Option<impl Fn(f64) -> Goal> {
    let compatible = match (from, to) {
        (Goal::Position(_), Goal::Position(_))
        | (Goal::Pose(_), Goal::Pose(_))
        | (Goal::Orientation(_), Goal::Orientation(_)) => true,
        (Goal::Direction { aim: a, .. }, Goal::Direction { aim: b, .. }) => a == b,
        _ => false,
    };
    let (from, to) = (*from, *to);
    compatible.then_some(move |s: f64| match (from, to) {
        (Goal::Position(a), Goal::Position(b)) => Goal::Position(a.lerp(&b, s)),
        (Goal::Pose(a), Goal::Pose(b)) => Goal::Pose(Isometry3::from_parts(
            Translation3::from(a.translation.vector.lerp(&b.translation.vector, s)),
            a.rotation
                .try_slerp(&b.rotation, s, 1e-9)
                .unwrap_or(b.rotation),
        )),
        (Goal::Orientation(a), Goal::Orientation(b)) => {
            Goal::Orientation(a.try_slerp(&b, s, 1e-9).unwrap_or(b))
        }
        (Goal::Direction { point: a, aim }, Goal::Direction { point: b, .. }) => Goal::Direction {
            point: a.lerp(&b, s),
            aim,
        },
        _ => unreachable!("the kinds were checked"),
    })
}

/// How far apart two goals of one kind are: metres of position and radians
/// of turn, each 0 where the kind sets none. A direction's point counts as
/// a position.
fn goal_distance(a: &Goal, b: &Goal) -> (f64, f64) {
    match (a, b) {
        (Goal::Position(a), Goal::Position(b)) => ((a - b).norm(), 0.0),
        (Goal::Pose(a), Goal::Pose(b)) => (
            (a.translation.vector - b.translation.vector).norm(),
            a.rotation.angle_to(&b.rotation),
        ),
        (Goal::Orientation(a), Goal::Orientation(b)) => (0.0, a.angle_to(b)),
        (Goal::Direction { point: a, .. }, Goal::Direction { point: b, .. }) => {
            ((a - b).norm(), 0.0)
        }
        _ => (0.0, 0.0),
    }
}

/// How many equal parts a [`Continuation`] first measures its path in.
const MEASURE: usize = 64;
/// The most grid points a [`Continuation`] lays on one path.
const MOST_POINTS: usize = 100_000;
/// Every this many grid points a [`Continuation`] keeps the joints, so a
/// seek back walks at most this many points again.
const CHECKPOINT: usize = 64;

/// A chain following a path of goals from joints that meet its start.
///
/// The path is a function of a parameter from 0 to 1. The continuation lays
/// a grid of equal parameter steps over it, fine enough that the goal moves
/// at most [`Options::position_spacing`] and turns at most
/// [`Options::rotation_spacing`] between any two neighbouring grid points
/// (up to 100,000 points), and solves each grid point with one [`track`]
/// call from the one before. The joints at a parameter are one more call
/// from the grid point at or before it. The grid depends on the path alone,
/// so the joints at a parameter do not depend on which parameters were asked
/// for before: sampling at any rate, or seeking, gives the same answer. The
/// continuation walks on from the last grid point it reached, and keeps the
/// joints at every 64th grid point, from which a seek back walks again.
pub struct Continuation<F> {
    path: F,
    points: usize,
    options: Options,
    /// The answers at grid points 0, 64, 128, … reached so far.
    checkpoints: Vec<Tracked>,
    /// The last grid point solved, and its answer.
    at: usize,
    reached: Tracked,
}

impl<F: Fn(f64) -> Goal> Continuation<F> {
    /// A continuation of `chain` along `path` from `start`, the joints at the
    /// path's parameter 0. `None` when a goal sampled to lay the grid is not
    /// finite.
    pub fn new(chain: &Chain, path: F, start: &[f64], options: Options) -> Option<Self> {
        let options = options.checked();
        let points = grid(&path, &options)?;
        let reached = track(chain, &path(0.0), start, &options);
        Some(Continuation {
            path,
            points,
            options,
            checkpoints: vec![reached.clone()],
            at: 0,
            reached,
        })
    }

    /// The number of grid steps from parameter 0 to 1.
    pub fn points(&self) -> usize {
        self.points
    }

    /// The joints at path parameter `s`, clamped to `[0, 1]` (a non-finite
    /// `s` is 0). Where the path's goal is not finite, the joints stay at
    /// the grid point before it and the status is
    /// [`Status::NoProgress`].
    pub fn at(&mut self, chain: &Chain, s: f64) -> Tracked {
        let s = if s.is_finite() {
            s.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let scaled = s * self.points as f64;
        // A parameter within rounding of a grid point is that point.
        let point = ((scaled + 1e-9).floor() as usize).min(self.points);
        let on_point = (scaled - point as f64).abs() <= 1e-9;
        if point < self.at {
            let checkpoint = point / CHECKPOINT;
            self.at = checkpoint * CHECKPOINT;
            self.reached = self.checkpoints[checkpoint].clone();
        }
        while self.at < point {
            self.at += 1;
            let goal = (self.path)(self.at as f64 / self.points as f64);
            self.reached = track(chain, &goal, &self.reached.joints, &self.options);
            if self.at.is_multiple_of(CHECKPOINT) && self.checkpoints.len() == self.at / CHECKPOINT
            {
                self.checkpoints.push(self.reached.clone());
            }
        }
        if on_point {
            self.reached.clone()
        } else {
            track(chain, &(self.path)(s), &self.reached.joints, &self.options)
        }
    }
}

/// The number of grid steps that keep every step of `path`'s goal within
/// the spacings, or `None` when a sampled goal is not finite. It measures
/// [`MEASURE`] equal parts, sizes the grid by the fastest, then checks every
/// step of that grid and refines it until none is too long.
fn grid<F: Fn(f64) -> Goal>(path: &F, options: &Options) -> Option<usize> {
    // The most any of `parts` equal steps moves, as a fraction of the
    // spacings; `None` on a goal that is not finite.
    let longest = |parts: usize| -> Option<f64> {
        let mut last = path(0.0);
        if !goal_is_finite(&last) {
            return None;
        }
        let mut most: f64 = 0.0;
        for k in 1..=parts {
            let next = path(k as f64 / parts as f64);
            if !goal_is_finite(&next) {
                return None;
            }
            let (p, r) = goal_distance(&last, &next);
            most = most
                .max(p / options.position_spacing)
                .max(r / options.rotation_spacing);
            last = next;
        }
        Some(most)
    };
    let sized = |parts: usize, ratio: f64| -> usize {
        ((parts as f64 * ratio).ceil().min(MOST_POINTS as f64) as usize).max(1)
    };
    let mut points = sized(MEASURE, longest(MEASURE)?);
    for _ in 0..8 {
        let ratio = longest(points)?;
        if ratio <= 1.0 || points == MOST_POINTS {
            return Some(points);
        }
        points = sized(points, ratio).max(points + 1);
    }
    longest(points)?;
    Some(points)
}

/// Margins' values and their gradients, one row per margin.
pub(crate) type Margins = (DVector<f64>, DMatrix<f64>);

/// What the tracking solve works on, whatever the mechanism: variables
/// within bounds, a residual to bring to zero with its Jacobian, and
/// optional inequality margins with their gradients.
///
/// A serial chain's variables are its joints and its residual the tip's
/// weighted error. A parallel mechanism's variables are the platform pose,
/// its motors come from the closed form per rod, and its margins are each
/// rod's reach and any extra margins of the caller.
pub(crate) trait Problem {
    /// How many variables there are.
    fn variables(&self) -> usize;
    /// Variable `i`'s lower and upper bound; equal bounds hold it.
    fn bounds(&self, i: usize) -> (f64, f64);
    /// The most variable `i` may move in one call.
    fn cap(&self, i: usize, options: &Options) -> f64;
    /// The residual at `x`: what the variables should bring to zero.
    fn residual(&self, x: &[f64]) -> DVector<f64>;
    /// The residual at `x` and its Jacobian over the variables.
    fn linearize(&self, x: &[f64]) -> (DVector<f64>, DMatrix<f64>);
    /// Whether `x` meets the goal within the problem's tolerances.
    fn converged(&self, x: &[f64]) -> bool;
    /// The margins at `x`, each non-negative where `x` is valid, and their
    /// gradients (one row per margin); `None` where there are none.
    fn margins(&self, _x: &[f64]) -> Option<Margins> {
        None
    }
}

/// A serial chain toward a goal, from a start that fixes its held joints.
struct SerialProblem<'a> {
    chain: &'a Chain,
    goal: &'a Goal,
    start: &'a [f64],
}

impl Problem for SerialProblem<'_> {
    fn variables(&self) -> usize {
        self.chain.dof()
    }

    fn bounds(&self, i: usize) -> (f64, f64) {
        if self.chain.is_held(i) {
            (self.start[i], self.start[i])
        } else {
            (self.chain.joints[i].min, self.chain.joints[i].max)
        }
    }

    fn cap(&self, i: usize, options: &Options) -> f64 {
        match kinematics::dof_kind(self.chain, i) {
            JointKind::Revolute => options.max_step,
            JointKind::Prismatic => options.max_slide,
        }
    }

    fn residual(&self, x: &[f64]) -> DVector<f64> {
        -kinematics::error(self.chain, &kinematics::fk(self.chain, x), self.goal)
    }

    fn linearize(&self, x: &[f64]) -> (DVector<f64>, DMatrix<f64>) {
        let (tip, j) = kinematics::jacobian(self.chain, x, self.goal);
        (-kinematics::error(self.chain, &tip, self.goal), j)
    }

    fn converged(&self, x: &[f64]) -> bool {
        kinematics::converged(self.chain, x, self.goal)
    }
}

/// The error's gradient, relative to the error and the Jacobian's size,
/// under which it counts as vanished and [`escape`] probes the joints.
const VANISHING: f64 = 1e-8;
/// The least fall in the error squared, as a fraction of where the call
/// started, for a call to count as progress.
const PROGRESS: f64 = 1e-3;

/// The tracking step over any [`Problem`] (see [`track`] for what it does).
/// Returns the variables, the status and the iterations run.
pub(crate) fn step<P: Problem>(
    problem: &P,
    start: &[f64],
    options: &Options,
) -> (Vec<f64>, Status, usize) {
    let options = options.checked();
    let n = problem.variables();
    let (lo, hi): (Vec<f64>, Vec<f64>) = (0..n).map(|i| problem.bounds(i)).unzip();
    let x0: Vec<f64> = (0..n).map(|i| start[i].clamp(lo[i], hi[i])).collect();
    if problem.converged(&x0) {
        return (x0, Status::OnTarget, 0);
    }
    if n == 0 {
        return (x0, Status::NoProgress, 0);
    }
    let caps: Vec<f64> = (0..n).map(|i| problem.cap(i, &options)).collect();
    // The solve runs in variables measured in caps relative to the revolute
    // one, so a metre of slide and a radian of turn weigh what their caps
    // say they are worth.
    let unit: Vec<f64> = caps.iter().map(|c| c / options.max_step).collect();
    let squared = |x: &[f64]| problem.residual(x).norm_squared();
    let start_error = squared(&x0);
    let mut x = x0.clone();
    let mut margins = problem.margins(&x);
    let mut lambda = 1e-3;
    let mut iterations = 0;
    while iterations < options.iterations && !problem.converged(&x) {
        iterations += 1;
        let (r, mut j) = problem.linearize(&x);
        let c = squared(&x);
        for (i, mut column) in j.column_iter_mut().enumerate() {
            column *= unit[i];
        }
        // Half the error squared's gradient; the step goes against it. A
        // variable at a bound it would be pushed past, or held, drops out.
        let gradient = j.tr_mul(&r);
        let frozen: Vec<bool> = (0..n)
            .map(|i| {
                lo[i] >= hi[i]
                    || (x[i] <= lo[i] + 1e-12 && gradient[i] > 0.0)
                    || (x[i] >= hi[i] - 1e-12 && gradient[i] < 0.0)
            })
            .collect();
        for (i, _) in frozen.iter().enumerate().filter(|(_, f)| **f) {
            j.column_mut(i).fill(0.0);
        }
        // Where the gradient vanishes short of the goal the descent cannot
        // leave by itself.
        let rhs = -j.tr_mul(&r);
        let stalled = rhs.norm() <= VANISHING * r.norm() * j.norm().max(1.0);
        let jtj = j.tr_mul(&j);
        let mut moved = None;
        if rhs.amax() > 0.0 {
            for _ in 0..8 {
                let damped = &jtj + DMatrix::identity(n, n) * (lambda * lambda);
                let Some(mut dq) = damped.cholesky().map(|c| c.solve(&rhs)) else {
                    lambda *= 4.0;
                    continue;
                };
                for i in 0..n {
                    dq[i] = if frozen[i] { 0.0 } else { dq[i] * unit[i] };
                }
                let candidate = match &margins {
                    Some(at) => within_margins(problem, &x, dq, at, &frozen, &lo, &hi),
                    None => Some((clamp(&x, &dq, &lo, &hi), None)),
                };
                let Some((candidate, candidate_margins)) = candidate else {
                    lambda *= 4.0;
                    continue;
                };
                if squared(&candidate) < c {
                    moved = Some(largest_change(&candidate, &x));
                    x = candidate;
                    margins = candidate_margins;
                    lambda = (lambda / 3.0).max(1e-6);
                    break;
                }
                lambda *= 4.0;
            }
        }
        match moved {
            Some(step) if step > options.min_step => {}
            Some(_) => break,
            None if !stalled => break,
            None => match escape(problem, &x, &x0, (&caps, &unit), (&lo, &hi), &margins) {
                Some(better) => {
                    x = better;
                    margins = problem.margins(&x);
                }
                None => break,
            },
        }
    }
    // The call's whole move, cut back along its own direction to the caps
    // when it leaves them, and halved further while that point would not
    // lower the error or would cross a margin.
    let (capped, mut scale) = cap_scale(&x0, &x, &caps);
    if capped {
        let along =
            |t: f64| -> Vec<f64> { x0.iter().zip(&x).map(|(a, b)| a + (b - a) * t).collect() };
        let start_margins = problem.margins(&x0);
        let mut found = None;
        for _ in 0..12 {
            let y = along(scale);
            let inside = match (&start_margins, problem.margins(&y)) {
                (Some(before), Some(after)) => kept(&after.0, &before.0),
                (None, _) => true,
                (Some(_), None) => false,
            };
            if inside && squared(&y) < start_error {
                found = Some(y);
                break;
            }
            scale *= 0.5;
        }
        x = found.unwrap_or_else(|| x0.clone());
    }
    if problem.converged(&x) {
        (x, Status::OnTarget, iterations)
    } else if squared(&x) < start_error * (1.0 - PROGRESS) {
        (x, Status::Lagging, iterations)
    } else {
        // Too little gained to be worth a move: the joints hold, so a goal
        // that stays put leaves them exactly where they are.
        (x0, Status::NoProgress, iterations)
    }
}

/// The largest change of any variable between `a` and `b`.
fn largest_change(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f64::max)
}

/// Whether the move from `x0` to `x` leaves the caps, and the fraction of
/// it that reaches the first cap (1 when it does not leave them).
fn cap_scale(x0: &[f64], x: &[f64], caps: &[f64]) -> (bool, f64) {
    let scale = x0
        .iter()
        .zip(x)
        .zip(caps)
        .map(|((a, b), cap)| {
            let d = (b - a).abs();
            if d > *cap {
                cap / d
            } else {
                1.0
            }
        })
        .fold(1.0, f64::min);
    (scale < 1.0, scale)
}

/// Where the error's gradient vanishes short of the goal (a saddle, such
/// as a stretched chain asked to bend): the direction of most negative
/// curvature of the error squared, from a central-difference Hessian over
/// the free variables (in the solve's units, `unit`), tried both ways at
/// the cap and then at halves of it, within the bounds, the caps and the
/// margins. The first length at which a way lowers the error gives the
/// better of the two ways; `None` at a true minimum or when no length
/// lowers it.
fn escape<P: Problem>(
    problem: &P,
    x: &[f64],
    x0: &[f64],
    (caps, unit): (&[f64], &[f64]),
    (lo, hi): (&[f64], &[f64]),
    margins: &Option<Margins>,
) -> Option<Vec<f64>> {
    let n = x.len();
    let free: Vec<usize> = (0..n).filter(|&i| lo[i] < hi[i]).collect();
    let gradient = |y: &[f64]| {
        let (r, j) = problem.linearize(y);
        j.tr_mul(&r)
    };
    let h = 1e-4;
    let mut hessian = DMatrix::zeros(free.len(), free.len());
    for (c, &i) in free.iter().enumerate() {
        let mut ahead = x.to_vec();
        let mut behind = x.to_vec();
        ahead[i] += h * unit[i];
        behind[i] -= h * unit[i];
        let column = (gradient(&ahead) - gradient(&behind)) / (2.0 * h);
        for (r, &k) in free.iter().enumerate() {
            hessian[(r, c)] = column[k] * unit[k];
        }
    }
    let symmetric = (&hessian + hessian.transpose()) * 0.5;
    let eigen = symmetric.symmetric_eigen();
    let (lowest, value) =
        eigen
            .eigenvalues
            .iter()
            .enumerate()
            .fold(
                (0, f64::INFINITY),
                |best, (k, v)| if *v < best.1 { (k, *v) } else { best },
            );
    if value.is_nan() || value >= 0.0 {
        return None;
    }
    let direction = eigen.eigenvectors.column(lowest);
    let here = problem.residual(x).norm_squared();
    let mut length = caps
        .iter()
        .zip(unit)
        .map(|(c, u)| c / u)
        .fold(f64::INFINITY, f64::min);
    for _ in 0..8 {
        let mut best: Option<(Vec<f64>, f64)> = None;
        for sign in [1.0, -1.0] {
            let mut y = x.to_vec();
            for (r, &i) in free.iter().enumerate() {
                y[i] = (y[i] + sign * length * direction[r] * unit[i])
                    .clamp(lo[i], hi[i])
                    .clamp(x0[i] - caps[i], x0[i] + caps[i]);
            }
            if let Some(at) = margins {
                match problem.margins(&y) {
                    Some(m) if kept(&m.0, &at.0) => {}
                    _ => continue,
                }
            }
            let e = problem.residual(&y).norm_squared();
            if e < here && best.as_ref().is_none_or(|(_, b)| e < *b) {
                best = Some((y, e));
            }
        }
        if let Some((y, _)) = best {
            return Some(y);
        }
        length *= 0.5;
    }
    None
}

/// `x + dq`, clamped to the bounds.
fn clamp(x: &[f64], dq: &DVector<f64>, lo: &[f64], hi: &[f64]) -> Vec<f64> {
    x.iter()
        .enumerate()
        .map(|(i, v)| (v + dq[i]).clamp(lo[i], hi[i]))
        .collect()
}

/// Whether margins `after` are each non-negative, or for one negative
/// `before`, no lower than it was.
fn kept(after: &DVector<f64>, before: &DVector<f64>) -> bool {
    after
        .iter()
        .zip(before.iter())
        .all(|(a, b)| *a >= b.min(0.0))
}

/// The step `dq` from `x` kept within the margins: where it ends outside
/// one, a few Newton steps along the violated margins' gradients bring it
/// back a hair inside, which takes out the part of the step that pushed
/// into them and keeps the part along their boundary; failing that, the
/// step is halved until no margin ends below zero (or below where it
/// started, for one already negative).
/// Returns the new point and its margins, or `None` when no halving keeps
/// them.
fn within_margins<P: Problem>(
    problem: &P,
    x: &[f64],
    mut dq: DVector<f64>,
    (g, _): &Margins,
    frozen: &[bool],
    lo: &[f64],
    hi: &[f64],
) -> Option<(Vec<f64>, Option<Margins>)> {
    let n = x.len();
    let free = |rows: &[usize], gradients: &DMatrix<f64>| {
        DMatrix::from_fn(rows.len(), n, |r, c| {
            if frozen[c] {
                0.0
            } else {
                gradients[(rows[r], c)]
            }
        })
    };
    for _ in 0..12 {
        let mut candidate = clamp(x, &dq, lo, hi);
        let mut at = problem.margins(&candidate)?;
        for _ in 0..RESTORE_STEPS {
            if kept(&at.0, g) {
                return Some((candidate, Some(at)));
            }
            let rows: Vec<usize> = (0..at.0.len())
                .filter(|&k| at.0[k] < g[k].min(0.0))
                .collect();
            let a = free(&rows, &at.1);
            let short = DVector::from_iterator(
                rows.len(),
                rows.iter().map(|&k| g[k].min(0.0) + HAIR - at.0[k]),
            );
            let gram = &a * a.transpose() + DMatrix::identity(rows.len(), rows.len()) * 1e-12;
            let Some(y) = gram.lu().solve(&short) else {
                break;
            };
            let correction = a.transpose() * y;
            candidate = candidate
                .iter()
                .enumerate()
                .map(|(i, v)| (v + correction[i]).clamp(lo[i], hi[i]))
                .collect();
            at = problem.margins(&candidate)?;
        }
        if kept(&at.0, g) {
            return Some((candidate, Some(at)));
        }
        dq *= 0.5;
    }
    None
}

/// How many Newton steps [`within_margins`] takes to bring a step that ends
/// outside a margin back inside.
const RESTORE_STEPS: usize = 4;
/// How far inside a margin [`within_margins`] aims when it restores a step,
/// in the margin's own units, so rounding does not leave it just outside.
const HAIR: f64 = 1e-12;

#[cfg(test)]
mod tests;
