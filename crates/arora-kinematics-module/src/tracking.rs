//! Inverse kinematics that follows a moving target continuously.
//!
//! [`track`] takes one bounded step from the previous answer toward a goal:
//! a damped least-squares solve that stays near where it starts, keeps the
//! joints within their limits, moves no joint further than
//! [`Options::max_step`] and runs at most [`Options::iterations`] iterations.
//! It never restarts and draws no seeds, so a small move of the goal is a
//! small move of the joints wherever a nearby solution exists; where none
//! does (out of reach, at a limit, through a singular pose) the joints lag
//! behind the goal by at most the cap a call and say so ([`Status`]).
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
//! randomness, no threads, one answer bit for bit for one set of inputs.

use nalgebra::{DMatrix, DVector, Isometry3, Translation3};
use serde::Serialize;

use crate::chain::Chain;
use crate::kinematics::{self, Goal};

/// How a tracking step and a continuation behave. [`Options::default`] is
/// what a chain playing an animation wants.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    /// The most any variable (a joint, in radians or metres) may move in one
    /// call of [`track`].
    pub max_step: f64,
    /// The most damped least-squares iterations one call runs; the next call
    /// continues where it stopped.
    pub iterations: usize,
    /// Metres of tip error one radian of motion away from the call's start
    /// costs: how strongly a step stays near where it starts. See
    /// [`kinematics::STAY_NEAR`].
    pub stay_near: f64,
    /// An iteration that moves no variable by more than this ends the call.
    pub min_step: f64,
    /// The most the exact finish, run after the stay-near solve when that
    /// leaves the goal unmet, may move any variable from the stay-near
    /// answer. Near a singular pose an exact finish would swing joints by a
    /// large angle for a small change of the goal; it is then dropped and a
    /// small error stays.
    pub finish: f64,
    /// The most a [`Continuation`]'s goal moves, in metres, between two
    /// points of its grid.
    pub position_spacing: f64,
    /// The most a [`Continuation`]'s goal turns, in radians, between two
    /// points of its grid.
    pub rotation_spacing: f64,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_step: 0.1,
            iterations: 20,
            stay_near: kinematics::STAY_NEAR,
            min_step: 1e-6,
            finish: 0.05,
            position_spacing: 0.01,
            rotation_spacing: 0.05,
        }
    }
}

/// How a tracking step left the goal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    /// Within the chain's tolerances.
    OnTarget,
    /// Moved toward the goal without reaching it: held back by the per-call
    /// cap, the iteration budget, a joint limit or a singular pose. The next
    /// call continues from here.
    Lagging,
    /// Not within tolerance, and the call moved nothing: from here no small
    /// move brings the tip nearer (out of reach, or pinned by limits). A
    /// caller that wants an answer elsewhere asks for one with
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
/// It minimizes the tip's weighted error squared plus
/// ([`Options::stay_near`] × the distance from `previous`) squared, over the
/// joints within their limits and within [`Options::max_step`] of
/// `previous`. A joint at a bound that the descent would push past drops
/// out of the iteration and the others take up the motion. When that leaves
/// the goal unmet, an exact descent finishes from there and is kept if it
/// moves no joint more than [`Options::finish`]. It stops at the chain's
/// tolerances, when an iteration moves no joint more than
/// [`Options::min_step`], or after [`Options::iterations`] iterations.
pub fn track(chain: &Chain, goal: &Goal, previous: &[f64], options: &Options) -> Tracked {
    let start = chain.sanitize(previous);
    let problem = SerialProblem {
        chain,
        goal,
        start: &start,
    };
    let (joints, status, iterations) = step(&problem, &start, options);
    let (position_error, rotation_error) = kinematics::residual(chain, &joints, goal);
    Tracked {
        joints,
        position_error,
        rotation_error,
        status,
        iterations,
    }
}

/// The straight path from `from` to `to`, as a function of its parameter
/// from 0 to 1: positions along the line, orientations along the shorter
/// arc, a direction's point along the line with `from`'s aim. `None` when
/// the two goals are of different kinds or aim different axes.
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

/// How many equal parts a [`Continuation`] measures its path in.
const MEASURE: usize = 64;
/// The most grid points a [`Continuation`] lays on one path.
const MOST_POINTS: usize = 100_000;

/// A chain following a path of goals from joints that meet its start.
///
/// The path is a function of a parameter from 0 to 1. The continuation lays
/// a grid of equal parameter steps over it, fine enough that the goal moves
/// at most [`Options::position_spacing`] and turns at most
/// [`Options::rotation_spacing`] between grid points (measured over 64
/// equal parts of the path), and solves each grid point with one
/// [`track`] call from the one before. The joints at a parameter are one
/// more call from the grid point at or before it. The grid depends on the
/// path alone, so the joints at a parameter do not depend on which
/// parameters were asked for before: sampling at any rate, or seeking, gives
/// the same answer. The continuation keeps the last grid point it reached
/// and walks on from there; asking for an earlier parameter walks again from
/// the start.
pub struct Continuation<F> {
    path: F,
    points: usize,
    start: Vec<f64>,
    options: Options,
    /// The last grid point solved, and its answer.
    at: usize,
    reached: Tracked,
}

impl<F: Fn(f64) -> Goal> Continuation<F> {
    /// A continuation of `chain` along `path` from `start`, the joints at the
    /// path's parameter 0.
    pub fn new(chain: &Chain, path: F, start: &[f64], options: Options) -> Self {
        let mut position = 0.0;
        let mut rotation = 0.0;
        let mut last = path(0.0);
        for k in 1..=MEASURE {
            let next = path(k as f64 / MEASURE as f64);
            let (p, r) = goal_distance(&last, &next);
            position += p;
            rotation += r;
            last = next;
        }
        let parts = |length: f64, spacing: f64| {
            if spacing > 0.0 && length.is_finite() {
                (length / spacing).ceil().min(MOST_POINTS as f64) as usize
            } else {
                1
            }
        };
        let points = parts(position, options.position_spacing)
            .max(parts(rotation, options.rotation_spacing))
            .max(1);
        let start = chain.sanitize(start);
        let reached = track(chain, &path(0.0), &start, &options);
        Continuation {
            path,
            points,
            start,
            options,
            at: 0,
            reached,
        }
    }

    /// The number of grid steps from parameter 0 to 1.
    pub fn points(&self) -> usize {
        self.points
    }

    /// The joints at path parameter `s`, clamped to `[0, 1]` (a non-finite
    /// `s` is 0).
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
            self.at = 0;
            self.reached = track(chain, &(self.path)(0.0), &self.start, &self.options);
        }
        while self.at < point {
            self.at += 1;
            let goal = (self.path)(self.at as f64 / self.points as f64);
            self.reached = track(chain, &goal, &self.reached.joints, &self.options);
        }
        if on_point {
            self.reached.clone()
        } else {
            track(chain, &(self.path)(s), &self.reached.joints, &self.options)
        }
    }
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

/// The tracking step over any [`Problem`]: the stay-near solve from
/// `start`, then the exact finish when that leaves the goal unmet, every
/// iterate within the bounds, within `max_step` of `start` and keeping
/// every margin non-negative (or, for one already negative, no lower).
/// Returns the variables, the status and the iterations run.
pub(crate) fn step<P: Problem>(
    problem: &P,
    start: &[f64],
    options: &Options,
) -> (Vec<f64>, Status, usize) {
    let n = problem.variables();
    let x0: Vec<f64> = (0..n)
        .map(|i| {
            let (lo, hi) = problem.bounds(i);
            start[i].clamp(lo, hi)
        })
        .collect();
    if problem.converged(&x0) {
        return (x0, Status::OnTarget, 0);
    }
    // The per-call cap is one more bound.
    let (lo, hi): (Vec<f64>, Vec<f64>) = (0..n)
        .map(|i| {
            let (lo, hi) = problem.bounds(i);
            (
                lo.max(x0[i] - options.max_step),
                hi.min(x0[i] + options.max_step),
            )
        })
        .unzip();
    let region = Region {
        lo: &lo,
        hi: &hi,
        anchor: &x0,
    };
    let mut iterations = 0;
    let mut x = descend(
        problem,
        &x0,
        &region,
        options.stay_near,
        options,
        &mut iterations,
    );
    if !problem.converged(&x) && iterations < options.iterations {
        let finished = descend(problem, &x, &region, 0.0, options, &mut iterations);
        let within = finished
            .iter()
            .zip(&x)
            .all(|(a, b)| (a - b).abs() <= options.finish);
        if within
            && problem.residual(&finished).norm_squared() < problem.residual(&x).norm_squared()
        {
            x = finished;
        }
    }
    let moved = x
        .iter()
        .zip(&x0)
        .any(|(a, b)| (a - b).abs() > options.min_step);
    let status = if problem.converged(&x) {
        Status::OnTarget
    } else if moved {
        Status::Lagging
    } else {
        Status::NoProgress
    };
    (x, status, iterations)
}

/// Where a descent may go: within `lo`..`hi`, and pulled toward `anchor`.
struct Region<'a> {
    lo: &'a [f64],
    hi: &'a [f64],
    anchor: &'a [f64],
}

/// Damped least squares from `from` on the residual squared plus
/// (`stay_near` × the distance from the region's anchor) squared, within
/// the region, counting its iterations into `iterations` and stopping when
/// that reaches the budget.
fn descend<P: Problem>(
    problem: &P,
    from: &[f64],
    region: &Region,
    stay_near: f64,
    options: &Options,
    iterations: &mut usize,
) -> Vec<f64> {
    let n = from.len();
    let mu2 = stay_near * stay_near;
    let cost = |x: &[f64]| {
        let d: f64 = x
            .iter()
            .zip(region.anchor)
            .map(|(a, b)| (a - b) * (a - b))
            .sum();
        problem.residual(x).norm_squared() + mu2 * d
    };
    let mut x = from.to_vec();
    let mut c = cost(&x);
    let mut margins = problem.margins(&x);
    let mut lambda = 1e-3;
    while *iterations < options.iterations && !problem.converged(&x) {
        *iterations += 1;
        let (r, mut j) = problem.linearize(&x);
        let mut pull = DVector::from_iterator(n, (0..n).map(|i| region.anchor[i] - x[i]));
        // Half the cost's gradient; the descent goes against it. A variable
        // at a bound it would be pushed past, or held, drops out.
        let gradient = j.tr_mul(&r) - &pull * mu2;
        let frozen: Vec<bool> = (0..n)
            .map(|i| {
                region.lo[i] >= region.hi[i]
                    || (x[i] <= region.lo[i] + 1e-12 && gradient[i] > 0.0)
                    || (x[i] >= region.hi[i] - 1e-12 && gradient[i] < 0.0)
            })
            .collect();
        for (i, _) in frozen.iter().enumerate().filter(|(_, f)| **f) {
            j.column_mut(i).fill(0.0);
            pull[i] = 0.0;
        }
        let jtj = j.tr_mul(&j);
        let rhs = &pull * mu2 - j.tr_mul(&r);
        let mut improved = false;
        for _ in 0..8 {
            let damped = &jtj + DMatrix::identity(n, n) * (mu2 + lambda * lambda);
            let Some(mut dq) = damped.cholesky().map(|c| c.solve(&rhs)) else {
                lambda *= 4.0;
                continue;
            };
            for (i, _) in frozen.iter().enumerate().filter(|(_, f)| **f) {
                dq[i] = 0.0;
            }
            let largest = dq.amax();
            if largest > options.max_step {
                dq *= options.max_step / largest;
            }
            let candidate = match &margins {
                Some(at) => within_margins(problem, &x, dq, at, &frozen, region),
                None => Some((clamp(&x, &dq, region), None)),
            };
            let Some((candidate, candidate_margins)) = candidate else {
                lambda *= 4.0;
                continue;
            };
            let cc = cost(&candidate);
            if cc < c {
                let moved = candidate
                    .iter()
                    .zip(&x)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0, f64::max);
                x = candidate;
                c = cc;
                if candidate_margins.is_some() {
                    margins = candidate_margins;
                }
                lambda = (lambda / 3.0).max(1e-6);
                improved = moved > options.min_step;
                break;
            }
            lambda *= 4.0;
        }
        if !improved {
            break;
        }
    }
    x
}

/// `x + dq`, clamped to the region's bounds.
fn clamp(x: &[f64], dq: &DVector<f64>, region: &Region) -> Vec<f64> {
    x.iter()
        .enumerate()
        .map(|(i, v)| (v + dq[i]).clamp(region.lo[i], region.hi[i]))
        .collect()
}

/// The step `dq` from `x` kept within the margins: the part of it that
/// would take a margin below zero, to first order, is taken out along the
/// margins' gradients, and what remains is halved until no margin ends
/// below zero (or below where it started, for one already negative).
/// Returns the new point and its margins, or `None` when no halving keeps
/// them.
fn within_margins<P: Problem>(
    problem: &P,
    x: &[f64],
    mut dq: DVector<f64>,
    (g, gradients): &Margins,
    frozen: &[bool],
    region: &Region,
) -> Option<(Vec<f64>, Option<Margins>)> {
    let n = x.len();
    let predicted = g + gradients * &dq;
    let rows: Vec<usize> = (0..g.len()).filter(|&k| predicted[k] < 0.0).collect();
    if !rows.is_empty() {
        let a = DMatrix::from_fn(rows.len(), n, |r, c| {
            if frozen[c] {
                0.0
            } else {
                gradients[(rows[r], c)]
            }
        });
        let excess = DVector::from_iterator(rows.len(), rows.iter().map(|&k| predicted[k]));
        let gram = &a * a.transpose() + DMatrix::identity(rows.len(), rows.len()) * 1e-12;
        if let Some(y) = gram.lu().solve(&excess) {
            dq -= a.transpose() * y;
        }
    }
    let kept = |at: &DVector<f64>| {
        at.iter()
            .zip(g.iter())
            .all(|(after, before)| *after >= before.min(0.0))
    };
    for _ in 0..12 {
        let mut candidate = clamp(x, &dq, region);
        let mut at = problem.margins(&candidate)?;
        // Where the boundary curves away, a step along it ends just outside:
        // a few Newton steps along the violated margins' gradients bring it
        // back to a hair inside.
        for _ in 0..RESTORE_STEPS {
            if kept(&at.0) {
                return Some((candidate, Some(at)));
            }
            let rows: Vec<usize> = (0..at.0.len())
                .filter(|&k| at.0[k] < g[k].min(0.0))
                .collect();
            let a = DMatrix::from_fn(rows.len(), n, |r, c| {
                if frozen[c] {
                    0.0
                } else {
                    at.1[(rows[r], c)]
                }
            });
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
                .map(|(i, v)| (v + correction[i]).clamp(region.lo[i], region.hi[i]))
                .collect();
            at = problem.margins(&candidate)?;
        }
        if kept(&at.0) {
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
