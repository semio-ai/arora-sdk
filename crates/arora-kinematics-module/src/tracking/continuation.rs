use nalgebra::DVector;
use serde::{Deserialize, Serialize};

use super::{
    grid, track_problem, Options, Problem, ProblemTracked, Stall, TrackStatus, CHECKPOINT,
};
use crate::kinematics::Goal;

/// How a path proceeds when another solution reaches the target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DiscontinuityMode {
    #[default]
    StopShort,
    Lag,
    AllowJumps,
}

/// Whether declared margins stop a move. Mechanism constraints always apply.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LimitsMode {
    #[default]
    ReportOnly,
    KeepWithinLimits,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContinuationOptions {
    pub discontinuity: DiscontinuityMode,
    pub limits: LimitsMode,
}

/// The selected alternate, in the problem's stable representation. Keep
/// one per walk and clone it with the walk's other checkpoint state.
#[derive(Debug, Clone, Default)]
pub struct TransitionState {
    destination: Option<Vec<f64>>,
}

impl TransitionState {
    pub fn clear(&mut self) {
        self.destination = None;
    }

    /// Track when there is no active transition. During Lag, advance the
    /// chosen destination directly and avoid a fresh search at each stamp.
    pub fn step<P: Problem + ?Sized>(
        &mut self,
        problem: &P,
        start: &[f64],
        options: &Options,
        continuation: ContinuationOptions,
        stall: &mut Stall,
        constraints: TransitionConstraints<'_>,
    ) -> Option<TransitionSample> {
        let lagging =
            continuation.discontinuity == DiscontinuityMode::Lag && self.destination.is_some();
        let tracked = if lagging {
            ProblemTracked {
                variables: start.to_vec(),
                status: TrackStatus::Lagging,
                iterations: 0,
                alternate: None,
            }
        } else {
            track_problem(problem, start, options, stall)?
        };
        let result = continue_step(
            problem,
            start,
            tracked,
            options,
            continuation,
            self,
            constraints,
        )?;
        if result.jumped || (lagging && self.destination.is_none()) {
            stall.clear();
        }
        Some(result)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TransitionSample {
    pub variables: Vec<f64>,
    pub status: TrackStatus,
    pub iterations: usize,
    pub jumped: bool,
    pub held_by_limits: bool,
    pub held_by_mechanism: bool,
    /// At least one interval could be neither certified valid nor proved
    /// invalid. An enforced constraint holds at the certified prefix.
    pub uncertified_sweep: bool,
    /// Declared rows witnessed negative along the move or at the first hold.
    pub violated_margins: Vec<usize>,
    /// Declared rows witnessed on the proposed move, including probes past
    /// a hold. These probes need not lie on the delivered path.
    pub attempted_margins: Vec<usize>,
}

/// Declared inequality values in the current problem's variables.
pub type DeclaredMargins<'a> = dyn Fn(&[f64]) -> DVector<f64> + 'a;

/// Lower bounds on every margin across the linear variable segment from
/// the first state to the second. Row order must match the source. Return
/// `None` when this bound cannot be calculated.
pub type SweepBounds<'a> = dyn Fn(&[f64], &[f64]) -> Option<DVector<f64>> + 'a;

#[derive(Clone, Copy, Default)]
pub struct TransitionConstraints<'a> {
    pub declared: Option<&'a DeclaredMargins<'a>>,
    pub declared_lower_bounds: Option<&'a SweepBounds<'a>>,
    /// An alternate bound for the problem's mechanism margin rows.
    pub mechanism_lower_bounds: Option<&'a SweepBounds<'a>>,
}

/// Apply the playback policy to one tracking result. `start`, `tracked`
/// and the constraints all use the same problem chart. An active Lag
/// keeps its original destination while subsequent goals change.
pub fn continue_step<P: Problem + ?Sized>(
    problem: &P,
    start: &[f64],
    tracked: ProblemTracked,
    options: &Options,
    continuation: ContinuationOptions,
    state: &mut TransitionState,
    constraints: TransitionConstraints<'_>,
) -> Option<TransitionSample> {
    let mut destination = state.destination.clone();
    let mut transition = None;
    let mut jump = false;
    let mut finished = true;
    match continuation.discontinuity {
        DiscontinuityMode::StopShort => destination = None,
        DiscontinuityMode::Lag => {
            if destination.is_none() && tracked.status == TrackStatus::Blocked {
                destination = tracked
                    .alternate
                    .as_ref()
                    .map(|alternate| problem.encode_state(&alternate.variables));
            }
            if let Some(alternate) = destination.as_deref() {
                let alternate = problem.decode_state(alternate)?;
                if alternate.len() != start.len() {
                    return None;
                }
                let options = options.checked();
                let mut fraction: f64 = 1.0;
                for (i, (&from, &to)) in start.iter().zip(&alternate).enumerate() {
                    let distance = (to - from).abs();
                    if distance > 0.0 {
                        fraction = fraction.min(problem.cap(i, &options) / distance);
                    }
                }
                let delta: Vec<_> = alternate
                    .iter()
                    .zip(start)
                    .map(|(to, from)| to - from)
                    .collect();
                fraction =
                    fraction.min(problem.coupled_step_fraction(start, start, &delta, &options));
                finished = fraction >= 1.0;
                transition = Some(interpolate(start, &alternate, fraction));
            }
        }
        DiscontinuityMode::AllowJumps => {
            destination = None;
            if tracked.status == TrackStatus::Blocked {
                transition = tracked.alternate.map(|alternate| alternate.variables);
                jump = transition.is_some();
            }
        }
    }
    let switching = transition.is_some();
    let proposed = transition.as_deref().unwrap_or(&tracked.variables);
    let mut result = constrain_step(problem, start, proposed, continuation.limits, constraints)?;
    result.iterations = tracked.iterations;
    result.jumped = jump && result.variables != start;
    if result.held_by_limits || result.held_by_mechanism {
        destination = None;
    } else if switching {
        result.status = if finished && problem.converged(&result.variables) {
            TrackStatus::OnTarget
        } else {
            TrackStatus::Lagging
        };
        if finished {
            destination = None;
        }
    } else {
        result.status = tracked.status;
    }
    state.destination = destination;
    Some(result)
}

/// Advance along a caller-proposed segment, e.g. an authored or blended
/// sample. The returned state is the end or the last certified safe state
/// before an enforced barrier. Report-only declared rows never hold a move.
pub fn constrain_step<P: Problem + ?Sized>(
    problem: &P,
    start: &[f64],
    end: &[f64],
    limits: LimitsMode,
    constraints: TransitionConstraints<'_>,
) -> Option<TransitionSample> {
    if start.len() != problem.variables()
        || end.len() != start.len()
        || !start.iter().chain(end).all(|v| v.is_finite())
    {
        return None;
    }
    let mechanism_rows = problem.mechanism_margins(start);
    let declared_rows = constraints
        .declared
        .map_or_else(|| DVector::zeros(0), |f| f(start));
    if limits == LimitsMode::KeepWithinLimits {
        let solve_rows = problem.margins(start).len();
        if solve_rows != mechanism_rows.len()
            && solve_rows != mechanism_rows.len() + declared_rows.len()
        {
            return None;
        }
    }
    let mut scan = Sweep {
        problem,
        constraints,
        limits,
        mechanism_rows: mechanism_rows.len(),
        violated: vec![false; declared_rows.len()],
        attempted: vec![false; declared_rows.len()],
        accepted: start.to_vec(),
        held_by_limits: false,
        held_by_mechanism: false,
        uncertified: false,
    };
    let start_check = scan.check(start, mechanism_rows, declared_rows)?;
    let keep = limits == LimitsMode::KeepWithinLimits;
    if !start_check.mechanism || (keep && start_check.declared.iter().any(|&v| v)) {
        return None;
    }
    scan.record(&start_check);
    record(&mut scan.attempted, &start_check);
    if start == end {
        scan.accepted.copy_from_slice(end);
    } else {
        let end_check = scan.point(end)?;
        record(&mut scan.attempted, &end_check);
        scan.interval(start, end, &end_check, 0)?;
    }

    let status = if scan.held_by_limits || scan.held_by_mechanism {
        TrackStatus::Blocked
    } else if problem.converged(&scan.accepted) {
        TrackStatus::OnTarget
    } else if start != scan.accepted {
        TrackStatus::Lagging
    } else {
        TrackStatus::AtEdge
    };
    Some(TransitionSample {
        variables: scan.accepted,
        status,
        iterations: 0,
        jumped: false,
        held_by_limits: scan.held_by_limits,
        held_by_mechanism: scan.held_by_mechanism,
        uncertified_sweep: scan.uncertified
            && (scan.held_by_limits || scan.held_by_mechanism || scan.violated.contains(&false)),
        violated_margins: negative_rows(scan.violated),
        attempted_margins: negative_rows(scan.attempted),
    })
}

fn interpolate(from: &[f64], to: &[f64], fraction: f64) -> Vec<f64> {
    if fraction == 1.0 {
        return to.to_vec();
    }
    from.iter()
        .zip(to)
        .map(|(&a, &b)| a + fraction * (b - a))
        .collect()
}

struct PointCheck {
    mechanism: bool,
    declared: Vec<bool>,
}

fn negative_rows(rows: Vec<bool>) -> Vec<usize> {
    rows.into_iter()
        .enumerate()
        .filter_map(|(row, violated)| violated.then_some(row))
        .collect()
}

fn record(rows: &mut [bool], point: &PointCheck) {
    for (seen, &negative) in rows.iter_mut().zip(&point.declared) {
        *seen |= negative;
    }
}

struct Sweep<'a, P: ?Sized> {
    problem: &'a P,
    constraints: TransitionConstraints<'a>,
    limits: LimitsMode,
    mechanism_rows: usize,
    violated: Vec<bool>,
    attempted: Vec<bool>,
    accepted: Vec<f64>,
    held_by_limits: bool,
    held_by_mechanism: bool,
    uncertified: bool,
}

// The search is left-first, so a failed interval cannot be skipped even if
// another safe endpoint occurs later. Bounded depth also handles a bound
// that stays inconclusive as a segment shrinks to a grazing contact.
const MAX_SWEEP_DEPTH: usize = 14;
// Without a declared oracle no amount of sampling proves absence. In
// report-only we still collect witnessed violations for that source.
const UNBOUNDED_REPORT_DEPTH: usize = 5;

impl<P: Problem + ?Sized> Sweep<'_, P> {
    fn check(
        &self,
        variables: &[f64],
        mechanism_rows: DVector<f64>,
        declared_rows: DVector<f64>,
    ) -> Option<PointCheck> {
        let valid_rows = |rows: &DVector<f64>, len| {
            rows.len() == len && rows.iter().all(|value| value.is_finite())
        };
        if !valid_rows(&mechanism_rows, self.mechanism_rows)
            || !valid_rows(&declared_rows, self.violated.len())
        {
            return None;
        }
        let in_box = variables.iter().enumerate().all(|(i, &value)| {
            let (min, max) = self.problem.bounds(i);
            value >= min && value <= max
        });
        Some(PointCheck {
            mechanism: in_box && mechanism_rows.iter().all(|&value| value >= 0.0),
            declared: declared_rows.iter().map(|&value| value < 0.0).collect(),
        })
    }

    fn point(&self, variables: &[f64]) -> Option<PointCheck> {
        self.check(
            variables,
            self.problem.mechanism_margins(variables),
            self.constraints
                .declared
                .map_or_else(|| DVector::zeros(0), |f| f(variables)),
        )
    }

    fn record(&mut self, point: &PointCheck) {
        record(&mut self.violated, point);
    }

    fn interval(
        &mut self,
        from: &[f64],
        to: &[f64],
        end: &PointCheck,
        depth: usize,
    ) -> Option<bool> {
        let keep = self.limits == LimitsMode::KeepWithinLimits;
        let certified_mechanism = end.mechanism
            && (self.mechanism_rows == 0
                || self
                    .constraints
                    .mechanism_lower_bounds
                    .map_or_else(
                        || self.problem.mechanism_sweep_lower_bounds(from, to),
                        |bounds| bounds(from, to),
                    )
                    .is_some_and(|bounds| {
                        bounds.len() == self.mechanism_rows
                            && bounds.iter().all(|&v| v.is_finite() && v >= 0.0)
                    }));
        if certified_mechanism && !keep {
            self.record(end);
        }
        let all_seen = !keep && self.violated.iter().all(|&seen| seen);
        let certified_declared = all_seen
            || self.violated.is_empty()
            || (!keep || !end.declared.iter().any(|&negative| negative))
                && self
                    .constraints
                    .declared_lower_bounds
                    .is_some_and(|bounds| {
                        bounds(from, to).is_some_and(|bounds| {
                            bounds.len() == self.violated.len()
                                && bounds.iter().zip(&self.violated).all(|(&lower, &seen)| {
                                    (!keep && seen) || (lower.is_finite() && lower >= 0.0)
                                })
                        })
                    });

        if certified_mechanism && certified_declared {
            self.accepted.copy_from_slice(to);
            return Some(true);
        }
        let limit =
            if certified_mechanism && !keep && self.constraints.declared_lower_bounds.is_none() {
                UNBOUNDED_REPORT_DEPTH
            } else {
                MAX_SWEEP_DEPTH
            };
        if depth < limit {
            let mid = interpolate(from, to, 0.5);
            if mid != from && mid != to {
                let mid_check = self.point(&mid)?;
                record(&mut self.attempted, &mid_check);
                if !self.interval(from, &mid, &mid_check, depth + 1)? {
                    return Some(false);
                }
                return self.interval(&mid, to, end, depth + 1);
            }
        }

        if !certified_mechanism || (keep && !certified_declared) {
            self.held_by_mechanism = !certified_mechanism;
            self.held_by_limits = keep && !certified_declared;
            self.uncertified |= (!certified_mechanism && end.mechanism)
                || (self.held_by_limits && !end.declared.iter().any(|&negative| negative));
            if self.held_by_limits {
                self.record(end);
            }
            return Some(false);
        }

        self.uncertified |= !certified_declared;
        self.accepted.copy_from_slice(to);
        Some(true)
    }
}

/// State and options for a problem constructed at one sample of a path.
pub struct ContinuationContext<'a> {
    options: &'a Options,
    continuation: ContinuationOptions,
    stall: &'a mut Stall,
    transition: &'a mut TransitionState,
}

impl ContinuationContext<'_> {
    /// Solve in the current chart, then encode the selected state so the
    /// next sample can construct its problem around that state.
    pub fn step<P: Problem + ?Sized>(
        &mut self,
        problem: &P,
        start: &[f64],
        constraints: TransitionConstraints<'_>,
    ) -> Option<TransitionSample> {
        let mut sample = self.transition.step(
            problem,
            start,
            self.options,
            self.continuation,
            self.stall,
            constraints,
        )?;
        sample.variables = problem.encode_state(&sample.variables);
        Some(sample)
    }
}

/// A fixed-grid path walker for both tracking adapters. Its advancement
/// callback constructs a problem at each goal and calls
/// [`ContinuationContext::step`] with that problem's starting variables.
/// State kept by the walk, including its returned variables, uses the
/// problem's stable encoding.
pub struct ProblemContinuation<F, A> {
    path: F,
    advance: A,
    points: usize,
    options: Options,
    continuation: ContinuationOptions,
    checkpoints: Vec<ProblemWalk>,
    walk: ProblemWalk,
}

#[derive(Clone)]
struct ProblemWalk {
    at: usize,
    reached: TransitionSample,
    stall: Stall,
    transition: TransitionState,
}

impl<F, A> ProblemContinuation<F, A>
where
    F: Fn(f64) -> Goal,
    A: Fn(&Goal, &[f64], &mut ContinuationContext<'_>) -> Option<TransitionSample>,
{
    /// Build a walker from a stable encoded seed. The fixed fine grid
    /// gives Lag one cap per interval. A caller can choose the grid density
    /// from the duration of its path.
    pub fn new(
        path: F,
        start: &[f64],
        options: Options,
        continuation: ContinuationOptions,
        advance: A,
    ) -> Option<Self> {
        let options = options.checked();
        let (coarse, split, _) = grid(&path, &options)?;
        let points = coarse.checked_mul(split)?;
        if points > options.max_points {
            return None;
        }
        let mut stall = Stall::default();
        let mut transition = TransitionState::default();
        let mut context = ContinuationContext {
            options: &options,
            continuation,
            stall: &mut stall,
            transition: &mut transition,
        };
        let reached = advance(&path(0.0), start, &mut context)?;
        let walk = ProblemWalk {
            at: 0,
            reached,
            stall,
            transition,
        };
        Some(Self {
            path,
            advance,
            points,
            options,
            continuation,
            checkpoints: vec![walk.clone()],
            walk,
        })
    }

    /// The number of committed intervals in the fixed grid.
    pub fn points(&self) -> usize {
        self.points
    }

    /// The canonical sample at or before parameter `s`, clamped to
    /// `[0, 1]` with nonfinite input read as 0. This returns the same
    /// certified sample after seeking as during forward walking.
    pub fn at(&mut self, s: f64) -> Option<TransitionSample> {
        let s = if s.is_finite() {
            s.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let point = (((s * self.points as f64) + 1e-9).floor() as usize).min(self.points);
        if point < self.walk.at {
            let before = self.checkpoints.partition_point(|c| c.at <= point) - 1;
            self.walk = self.checkpoints[before].clone();
        }
        while self.walk.at < point {
            let next = self.walk.at + 1;
            let goal = (self.path)(next as f64 / self.points as f64);
            let mut stall = self.walk.stall.clone();
            let mut transition = self.walk.transition.clone();
            let mut context = ContinuationContext {
                options: &self.options,
                continuation: self.continuation,
                stall: &mut stall,
                transition: &mut transition,
            };
            let reached = (self.advance)(&goal, &self.walk.reached.variables, &mut context)?;
            self.walk = ProblemWalk {
                at: next,
                reached,
                stall,
                transition,
            };
            if next.is_multiple_of(CHECKPOINT) && self.checkpoints.len() == next / CHECKPOINT {
                self.checkpoints.push(self.walk.clone());
            }
        }
        Some(self.walk.reached.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use nalgebra::{DMatrix, Vector3};

    use super::*;
    use crate::tracking::Alternate;

    struct Folded<'a> {
        target: f64,
        max: f64,
        searches: Option<&'a Cell<usize>>,
    }

    impl Problem for Folded<'_> {
        fn variables(&self) -> usize {
            1
        }

        fn bounds(&self, _: usize) -> (f64, f64) {
            (-1.0, self.max)
        }

        fn cap(&self, _: usize, options: &Options) -> f64 {
            options.max_step
        }

        fn residual(&self, x: &[f64]) -> DVector<f64> {
            DVector::from_element(1, if self.converged(x) { 0.0 } else { 1.0 })
        }

        fn linearize(&self, x: &[f64]) -> (DVector<f64>, DMatrix<f64>) {
            (self.residual(x), DMatrix::zeros(1, 1))
        }

        fn converged(&self, x: &[f64]) -> bool {
            (x[0] - self.target).abs() < 1e-10
        }

        fn search(&self, _: &[f64]) -> Option<Vec<f64>> {
            if let Some(searches) = self.searches {
                searches.set(searches.get() + 1);
            }
            Some(vec![self.target])
        }
    }

    fn blocked(start: f64, destination: f64) -> ProblemTracked {
        ProblemTracked {
            variables: vec![start],
            status: TrackStatus::Blocked,
            iterations: 1,
            alternate: Some(Alternate {
                variables: vec![destination],
                within_limits: true,
            }),
        }
    }

    fn clearance(variables: &[f64]) -> DVector<f64> {
        DVector::from_element(1, variables[0].abs() - 0.25)
    }

    fn clearance_lower_bounds(from: &[f64], to: &[f64]) -> Option<DVector<f64>> {
        let nearest = if from[0].signum() == to[0].signum() {
            from[0].abs().min(to[0].abs())
        } else {
            0.0
        };
        Some(DVector::from_element(1, nearest - 0.25))
    }

    #[test]
    fn jump_sweeps_between_feasible_endpoints_and_filters_only_when_enforcing() {
        let problem = Folded {
            target: 1.0,
            max: 1.0,
            searches: None,
        };
        let constraints = TransitionConstraints {
            declared: Some(&clearance),
            declared_lower_bounds: Some(&clearance_lower_bounds),
            ..TransitionConstraints::default()
        };
        let jump = |limits, constraints| {
            continue_step(
                &problem,
                &[-1.0],
                blocked(-1.0, 1.0),
                &Options::default(),
                ContinuationOptions {
                    discontinuity: DiscontinuityMode::AllowJumps,
                    limits,
                },
                &mut TransitionState::default(),
                constraints,
            )
            .unwrap()
        };

        let enforced = jump(LimitsMode::KeepWithinLimits, constraints);
        assert_eq!(enforced.status, TrackStatus::Blocked);
        assert!(enforced.held_by_limits);
        assert!(!enforced.held_by_mechanism);
        assert_eq!(enforced.attempted_margins, [0]);
        assert_eq!(enforced.violated_margins, [0]);
        assert!((-0.250_13..=-0.25).contains(&enforced.variables[0]));

        let reported = jump(LimitsMode::ReportOnly, constraints);
        assert_eq!(reported.status, TrackStatus::OnTarget);
        assert!(reported.jumped);
        assert_eq!(reported.variables, [1.0]);
        assert_eq!(reported.violated_margins, [0]);
        assert_eq!(
            reported.variables,
            jump(LimitsMode::ReportOnly, TransitionConstraints::default()).variables
        );
    }

    #[test]
    fn reports_uncertified_guards_and_preserves_mechanism_when_reporting_declared_rows() {
        let problem = Folded {
            target: 1.0,
            max: 0.5,
            searches: None,
        };
        let unproven = constrain_step(
            &problem,
            &[-1.0],
            &[0.0],
            LimitsMode::KeepWithinLimits,
            TransitionConstraints {
                declared: Some(&clearance),
                ..TransitionConstraints::default()
            },
        )
        .unwrap();
        assert!(unproven.held_by_limits);
        assert!(unproven.uncertified_sweep);
        assert_eq!(unproven.variables, [-1.0]);
        assert_eq!(unproven.attempted_margins, [0]);
        assert!(unproven.violated_margins.is_empty());

        let mechanical = constrain_step(
            &problem,
            &[-1.0],
            &[1.0],
            LimitsMode::ReportOnly,
            TransitionConstraints {
                declared: Some(&clearance),
                declared_lower_bounds: Some(&clearance_lower_bounds),
                ..TransitionConstraints::default()
            },
        )
        .unwrap();
        assert!(mechanical.held_by_mechanism);
        assert!(!mechanical.held_by_limits);
        assert_eq!(mechanical.variables, [0.5]);
        assert_eq!(mechanical.violated_margins, [0]);
    }

    #[test]
    fn stop_short_preserves_the_local_answer_and_lag_walks_the_certified_prefix() {
        let problem = Folded {
            target: 1.0,
            max: 1.0,
            searches: None,
        };
        let options = Options {
            max_step: 0.2,
            ..Options::default()
        };
        let constraints = TransitionConstraints {
            declared: Some(&clearance),
            declared_lower_bounds: Some(&clearance_lower_bounds),
            ..TransitionConstraints::default()
        };
        let mut state = TransitionState::default();
        let stopped = continue_step(
            &problem,
            &[-1.0],
            blocked(-1.0, 1.0),
            &options,
            ContinuationOptions::default(),
            &mut state,
            constraints,
        )
        .unwrap();
        assert_eq!(stopped.variables, [-1.0]);
        assert_eq!(stopped.status, TrackStatus::Blocked);

        for limits in [LimitsMode::KeepWithinLimits, LimitsMode::ReportOnly] {
            state.clear();
            let mut previous = -1.0;
            let mut seen = false;
            let mut arrived = false;
            for _ in 0..12 {
                let next = continue_step(
                    &problem,
                    &[previous],
                    blocked(previous, 1.0),
                    &options,
                    ContinuationOptions {
                        discontinuity: DiscontinuityMode::Lag,
                        limits,
                    },
                    &mut state,
                    constraints,
                )
                .unwrap();
                let current = next.variables[0];
                assert!(current >= previous && current - previous <= options.max_step + 1e-15);
                assert!(!next.jumped);
                previous = current;
                seen |= !next.violated_margins.is_empty() || !next.attempted_margins.is_empty();
                if next.held_by_limits {
                    assert_eq!(limits, LimitsMode::KeepWithinLimits);
                    assert!((-0.250_013..=-0.25).contains(&current));
                    break;
                }
                arrived |= next.status == TrackStatus::OnTarget;
            }
            assert!(seen);
            assert_eq!(arrived, limits == LimitsMode::ReportOnly);
        }
    }

    #[test]
    fn grid_checkpoints_keep_lag_destination_across_a_new_target_and_seeks() {
        let path = |s| {
            let target = if s < 0.1 {
                -1.0
            } else if s < 0.25 {
                1.0
            } else {
                -0.5
            };
            Goal::Position(Vector3::new(target, 0.0, 0.0))
        };
        let searches = Cell::new(0);
        let advance = |goal: &Goal, start: &[f64], context: &mut ContinuationContext<'_>| {
            let Goal::Position(target) = goal else {
                unreachable!();
            };
            let problem = Folded {
                max: 1.0,
                target: target.x,
                searches: Some(&searches),
            };
            context.step(&problem, start, TransitionConstraints::default())
        };
        let make = || {
            ProblemContinuation::new(
                path,
                &[-1.0],
                Options {
                    max_step: 0.04,
                    catch_up_points: 200,
                    ..Options::default()
                },
                ContinuationOptions {
                    discontinuity: DiscontinuityMode::Lag,
                    ..ContinuationOptions::default()
                },
                advance,
            )
            .unwrap()
        };
        let mut fresh = make();
        let mut stepped = make();
        let at = 0.33;
        let expected = fresh.at(at).unwrap();
        assert_eq!(searches.get(), 1);
        assert!(expected.variables[0] > 0.7);
        assert_eq!(expected.status, TrackStatus::Lagging);
        for tick in 0..20 {
            stepped.at(tick as f64 / 60.0).unwrap();
        }
        assert_eq!(stepped.at(at).unwrap(), expected);
        stepped.at(0.95).unwrap();
        assert_eq!(stepped.at(at).unwrap(), expected);
    }
}
