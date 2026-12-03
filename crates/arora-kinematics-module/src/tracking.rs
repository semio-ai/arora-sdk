//! Inverse kinematics that follows a moving target continuously.
//!
//! [`track`] takes one bounded step from the previous answer toward a goal:
//! damped least-squares iterations within the joint limits, each accepted
//! only if it lowers the error, that together move no revolute joint
//! further than [`Options::max_step`] and no prismatic joint further than
//! [`Options::max_slide`], in at most [`Options::iterations`] iterations. It never restarts and draws no seeds, so a small move of the
//! goal is a small move of the joints wherever a nearby solution exists;
//! where none does (out of reach, at a limit, through a singular pose) the
//! joints lag behind the goal by at most the cap a call and say so
//! ([`Status`]).
//!
//! [`Continuation`] walks a path of goals on a grid fixed in the path's own
//! parameter, so callers that sample the same path at different rates, or
//! seek on it, get the same joints at the same parameter. It walks a coarse
//! grid while the chain is on target and a fine one while it is behind.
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
    /// The most a [`Continuation`]'s goal moves, in metres, between two
    /// points of its grid (positive).
    pub position_spacing: f64,
    /// The most a [`Continuation`]'s goal turns, in radians, between two
    /// points of its grid (positive).
    pub rotation_spacing: f64,
    /// How many grid points a [`Continuation`] walks over its whole path
    /// where the chain is behind the goal. A chain that has fallen behind
    /// catches up by at most one cap per grid point, so a caller that plays
    /// the path over a duration passes the duration times its frame rate.
    /// Where the chain is on target the continuation walks the coarser grid
    /// the spacings need, so a dense catch-up grid costs nothing there. At
    /// the default of 1 there is no fine grid: a chain catches up a cap per
    /// coarse step, and a goal that moves out and back between two coarse
    /// points is not followed. A caller that wants either sets it, typically
    /// to the path's duration times a frame rate.
    pub catch_up_points: usize,
    /// The most grid points a [`Continuation`] may lay, for its coarse grid
    /// and for [`Options::catch_up_points`]; a path that needs more is
    /// refused.
    pub max_points: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_step: 0.1,
            max_slide: 0.01,
            iterations: 20,
            position_spacing: 0.01,
            rotation_spacing: 0.05,
            catch_up_points: 1,
            max_points: 10_000,
        }
    }
}

impl Options {
    /// These options with each field that is not finite or is out of its
    /// range replaced by its default.
    fn checked(&self) -> Options {
        let d = Options::default();
        let positive = |v: f64, default: f64| if v.is_finite() && v > 0.0 { v } else { default };
        Options {
            max_step: positive(self.max_step, d.max_step),
            max_slide: positive(self.max_slide, d.max_slide),
            iterations: self.iterations,
            position_spacing: positive(self.position_spacing, d.position_spacing),
            rotation_spacing: positive(self.rotation_spacing, d.rotation_spacing),
            catch_up_points: self.catch_up_points.max(1),
            max_points: if self.max_points == 0 {
                d.max_points
            } else {
                self.max_points
            },
        }
    }
}

/// How a tracking step left the goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    /// Within the chain's tolerances.
    OnTarget,
    /// Not within tolerance, and the call lowered the error (each move it
    /// took lowered the error squared by at least a millionth). The per-call
    /// cap, the iteration budget, a limit or a singular pose held it back;
    /// the next call continues.
    Lagging,
    /// Not within tolerance, and no move the call could take lowered the
    /// error: the goal is out of reach from here, limits pin the joints, or
    /// the goal is not finite. The joints are returned exactly as they came.
    /// A caller that wants an answer elsewhere asks for one with
    /// [`kinematics::solve_near`].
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
/// The call runs damped least-squares iterations on the tip's weighted
/// error, in joint units where a prismatic joint's cap counts as a revolute
/// one's. A joint at a limit that a step would push past is held for that
/// iteration, so the others slide the chain along the limit. A step is
/// accepted only if it lowers the error squared, by at least a millionth
/// and by at least a quarter of what its linear model predicts; otherwise
/// the damping rises, turning it toward a shorter
/// steepest-descent step, and it is tried again. When a step would take a
/// joint further from `previous` than its cap ([`Options::max_step`],
/// [`Options::max_slide`]), the step is shortened along its own direction
/// to reach the cap, and the call ends there. When no step lowers the
/// error short of the goal (a saddle, such as a stretched chain asked to
/// bend), one step along the error's most negative curvature is tried
/// under the same rules. The call ends at the chain's tolerances, at a cap,
/// when no step is accepted, or after [`Options::iterations`] iterations.
/// A goal that is not finite moves nothing.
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
const MEASURE: usize = 128;
/// Every this many grid steps of its walk a [`Continuation`] keeps where it
/// is, so a seek back walks at most this many steps again.
const CHECKPOINT: usize = 64;
/// How many halvings a too-long grid step must survive, still too long, to
/// count as a jump in the path rather than fast motion.
const JUMP_DEPTH: usize = 48;

/// A chain following a path of goals from joints that meet its start.
///
/// The path is a function of a parameter from 0 to 1. The continuation lays
/// a coarse grid of equal parameter steps over it, fine enough that the goal
/// moves at most [`Options::position_spacing`] and turns at most
/// [`Options::rotation_spacing`] between neighbouring grid points, except
/// across a jump (a step that stays too long however finely it is halved).
/// Each coarse interval is also split into equal fine steps, enough that
/// the fine steps number at least [`Options::catch_up_points`] over the
/// path, each again within the spacings except across a jump. Laying the
/// grid evaluates the path at every fine point.
///
/// The continuation walks the grid from the start with one [`track`] call
/// per grid step, each from the answer before. A coarse interval is walked
/// in its fine steps when the answer at its start is not
/// [`Status::OnTarget`], or when the goal at one of its fine points is
/// further than the spacings from the goal at its start (a turn out and
/// back, or a jump), which one call from the start cannot follow; otherwise
/// it is one step. A chain that falls behind (out of
/// reach, or after a jump) so catches up by up to a cap per fine step, and
/// a chain on target pays one call per coarse step. The joints at a
/// parameter are one more call from the grid point the walk reaches at or
/// before it.
///
/// The grid depends on the path and the options alone, and whether an
/// interval is walked finely depends on the walk up to its start alone, so
/// the joints at a parameter do not depend on which parameters were asked
/// for before: sampling at any rate, or seeking, gives the same answer. The
/// continuation walks on from the last grid point it reached, and keeps
/// where its walk is every 64 grid steps, from which a seek back walks
/// again.
pub struct Continuation<F> {
    path: F,
    /// The coarse grid's steps.
    points: usize,
    /// The fine steps in each coarse interval.
    split: usize,
    /// The coarse intervals, by index and in order, in which the goal at
    /// some fine point is further than the spacings from the goal at the
    /// interval's start: a turn out and back, or a jump.
    strays: Vec<usize>,
    options: Options,
    /// Where the walk was after 0, 64, 128, … grid steps, as far as it went.
    checkpoints: Vec<Walk>,
    walk: Walk,
}

/// Where a [`Continuation`]'s walk is: all it needs to go on.
#[derive(Clone)]
struct Walk {
    /// The grid point reached, in fine steps from the path's start.
    at: usize,
    /// The grid steps walked to reach it.
    steps: usize,
    /// Whether the coarse interval `at` lies in, or starts, is walked in
    /// fine steps.
    fine: bool,
    /// The answer at `at`.
    reached: Tracked,
}

impl<F: Fn(f64) -> Goal> Continuation<F> {
    /// A continuation of `chain` along `path` from `start`, the joints at the
    /// path's parameter 0. `None` when a goal sampled to lay the grid is not
    /// finite, or when the coarse grid or [`Options::catch_up_points`] would
    /// need more than [`Options::max_points`] points.
    pub fn new(chain: &Chain, path: F, start: &[f64], options: Options) -> Option<Self> {
        let options = options.checked();
        let (points, split, strays) = grid(&path, &options)?;
        let reached = track(chain, &path(0.0), start, &options);
        let mut continuation = Continuation {
            path,
            points,
            split,
            strays,
            options,
            checkpoints: Vec::new(),
            walk: Walk {
                at: 0,
                steps: 0,
                fine: false,
                reached,
            },
        };
        continuation.walk.fine = continuation.fine_from(0, &continuation.walk.reached);
        continuation.checkpoints.push(continuation.walk.clone());
        Some(continuation)
    }

    /// The number of coarse grid steps from parameter 0 to 1.
    pub fn points(&self) -> usize {
        self.points
    }

    /// Whether the coarse interval starting at fine grid point `at` is
    /// walked in fine steps, given the answer there.
    fn fine_from(&self, at: usize, reached: &Tracked) -> bool {
        self.split > 1
            && (reached.status != Status::OnTarget
                || self.strays.binary_search(&(at / self.split)).is_ok())
    }

    /// The joints at path parameter `s`, clamped to `[0, 1]` (a non-finite
    /// `s` is 0). Where the path's goal is not finite, the joints stay at
    /// the grid point before it and the status is [`Status::NoProgress`].
    pub fn at(&mut self, chain: &Chain, s: f64) -> Tracked {
        let s = if s.is_finite() {
            s.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let fine_points = self.points * self.split;
        let scaled = s * fine_points as f64;
        // A parameter within rounding of a fine grid point is that point.
        let point = ((scaled + 1e-9).floor() as usize).min(fine_points);
        let on_point = (scaled - point as f64).abs() <= 1e-9;
        if point < self.walk.at {
            let before = self.checkpoints.partition_point(|c| c.at <= point) - 1;
            self.walk = self.checkpoints[before].clone();
        }
        loop {
            let next = self.walk.at + if self.walk.fine { 1 } else { self.split };
            if next > point {
                break;
            }
            let goal = (self.path)(next as f64 / fine_points as f64);
            let reached = track(chain, &goal, &self.walk.reached.joints, &self.options);
            let fine = if next.is_multiple_of(self.split) {
                self.fine_from(next, &reached)
            } else {
                self.walk.fine
            };
            self.walk = Walk {
                at: next,
                steps: self.walk.steps + 1,
                fine,
                reached,
            };
            if self.walk.steps.is_multiple_of(CHECKPOINT)
                && self.checkpoints.len() == self.walk.steps / CHECKPOINT
            {
                self.checkpoints.push(self.walk.clone());
            }
        }
        if on_point && point == self.walk.at {
            self.walk.reached.clone()
        } else {
            track(
                chain,
                &(self.path)(s),
                &self.walk.reached.joints,
                &self.options,
            )
        }
    }
}

/// The grid for `path`: the coarse grid's steps, the fine steps in each of
/// its intervals, and the coarse intervals in which some fine point lies
/// further than the spacings from the interval's start. Every coarse and
/// fine step that is not a jump is within the spacings, and the fine steps
/// number at least [`Options::catch_up_points`]. It measures [`MEASURE`]
/// equal parts, sizes the coarse grid by the fastest, then surveys every
/// fine point once, and refines the grid and surveys again only while a
/// step that is not a jump is too long. `None` when a sampled goal is not
/// finite or a grid would need more than [`Options::max_points`].
fn grid<F: Fn(f64) -> Goal>(path: &F, options: &Options) -> Option<(usize, usize, Vec<usize>)> {
    if options.catch_up_points > options.max_points {
        return None;
    }
    let goal = |s: f64| Some(path(s)).filter(goal_is_finite);
    // How long a step is, in spacings.
    let size = |a: &Goal, b: &Goal| {
        let (p, r) = goal_distance(a, b);
        (p / options.position_spacing).max(r / options.rotation_spacing)
    };
    // Whether the step from `a` to `b` stays too long however finely it is
    // halved, following its longer half.
    let jump = |mut a: f64, mut b: f64| -> Option<bool> {
        let (mut ga, mut gb) = (goal(a)?, goal(b)?);
        for _ in 0..JUMP_DEPTH {
            if size(&ga, &gb) <= 1.0 {
                return Some(false);
            }
            let m = 0.5 * (a + b);
            let gm = goal(m)?;
            if size(&ga, &gm) >= size(&gm, &gb) {
                (b, gb) = (m, gm);
            } else {
                (a, ga) = (m, gm);
            }
        }
        Some(true)
    };
    // Over `n` coarse intervals of `split` fine steps: the longest coarse
    // and the longest fine step that is not a jump, in spacings, and the
    // intervals with a fine point too far from their start.
    let survey = |n: usize, split: usize| -> Option<(f64, f64, Vec<usize>)> {
        let total = n * split;
        let at = |p: usize| p as f64 / total as f64;
        let longer = |most: f64, length: f64, from: usize, to: usize| -> Option<f64> {
            Some(
                if length > most && !(length > 1.0 && jump(at(from), at(to))?) {
                    length
                } else {
                    most
                },
            )
        };
        let (mut coarse, mut fine) = (0.0, 0.0);
        let mut strays = Vec::new();
        let mut first = goal(0.0)?;
        let mut last = first;
        let mut strayed = false;
        for p in 1..=total {
            let next = goal(at(p))?;
            fine = longer(fine, size(&last, &next), p - 1, p)?;
            let from = size(&first, &next);
            strayed |= from > 1.0;
            if p.is_multiple_of(split) {
                coarse = longer(coarse, from, p - split, p)?;
                if strayed {
                    strays.push(p / split - 1);
                }
                (first, strayed) = (next, false);
            }
            last = next;
        }
        Some((coarse, fine, strays))
    };
    let sized = |n: usize, ratio: f64| -> Option<usize> {
        let wanted = (n as f64 * ratio).ceil();
        (wanted <= options.max_points as f64).then_some(wanted as usize)
    };
    let mut n = sized(MEASURE, survey(MEASURE, 1)?.0)?.max(1);
    for _ in 0..8 {
        if n > options.max_points {
            return None;
        }
        let split = options.catch_up_points.div_ceil(n).max(1);
        let (coarse, fine, strays) = survey(n, split)?;
        if coarse <= 1.0 && fine <= 1.0 {
            return Some((n, split, strays));
        }
        // A fine step too long, where the coarse ones fit, is a path that
        // turns back within an interval: the coarse grid takes the fine
        // grid's density.
        n = if fine > 1.0 {
            sized(n * split, fine)?
        } else {
            sized(n, coarse)?
        }
        .max(n + 1);
    }
    None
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

/// The least fall in the error squared, as a fraction of where it was, for
/// a move to be accepted.
const PROGRESS: f64 = 1e-9;
/// The least share of the decrease its linear model predicts that a damped
/// step must achieve to be accepted.
const AGREEMENT: f64 = 0.25;
/// How many times an iteration raises its damping to bring a step that
/// overshoots the caps within reach of them.
const FIT: usize = 6;
/// How many dampings one iteration tries before it counts as stalled.
const TRIALS: usize = 12;
/// How many Newton steps bring a step that ends outside a margin back in.
const RESTORE_STEPS: usize = 4;
/// How far inside a margin a restored step aims, in the margin's own
/// units, so rounding does not leave it just outside.
const HAIR: f64 = 1e-12;

/// Where a call may go: the bounds, and the per-call cap box around its
/// start.
struct Region {
    lo: Vec<f64>,
    hi: Vec<f64>,
    start: Vec<f64>,
    caps: Vec<f64>,
}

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
    // With no free variable (no joints, or every one held) nothing can move,
    // and the solve below has nothing to work on.
    if (0..n).all(|i| lo[i] >= hi[i]) {
        return (x0, Status::NoProgress, 0);
    }
    let caps: Vec<f64> = (0..n).map(|i| problem.cap(i, &options)).collect();
    // The solve runs in variables measured in caps relative to the revolute
    // one, so a metre of slide and a radian of turn weigh what their caps
    // say they are worth.
    let unit: Vec<f64> = caps.iter().map(|c| c / options.max_step).collect();
    let region = Region {
        lo,
        hi,
        start: x0.clone(),
        caps,
    };
    let squared = |x: &[f64]| problem.residual(x).norm_squared();
    let start_error = squared(&x0);
    let mut x = x0.clone();
    let mut e = start_error;
    let mut lambda = 1e-3;
    let mut iterations = 0;
    let mut escaped = false;
    while iterations < options.iterations {
        iterations += 1;
        let margins = problem.margins(&x);
        let (r, mut j) = problem.linearize(&x);
        for (i, mut column) in j.column_iter_mut().enumerate() {
            column *= unit[i];
        }
        // Half the error squared's gradient; the step goes against it. A
        // variable at a bound it would be pushed past, or held, drops out.
        let gradient = j.tr_mul(&r);
        let frozen: Vec<bool> = (0..n)
            .map(|i| {
                region.lo[i] >= region.hi[i]
                    || (x[i] <= region.lo[i] + 1e-12 && gradient[i] > 0.0)
                    || (x[i] >= region.hi[i] - 1e-12 && gradient[i] < 0.0)
            })
            .collect();
        for (i, _) in frozen.iter().enumerate().filter(|(_, f)| **f) {
            j.column_mut(i).fill(0.0);
        }
        let rhs = -j.tr_mul(&r);
        let jtj = j.tr_mul(&j);
        let lowers = |candidate: &[f64]| {
            let after = squared(candidate);
            (after <= e * (1.0 - PROGRESS)).then_some(after)
        };
        let mut accepted = None;
        let mut fitted = 0;
        for _ in 0..TRIALS {
            let damped = &jtj + DMatrix::identity(n, n) * (lambda * lambda);
            if let Some(dz) = damped.cholesky().map(|c| c.solve(&rhs)) {
                let dq = DVector::from_iterator(
                    n,
                    (0..n).map(|i| if frozen[i] { 0.0 } else { dz[i] * unit[i] }),
                );
                // A step far beyond the room left under the caps is damped
                // until it roughly fits, so the cap acts as a trust region
                // rather than cutting a step aimed far away.
                if fitted < FIT && overshoot(&x, &dq, &region) > 2.0 {
                    fitted += 1;
                    lambda *= 4.0;
                    continue;
                }
                if let Some((candidate, capped)) =
                    candidate(problem, &x, dq, &margins, &frozen, &region)
                {
                    // What the linear model expects the move to gain: a move
                    // that gains much less than that left the region where
                    // the model holds, and a more damped step is tried.
                    let moved =
                        DVector::from_iterator(n, (0..n).map(|i| (candidate[i] - x[i]) / unit[i]));
                    let expected = e - (&r + &j * moved).norm_squared();
                    if let Some(after) =
                        lowers(&candidate).filter(|after| e - after >= AGREEMENT * expected)
                    {
                        accepted = Some((candidate, after, capped));
                        lambda = (lambda / 3.0).max(1e-6);
                        break;
                    }
                }
            }
            lambda *= 4.0;
        }
        if accepted.is_none() && !escaped {
            escaped = true;
            accepted = escape(problem, &x, &unit, &margins, &region, &lowers);
        }
        let Some((next, after, capped)) = accepted else {
            break;
        };
        x = next;
        e = after;
        if capped || problem.converged(&x) {
            break;
        }
    }
    if problem.converged(&x) {
        (x, Status::OnTarget, iterations)
    } else if e <= start_error * (1.0 - PROGRESS) {
        (x, Status::Lagging, iterations)
    } else {
        (x0, Status::NoProgress, iterations)
    }
}

/// How many times over the room left under the caps the step `dq` from
/// `x` reaches, for its furthest-reaching variable (at most 1 when it fits).
fn overshoot(x: &[f64], dq: &DVector<f64>, region: &Region) -> f64 {
    (0..x.len())
        .map(|i| {
            let room = if dq[i] > 0.0 {
                region.start[i] + region.caps[i] - x[i]
            } else {
                x[i] - (region.start[i] - region.caps[i])
            };
            if dq[i] == 0.0 {
                0.0
            } else {
                dq[i].abs() / room.max(1e-300)
            }
        })
        .fold(0.0, f64::max)
}

/// The point one step `dq` from `x` reaches, and whether it reached a cap:
/// `dq` cut back where it would cross a margin to first order, the step
/// shortened along its direction to stay within the caps around the call's
/// start, the result clamped to the bounds and brought back inside any
/// margin it crosses. `None` when it cannot be kept within the margins
/// (one already negative may not fall further).
fn candidate<P: Problem>(
    problem: &P,
    x: &[f64],
    mut dq: DVector<f64>,
    margins: &Option<Margins>,
    frozen: &[bool],
    region: &Region,
) -> Option<(Vec<f64>, bool)> {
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
    // Least-squares solve of `a aᵀ y = b`, then `aᵀ y`: the smallest move
    // that changes the rows of `a` by `b`.
    let along = |a: &DMatrix<f64>, b: DVector<f64>| {
        let gram = a * a.transpose() + DMatrix::identity(a.nrows(), a.nrows()) * 1e-12;
        gram.lu().solve(&b).map(|y| a.transpose() * y)
    };
    if let Some((g, gradients)) = margins {
        // A step may not cross a margin to first order: where the margin's
        // linearization would end below zero (or, for one already negative,
        // below where it is), the step loses just enough along the margins'
        // gradients to end on it. For a margin at zero that is the part of
        // the step that pushes into it.
        let predicted = g + gradients * &dq;
        let rows: Vec<usize> = (0..g.len())
            .filter(|&k| predicted[k] < g[k].min(0.0))
            .collect();
        if !rows.is_empty() {
            let a = free(&rows, gradients);
            let push = DVector::from_iterator(
                rows.len(),
                rows.iter().map(|&k| predicted[k] - g[k].min(0.0)),
            );
            dq -= along(&a, push)?;
        }
    }
    let mut reach: f64 = 1.0;
    for i in 0..n {
        let to = x[i] + dq[i] - region.start[i];
        if to.abs() > region.caps[i] && dq[i] != 0.0 {
            let room = region.caps[i] * to.signum() - (x[i] - region.start[i]);
            reach = reach.min((room / dq[i]).max(0.0));
        }
    }
    let within = |v: f64, i: usize| {
        v.clamp(region.lo[i], region.hi[i]).clamp(
            region.start[i] - region.caps[i],
            region.start[i] + region.caps[i],
        )
    };
    let mut point: Vec<f64> = (0..n).map(|i| within(x[i] + dq[i] * reach, i)).collect();
    if let Some((g, _)) = margins {
        let kept = |at: &DVector<f64>| at.iter().zip(g.iter()).all(|(a, b)| *a >= b.min(0.0));
        let mut at = problem.margins(&point)?;
        for _ in 0..RESTORE_STEPS {
            if kept(&at.0) {
                break;
            }
            let rows: Vec<usize> = (0..at.0.len())
                .filter(|&k| at.0[k] < g[k].min(0.0))
                .collect();
            let short = DVector::from_iterator(
                rows.len(),
                rows.iter().map(|&k| g[k].min(0.0) + HAIR - at.0[k]),
            );
            let correction = along(&free(&rows, &at.1), short)?;
            point = (0..n)
                .map(|i| within(point[i] + correction[i], i))
                .collect();
            at = problem.margins(&point)?;
        }
        if !kept(&at.0) {
            return None;
        }
    }
    let capped =
        (0..n).any(|i| (point[i] - region.start[i]).abs() >= region.caps[i] * (1.0 - 1e-12));
    Some((point, capped))
}

/// When no damped step lowers the error short of the goal (a saddle, such
/// as a stretched chain asked to bend): a step along the direction of most
/// negative curvature of the error squared, from a central-difference
/// Hessian over the free variables (in the solve's units, `unit`). It is
/// tried both ways at the revolute cap and then at halves of it, under the
/// same rules as any step ([`candidate`], `lowers`); at the first length
/// where a way is accepted, the better way is returned with its error and
/// whether it reached a cap. `None` at a true minimum or when no length
/// is accepted.
fn escape<P: Problem>(
    problem: &P,
    x: &[f64],
    unit: &[f64],
    margins: &Option<Margins>,
    region: &Region,
    lowers: &dyn Fn(&[f64]) -> Option<f64>,
) -> Option<(Vec<f64>, f64, bool)> {
    let n = x.len();
    let free: Vec<usize> = (0..n).filter(|&i| region.lo[i] < region.hi[i]).collect();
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
    let eigen = ((&hessian + hessian.transpose()) * 0.5).symmetric_eigen();
    let (lowest, value) =
        eigen
            .eigenvalues
            .iter()
            .enumerate()
            .fold(
                (0, f64::INFINITY),
                |best, (k, v)| {
                    if *v < best.1 {
                        (k, *v)
                    } else {
                        best
                    }
                },
            );
    if value.is_nan() || value >= 0.0 {
        return None;
    }
    let direction = eigen.eigenvectors.column(lowest);
    let none = vec![false; n];
    let mut length = region
        .caps
        .iter()
        .zip(unit)
        .map(|(c, u)| c / u)
        .fold(f64::INFINITY, f64::min);
    for _ in 0..12 {
        let mut best: Option<(Vec<f64>, f64, bool)> = None;
        for sign in [1.0, -1.0] {
            let mut dq = DVector::zeros(n);
            for (r, &i) in free.iter().enumerate() {
                dq[i] = sign * length * direction[r] * unit[i];
            }
            if let Some((point, capped)) = candidate(problem, x, dq, margins, &none, region) {
                if let Some(after) = lowers(&point) {
                    if best.as_ref().is_none_or(|(_, b, _)| after < *b) {
                        best = Some((point, after, capped));
                    }
                }
            }
        }
        if best.is_some() {
            return best;
        }
        length *= 0.5;
    }
    None
}

#[cfg(test)]
mod tests;
