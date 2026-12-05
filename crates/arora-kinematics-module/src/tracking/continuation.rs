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
    /// Part of the move could be neither shown valid by lower bounds nor
    /// sampled invalid: a hold before any sampled breach, a constraint with
    /// no bound function, or a report-only stretch left unresolved. An
    /// enforced constraint holds at the end of the last accepted piece;
    /// mechanism rows without a bound let a report-only move proceed.
    pub uncertified_sweep: bool,
    /// Declared rows witnessed negative along the move or at the first hold.
    pub violated_margins: Vec<usize>,
    /// Declared rows witnessed on the proposed move, including probes past
    /// a hold. These probes need not lie on the delivered path.
    pub attempted_margins: Vec<usize>,
    /// Under [`LimitsMode::KeepWithinLimits`], the start already broke a
    /// declared margin. Without
    /// [`TransitionConstraints::declared_signed`] the move is refused and
    /// the start returned; with it, the move may leave but not go deeper.
    pub start_outside_limits: bool,
    /// The move's first stretch (a thousandth of the move) was accepted
    /// without a lower bound for a row resting on its limit, because that
    /// row's value was strictly greater at the end of the stretch. Nothing
    /// between the start and that sample is bounded for that row; the rest
    /// of the move is.
    pub sampled_departure: bool,
}

/// Declared inequality values in the current problem's variables.
pub type DeclaredMargins<'a> = dyn Fn(&[f64]) -> DVector<f64> + 'a;

/// Lower bounds on every margin across the linear variable segment from
/// the first state to the second. Row order must match the source. Return
/// `None` when this bound cannot be calculated. The sweep may query either
/// endpoint first and use the tighter bound for each row.
pub type SweepBounds<'a> = dyn Fn(&[f64], &[f64]) -> Option<DVector<f64>> + 'a;

#[derive(Clone, Copy, Default)]
pub struct TransitionConstraints<'a> {
    pub declared: Option<&'a DeclaredMargins<'a>>,
    pub declared_lower_bounds: Option<&'a SweepBounds<'a>>,
    /// An alternate bound for the problem's mechanism margin rows.
    pub mechanism_lower_bounds: Option<&'a SweepBounds<'a>>,
    /// The declared margins stay signed where they are broken, decreasing
    /// as the breach deepens (as [`crate::clearance::Clearance::signed_margins`]
    /// does). A start that breaks one may then move as long as the bounds
    /// show that margin stays at or above its starting value, so
    /// `declared_lower_bounds` must bound the signed values. Leave it false
    /// for a margin that is clamped where broken, such as
    /// [`crate::clearance::Clearance::evaluate`]: a clamped margin cannot
    /// tell deeper from shallower.
    pub declared_signed: bool,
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
/// sample. The move is split into pieces, and a piece is accepted when its
/// end passes a point check and the lower bounds over it hold for every
/// enforced row. The one exception is the departure sliver
/// ([`TransitionSample::sampled_departure`]). The returned state is the
/// end, or the end of the last accepted piece before an enforced barrier.
/// Report-only declared rows never hold a move.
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
    let keep = limits == LimitsMode::KeepWithinLimits;
    // A row already broken at a signed start may not get worse; every other
    // row may not go below zero.
    let floors: Vec<f64> = declared_rows
        .iter()
        .map(|&value| {
            if keep && constraints.declared_signed && value < 0.0 {
                value
            } else {
                0.0
            }
        })
        .collect();
    let start_outside = keep && declared_rows.iter().any(|&value| value < 0.0);
    let mut scan = Sweep {
        problem,
        constraints,
        limits,
        floors,
        sampled: false,
        mechanism_rows: mechanism_rows.len(),
        mechanism_bounded: false,
        unbounded: false,
        pieces: 0,
        violated: vec![false; declared_rows.len()],
        attempted: vec![false; declared_rows.len()],
        accepted: start.to_vec(),
        held_by_limits: false,
        held_by_mechanism: false,
        uncertified: false,
    };
    let negative_at_start: Vec<usize> = declared_rows
        .iter()
        .enumerate()
        .filter_map(|(row, &value)| (value < 0.0).then_some(row))
        .collect();
    let start_check = scan.check(start, mechanism_rows, declared_rows)?;
    if !start_check.mechanism {
        return None;
    }
    if keep && start_check.declared.iter().any(|&v| v) {
        return Some(TransitionSample {
            variables: start.to_vec(),
            status: TrackStatus::Blocked,
            iterations: 0,
            jumped: false,
            held_by_limits: true,
            held_by_mechanism: false,
            uncertified_sweep: false,
            violated_margins: negative_at_start.clone(),
            attempted_margins: negative_at_start,
            start_outside_limits: true,
            sampled_departure: false,
        });
    }
    scan.record(&start_check);
    record(&mut scan.attempted, &start_check);
    // A source with rows but no bound even for the start has no bound
    // function: its rows cannot be shown valid between samples.
    scan.mechanism_bounded =
        scan.mechanism_rows == 0 || scan.mechanism_bounds(start, start).is_some();
    if start == end {
        scan.accepted.copy_from_slice(end);
    } else {
        let end_check = scan.point(end)?;
        record(&mut scan.attempted, &end_check);
        scan.march(start, end, end_check)?;
        if !keep && !scan.violated.is_empty() {
            let reached = scan.accepted.clone();
            let reached_check = scan.point(&reached)?;
            scan.record(&reached_check);
            scan.report(start, &reached, 0)?;
        }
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
        uncertified_sweep: scan.unbounded
            || scan.uncertified
                && (scan.held_by_limits
                    || scan.held_by_mechanism
                    || scan.violated.contains(&false)),
        violated_margins: negative_rows(scan.violated),
        attempted_margins: negative_rows(scan.attempted),
        start_outside_limits: start_outside,
        sampled_departure: scan.sampled,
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

/// Whether every row not skipped has a lower bound at or above its floor
/// over the segment. Both calls bound the same interval, even when the
/// bound is based on distance travelled from its first endpoint, so the
/// reverse call can show a retreat from contact valid.
fn certify_bounds(
    from: &[f64],
    to: &[f64],
    floors: &[f64],
    skip: impl Fn(usize) -> bool,
    bounds: impl Fn(&[f64], &[f64]) -> Option<DVector<f64>>,
) -> bool {
    let rows = floors.len();
    let holds = |values: &Option<DVector<f64>>, row: usize| {
        values.as_ref().is_some_and(|values| {
            let lower: f64 = values[row];
            lower.is_finite() && lower >= floors[row]
        })
    };
    let forward = bounds(from, to).filter(|values| values.len() == rows);
    if (0..rows).all(|row| skip(row) || holds(&forward, row)) {
        return true;
    }
    let reverse = bounds(to, from).filter(|values| values.len() == rows);
    (0..rows).all(|row| skip(row) || holds(&forward, row) || holds(&reverse, row))
}

/// The departure sliver, as a fraction of the move: the one stretch that is
/// accepted without a lower bound. A row resting on its floor at the start
/// (within [`RESTING`]) whose value at this fraction is strictly greater
/// than at the start is excused from its bound over this first stretch
/// only. A bound that grants a departure only when a margin grows at its
/// full Lipschitz rate holds every oblique retreat at its first step; past
/// the sliver the margin is positive and the rest of the move is bounded.
/// It is a thousandth so that what is not bounded is a thousandth of one
/// step (a tracking step is capped per variable), while the margin gained
/// across it is still large enough for the bounded pieces after it to grow.
const DEPARTURE_PROBE: f64 = 1e-3;
/// How far above its floor a row still rests on it, in the row's units.
const RESTING: f64 = 1e-6;
/// The shortest piece a march tries, as a fraction of the move.
const MIN_PIECE: f64 = 1e-9;
/// The most pieces one move tries before one last try of the rest. Each
/// piece queries a source's bound at most twice (forward and reverse).
const MAX_PIECES: usize = 200;

#[derive(Clone)]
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
    /// The least value each declared row may take on the move.
    floors: Vec<f64>,
    sampled: bool,
    mechanism_rows: usize,
    mechanism_bounded: bool,
    /// A piece was accepted with mechanism rows that have no bound.
    unbounded: bool,
    pieces: usize,
    violated: Vec<bool>,
    attempted: Vec<bool>,
    accepted: Vec<f64>,
    held_by_limits: bool,
    held_by_mechanism: bool,
    uncertified: bool,
}

// The report-only search for broken declared rows bisects to this depth.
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
            declared: declared_rows
                .iter()
                .zip(&self.floors)
                .map(|(&value, &floor)| value < floor)
                .collect(),
        })
    }

    fn declared(&self, variables: &[f64]) -> DVector<f64> {
        self.constraints
            .declared
            .map_or_else(|| DVector::zeros(0), |f| f(variables))
    }

    fn point(&self, variables: &[f64]) -> Option<PointCheck> {
        self.check(
            variables,
            self.problem.mechanism_margins(variables),
            self.declared(variables),
        )
    }

    fn record(&mut self, point: &PointCheck) {
        record(&mut self.violated, point);
    }

    fn mechanism_bounds(&self, from: &[f64], to: &[f64]) -> Option<DVector<f64>> {
        self.constraints.mechanism_lower_bounds.map_or_else(
            || self.problem.mechanism_sweep_lower_bounds(from, to),
            |bounds| bounds(from, to),
        )
    }

    /// Whether the mechanism and the enforced declared rows hold over one
    /// piece ending at `end`. `excused` rows (mechanism rows first) skip
    /// their bound.
    fn piece(
        &mut self,
        from: &[f64],
        to: &[f64],
        end: &PointCheck,
        excused: &[bool],
    ) -> (bool, bool) {
        self.pieces += 1;
        let keep = self.limits == LimitsMode::KeepWithinLimits;
        let rows = self.mechanism_rows;
        let mechanism = end.mechanism
            && (rows == 0
                || certify_bounds(
                    from,
                    to,
                    &vec![0.0; rows],
                    |row| excused[row],
                    |a, b| self.mechanism_bounds(a, b),
                )
                || !self.mechanism_bounded);
        // Only in report-only does a piece get here without a bound: the
        // move proceeds, flagged.
        self.unbounded |= mechanism && rows > 0 && !self.mechanism_bounded;
        let declared = !keep
            || self.violated.is_empty()
            || (!end.declared.contains(&true)
                && self
                    .constraints
                    .declared_lower_bounds
                    .is_some_and(|bounds| {
                        certify_bounds(from, to, &self.floors, |row| excused[rows + row], bounds)
                    }));
        (mechanism, declared)
    }

    /// Accept the first stretch of the move for rows that rest on their
    /// floor and rise at the probe, with every other row bounded.
    fn sliver(&mut self, start: &[f64], end: &[f64]) -> Option<bool> {
        let keep = self.limits == LimitsMode::KeepWithinLimits;
        let probe = interpolate(start, end, DEPARTURE_PROBE);
        let declared = |x: &[f64]| {
            if keep {
                self.declared(x)
            } else {
                DVector::zeros(0)
            }
        };
        let values = |x: &[f64]| -> Vec<f64> {
            let mechanism = self.problem.mechanism_margins(x);
            mechanism
                .iter()
                .chain(declared(x).iter())
                .copied()
                .collect()
        };
        let floors = vec![0.0; self.mechanism_rows];
        let floors = [floors.as_slice(), if keep { &self.floors } else { &[] }].concat();
        let (here, there) = (values(start), values(&probe));
        if here.len() != floors.len() || there.len() != floors.len() {
            return None;
        }
        let mut excused: Vec<bool> = (0..floors.len())
            .map(|row| {
                let (floor, value) = (floors[row], here[row]);
                floor <= value && value <= floor + RESTING && there[row] > value
            })
            .collect();
        if !excused.contains(&true) {
            return Some(false);
        }
        excused.resize(self.mechanism_rows + self.violated.len(), false);
        let check = self.point(&probe)?;
        record(&mut self.attempted, &check);
        let none = vec![false; excused.len()];
        if self.piece(start, &probe, &check, &none) == (true, true) {
            return Some(false);
        }
        let departs = self.piece(start, &probe, &check, &excused) == (true, true);
        if departs {
            self.sampled = true;
            self.accepted = probe;
        }
        Some(departs)
    }

    /// Advance by pieces from the start: each tries twice the last accepted
    /// piece and halves until its bounds hold, holding at the last accepted
    /// end when a piece gets shorter than [`MIN_PIECE`]. After
    /// [`MAX_PIECES`] the rest of the move is tried as one piece, and the
    /// move holds if it fails.
    fn march(&mut self, start: &[f64], end: &[f64], end_check: PointCheck) -> Option<()> {
        let keep = self.limits == LimitsMode::KeepWithinLimits;
        let none = vec![false; self.mechanism_rows + self.violated.len()];
        let unbounded_mechanism = self.mechanism_rows > 0 && !self.mechanism_bounded;
        let unbounded_declared =
            !self.violated.is_empty() && self.constraints.declared_lower_bounds.is_none();
        if keep && (unbounded_mechanism || unbounded_declared) {
            self.held_by_mechanism = unbounded_mechanism;
            self.held_by_limits = unbounded_declared;
            self.uncertified = true;
            return Some(());
        }
        let (mut at, mut piece, mut sliver): (f64, f64, bool) = (0.0, 0.5, false);
        while at < 1.0 {
            let from = self.accepted.clone();
            let mut length = (2.0 * piece).min(1.0 - at);
            let mut seen_mechanism = false;
            let mut seen_declared = vec![false; self.violated.len()];
            loop {
                // Out of pieces, try the rest of the move once.
                let last = self.pieces >= MAX_PIECES;
                if last {
                    length = 1.0 - at;
                }
                let reach = if at + length >= 1.0 { 1.0 } else { at + length };
                let to = interpolate(start, end, reach);
                let check = if reach == 1.0 {
                    end_check.clone()
                } else {
                    let check = self.point(&to)?;
                    record(&mut self.attempted, &check);
                    check
                };
                let (mechanism, declared) = self.piece(&from, &to, &check, &none);
                if mechanism && declared {
                    (at, piece) = (reach, length);
                    self.accepted = to;
                    break;
                }
                seen_mechanism |= !check.mechanism;
                if keep {
                    record(&mut seen_declared, &check);
                }
                if at == 0.0 && !sliver && !last {
                    sliver = true;
                    if self.sliver(start, end)? {
                        (at, piece) = (DEPARTURE_PROBE, DEPARTURE_PROBE);
                        break;
                    }
                }
                length *= 0.5;
                if last || length < MIN_PIECE {
                    self.held_by_mechanism = !mechanism;
                    self.held_by_limits = keep && !declared;
                    let seen = seen_declared.contains(&true);
                    self.uncertified |= (self.held_by_mechanism && !seen_mechanism)
                        || (self.held_by_limits && !seen);
                    if self.held_by_limits {
                        for (row, seen) in self.violated.iter_mut().zip(seen_declared) {
                            *row |= seen;
                        }
                    }
                    return Some(());
                }
            }
        }
        Some(())
    }

    /// In report-only, look for broken declared rows on the delivered
    /// move by bisection. A stretch neither bounded nor sampled broken is
    /// marked uncertified.
    fn report(&mut self, from: &[f64], to: &[f64], depth: usize) -> Option<()> {
        if self.violated.iter().all(|&seen| seen) {
            return Some(());
        }
        let bounds = self.constraints.declared_lower_bounds;
        if bounds.is_some_and(|bounds| {
            certify_bounds(from, to, &self.floors, |row| self.violated[row], bounds)
        }) {
            return Some(());
        }
        let limit = if bounds.is_some() {
            MAX_SWEEP_DEPTH
        } else {
            UNBOUNDED_REPORT_DEPTH
        };
        let mid = interpolate(from, to, 0.5);
        if depth >= limit || mid == from || mid == to {
            self.uncertified = true;
            return Some(());
        }
        let check = self.point(&mid)?;
        record(&mut self.attempted, &check);
        self.record(&check);
        self.report(from, &mid, depth + 1)?;
        self.report(&mid, to, depth + 1)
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
    /// sample after seeking as during forward walking.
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
    use std::{cell::Cell, collections::BTreeMap};

    use nalgebra::{DMatrix, Matrix4, Translation3, Vector3};

    use super::*;
    use crate::{
        clearance::{Clearance, ClearanceSpec, LinkMotion, LinkTransforms},
        tracking::Alternate,
    };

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
    fn sweep_can_retreat_from_an_exact_declared_limit() {
        let problem = Folded {
            target: 0.5,
            max: 1.0,
            searches: None,
        };
        let declared = |x: &[f64]| DVector::from_element(1, x[0]);
        let bound = |from: &[f64], to: &[f64]| {
            Some(DVector::from_element(1, from[0] - (to[0] - from[0]).abs()))
        };
        let constraints = TransitionConstraints {
            declared: Some(&declared),
            declared_lower_bounds: Some(&bound),
            ..TransitionConstraints::default()
        };
        let sweep = |from, to| {
            constrain_step(
                &problem,
                &[from],
                &[to],
                LimitsMode::KeepWithinLimits,
                constraints,
            )
            .unwrap()
        };
        let at_limit = sweep(0.5, 0.0);
        assert_eq!(at_limit.variables, [0.0]);
        assert!(!at_limit.held_by_limits);
        assert_eq!(declared(&at_limit.variables)[0], 0.0);
        let returned = sweep(at_limit.variables[0], 0.5);
        assert_eq!(returned.variables, [0.5]);
        assert!(!returned.held_by_limits);
        assert!(!returned.uncertified_sweep);
    }

    #[test]
    fn sweep_can_retreat_from_clearance_but_cannot_cross_it() {
        let problem = Folded {
            target: 0.75,
            max: 1.0,
            searches: None,
        };
        let spec: ClearanceSpec = serde_json::from_str(
            r#"{
                "shapes": [
                    {"link":"fixed","shape":{"kind":"sphere","radius":0.125}},
                    {"link":"moving","shape":{"kind":"sphere","radius":0.125}}
                ],
                "pairs": [{"links":["fixed","moving"],"gap":0.125}]
            }"#,
        )
        .unwrap();
        let transforms = |x: f64| -> LinkTransforms {
            BTreeMap::from([
                ("fixed".into(), Matrix4::identity()),
                (
                    "moving".into(),
                    Translation3::new(x, 0.0, 0.0).to_homogeneous(),
                ),
            ])
        };
        let clearance = Clearance::prepare(&spec, &[], &transforms(0.75)).unwrap();
        let declared = |x: &[f64]| clearance.evaluate(&transforms(x[0])).unwrap();
        let bound = |from: &[f64], to: &[f64]| {
            let motion = BTreeMap::from([
                ("fixed".into(), LinkMotion::default()),
                (
                    "moving".into(),
                    LinkMotion {
                        translation: (to[0] - from[0]).abs(),
                        rotation: 0.0,
                    },
                ),
            ]);
            clearance
                .swept_lower_bounds(&transforms(from[0]), &motion)
                .ok()
        };
        let constraints = TransitionConstraints {
            declared: Some(&declared),
            declared_lower_bounds: Some(&bound),
            ..TransitionConstraints::default()
        };
        let sweep = |from, to| {
            constrain_step(
                &problem,
                &[from],
                &[to],
                LimitsMode::KeepWithinLimits,
                constraints,
            )
            .unwrap()
        };
        let edge = sweep(0.75, 0.375);
        assert_eq!(edge.variables, [0.375]);
        assert_eq!(declared(&edge.variables)[0], 0.0);
        let returned = sweep(edge.variables[0], 0.75);
        assert_eq!(returned.variables, [0.75]);
        assert!(!returned.held_by_limits);
        assert!(!returned.uncertified_sweep);

        let other_side = -0.375;
        assert_eq!(declared(&[other_side])[0], 0.0);
        let crossed = sweep(edge.variables[0], other_side);
        assert_eq!(crossed.variables, edge.variables);
        assert!(crossed.held_by_limits);
        assert_eq!(crossed.violated_margins, [0]);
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
    fn stop_short_preserves_the_local_answer_and_lag_walks_the_accepted_prefix() {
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

    /// Free variables in a box, never on target, with optional mechanism
    /// margins and no bound for them.
    struct Plane {
        variables: usize,
        half_width: f64,
        mechanism: fn(&[f64]) -> DVector<f64>,
    }

    const PLANE: Plane = Plane {
        variables: 2,
        half_width: 1.0,
        mechanism: |_| DVector::zeros(0),
    };

    impl Problem for Plane {
        fn variables(&self) -> usize {
            self.variables
        }

        fn bounds(&self, _: usize) -> (f64, f64) {
            (-self.half_width, self.half_width)
        }

        fn cap(&self, _: usize, options: &Options) -> f64 {
            options.max_step
        }

        fn residual(&self, _: &[f64]) -> DVector<f64> {
            DVector::from_element(1, 1.0)
        }

        fn linearize(&self, x: &[f64]) -> (DVector<f64>, DMatrix<f64>) {
            (self.residual(x), DMatrix::zeros(1, self.variables))
        }

        fn converged(&self, _: &[f64]) -> bool {
            false
        }

        fn margins(&self, x: &[f64]) -> DVector<f64> {
            (self.mechanism)(x)
        }
    }

    fn keep(
        from: [f64; 2],
        to: [f64; 2],
        constraints: TransitionConstraints<'_>,
    ) -> Option<TransitionSample> {
        constrain_step(
            &PLANE,
            &from,
            &to,
            LimitsMode::KeepWithinLimits,
            constraints,
        )
    }

    #[test]
    fn resting_on_a_joint_limit_moves_inward_and_not_past_it() {
        let inward = keep([1.0, 0.0], [0.9, 0.2], TransitionConstraints::default()).unwrap();
        assert_eq!(inward.variables, [0.9, 0.2]);
        assert!(!inward.held_by_mechanism);
        let past = keep([1.0, 0.0], [1.1, 0.2], TransitionConstraints::default()).unwrap();
        assert!(past.held_by_mechanism);
        assert_eq!(past.variables, [1.0, 0.0]);
    }

    #[test]
    fn resting_on_a_declared_limit_moves_away_obliquely_and_not_into_it() {
        // x0 >= 0, with the honest Lipschitz bound of a unit-slope row.
        let declared = |x: &[f64]| DVector::from_element(1, x[0]);
        let bound = |from: &[f64], to: &[f64]| {
            let travel = ((to[0] - from[0]).powi(2) + (to[1] - from[1]).powi(2)).sqrt();
            Some(DVector::from_element(1, from[0] - travel))
        };
        let constraints = TransitionConstraints {
            declared: Some(&declared),
            declared_lower_bounds: Some(&bound),
            ..TransitionConstraints::default()
        };
        for along in [0.0, 0.3, 1.0, 3.0] {
            let away = keep([0.0, 0.0], [0.1, 0.1 * along], constraints).unwrap();
            assert_eq!(away.variables, [0.1, 0.1 * along], "{along}");
            assert!(!away.held_by_limits);
            // Straight out, the reverse bound holds without the sliver.
            assert_eq!(away.sampled_departure, along > 0.0, "{along}");
        }
        // Along the limit the margin does not rise, so nothing departs.
        let sideways = keep([0.0, 0.0], [0.0, 0.2], constraints).unwrap();
        assert!(sideways.held_by_limits);
        assert_eq!(sideways.variables, [0.0, 0.0]);
        assert!(!sideways.sampled_departure);
        let into = keep([0.0, 0.0], [-0.1, 0.3], constraints).unwrap();
        assert!(into.held_by_limits);
        assert_eq!(into.variables, [0.0, 0.0]);
        // Not resting: a start above the floor gets no sliver.
        let near = keep([1e-3, 0.0], [0.1, 0.3], constraints).unwrap();
        assert_eq!(near.variables, [0.1, 0.3]);
        assert!(!near.sampled_departure);
        // Straight out to the box: the first stretch is bounded, so the
        // sliver is not used even though the move is held later.
        let boxed = keep([0.0, 0.0], [2.0, 0.0], constraints).unwrap();
        assert!(boxed.held_by_mechanism);
        assert_eq!(boxed.variables, [1.0, 0.0]);
        assert!(!boxed.sampled_departure);
    }

    fn spheres(radius: f64, gap: f64) -> (Clearance, impl Fn(&[f64]) -> LinkTransforms) {
        let spec: ClearanceSpec = serde_json::from_value(serde_json::json!({
            "shapes": [
                {"link": "fixed", "shape": {"kind": "sphere", "radius": radius}},
                {"link": "moving", "shape": {"kind": "sphere", "radius": radius}}
            ],
            "pairs": [{"links": ["fixed", "moving"], "gap": gap}]
        }))
        .unwrap();
        let transforms = |x: &[f64]| -> LinkTransforms {
            BTreeMap::from([
                ("fixed".into(), Matrix4::identity()),
                (
                    "moving".into(),
                    Translation3::new(x[0], x[1], 0.0).to_homogeneous(),
                ),
            ])
        };
        let clearance = Clearance::prepare(&spec, &[], &transforms(&[0.9, 0.0])).unwrap();
        (clearance, transforms)
    }

    fn sphere_motion(travel: f64) -> BTreeMap<String, LinkMotion> {
        BTreeMap::from([
            ("fixed".into(), LinkMotion::default()),
            (
                "moving".into(),
                LinkMotion {
                    translation: travel,
                    rotation: 0.0,
                },
            ),
        ])
    }

    fn distance(from: &[f64], to: &[f64]) -> f64 {
        from.iter()
            .zip(to)
            .map(|(a, b)| (b - a).powi(2))
            .sum::<f64>()
            .sqrt()
    }

    #[test]
    fn resting_on_a_clearance_retreats_obliquely_and_not_into_it() {
        let (clearance, transforms) = spheres(0.125, 0.125);
        let declared = |x: &[f64]| clearance.evaluate(&transforms(x)).unwrap();
        let bound = |from: &[f64], to: &[f64]| {
            clearance
                .swept_lower_bounds(&transforms(from), &sphere_motion(distance(from, to)))
                .ok()
        };
        let constraints = TransitionConstraints {
            declared: Some(&declared),
            declared_lower_bounds: Some(&bound),
            ..TransitionConstraints::default()
        };
        // Centres 0.375 apart is contact with the gap.
        let rest = [0.375 + 1e-12, 0.0];
        assert!(declared(&rest)[0] >= 0.0);
        for degrees in [0.0_f64, 10.0, 30.0, 60.0, OBLIQUE_LIMIT_DEGREES] {
            let (sin, cos) = degrees.to_radians().sin_cos();
            let to = [rest[0] + 0.2 * cos, 0.2 * sin];
            let away = keep(rest, to, constraints).unwrap();
            assert_eq!(away.variables, to, "{degrees} degrees off the normal");
            assert!(!away.held_by_limits);
            assert!(!away.start_outside_limits);
        }
        let into = keep(rest, [rest[0] - 0.05, 0.1], constraints).unwrap();
        assert!(into.held_by_limits);
        assert_eq!(into.variables, rest);
    }

    /// The steepest retreat from contact, off the normal, that the march
    /// finishes within its piece cap in the test above.
    const OBLIQUE_LIMIT_DEGREES: f64 = 85.0;

    #[test]
    fn an_overlapping_start_can_leave_but_not_go_deeper() {
        let (clearance, transforms) = spheres(0.125, 0.125);
        let signed = |x: &[f64]| clearance.signed_margins(&transforms(x)).unwrap();
        let clamped = |x: &[f64]| clearance.evaluate(&transforms(x)).unwrap();
        let clamped_bound = |from: &[f64], to: &[f64]| {
            clearance
                .swept_lower_bounds(&transforms(from), &sphere_motion(distance(from, to)))
                .ok()
        };
        // Two spheres' signed margin changes no faster than their centres
        // move, so this bounds the signed margin; the clamped bound does not.
        let signed_bound =
            |from: &[f64], to: &[f64]| Some(signed(from).add_scalar(-distance(from, to)));
        // Centres 0.2 apart: the spheres overlap by 0.05.
        let start = [0.2, 0.0];
        assert!(signed(&start)[0] < clamped(&start)[0]);

        let refused = keep(
            start,
            [0.4, 0.1],
            TransitionConstraints {
                declared: Some(&clamped),
                declared_lower_bounds: Some(&clamped_bound),
                ..TransitionConstraints::default()
            },
        )
        .unwrap();
        assert!(refused.start_outside_limits);
        assert!(refused.held_by_limits);
        assert_eq!(refused.variables, start);
        assert_eq!(refused.violated_margins, [0]);

        let constraints = TransitionConstraints {
            declared: Some(&signed),
            declared_lower_bounds: Some(&signed_bound),
            declared_signed: true,
            ..TransitionConstraints::default()
        };
        for to in [[0.4, 0.1], [0.25, 0.0], [0.25, 0.1]] {
            let left = keep(start, to, constraints).unwrap();
            assert!(left.start_outside_limits);
            assert!(!left.held_by_limits, "{to:?}");
            assert_eq!(left.variables, to);
            assert!(signed(&left.variables)[0] >= signed(&start)[0]);
        }
        for to in [[0.15, 0.0], [0.1, 0.05]] {
            let deeper = keep(start, to, constraints).unwrap();
            assert!(deeper.held_by_limits, "{to:?}");
            assert_eq!(deeper.variables, start);
        }
    }

    #[test]
    fn a_clamped_overlap_with_no_gap_does_not_go_deeper() {
        let (clearance, transforms) = spheres(0.125, 0.0);
        let declared = |x: &[f64]| clearance.evaluate(&transforms(x)).unwrap();
        let bound = |from: &[f64], to: &[f64]| {
            clearance
                .swept_lower_bounds(&transforms(from), &sphere_motion(distance(from, to)))
                .ok()
        };
        let constraints = TransitionConstraints {
            declared: Some(&declared),
            declared_lower_bounds: Some(&bound),
            ..TransitionConstraints::default()
        };
        // Overlapping, but the clamped margin reads exactly zero.
        let start = [0.2, 0.0];
        assert_eq!(declared(&start)[0], 0.0);
        let deeper = keep(start, [0.05, 0.0], constraints).unwrap();
        assert!(!deeper.start_outside_limits);
        assert!(deeper.held_by_limits);
        assert!(!deeper.sampled_departure);
        assert_eq!(deeper.variables, start);
    }

    #[test]
    fn a_move_through_a_sphere_stops_before_contact() {
        // The moving sphere orbits the origin at unit radius; the fixed one
        // sits on the orbit at angle pi.
        let (clearance, _) = spheres(0.1, 0.0);
        let transforms = |x: &[f64]| -> LinkTransforms {
            BTreeMap::from([
                (
                    "fixed".into(),
                    Translation3::new(-1.0, 0.0, 0.0).to_homogeneous(),
                ),
                (
                    "moving".into(),
                    Translation3::new(x[0].cos(), x[0].sin(), 0.0).to_homogeneous(),
                ),
            ])
        };
        let declared = |x: &[f64]| clearance.evaluate(&transforms(x)).unwrap();
        // The arc bounds how far the moving centre travels.
        let bound = |from: &[f64], to: &[f64]| {
            clearance
                .swept_lower_bounds(&transforms(from), &sphere_motion((to[0] - from[0]).abs()))
                .ok()
        };
        let orbit = Plane {
            variables: 1,
            half_width: 10.0,
            ..PLANE
        };
        let start = [-0.5];
        assert!(declared(&start)[0] > 1.0);
        let moved = constrain_step(
            &orbit,
            &start,
            &[2.0 * std::f64::consts::PI - 0.5],
            LimitsMode::KeepWithinLimits,
            TransitionConstraints {
                declared: Some(&declared),
                declared_lower_bounds: Some(&bound),
                ..TransitionConstraints::default()
            },
        )
        .unwrap();
        // Contact is where the centres are 0.2 apart: 2 cos(angle / 2) = 0.2.
        let contact = 2.0 * 0.1_f64.acos();
        assert!(moved.held_by_limits);
        assert!(!moved.sampled_departure);
        assert!(moved.variables[0] <= contact, "{:?}", moved.variables);
        assert!(moved.variables[0] > contact - 1e-3, "{:?}", moved.variables);
        assert!(declared(&moved.variables)[0] >= 0.0);
    }

    /// x0 + scale t (t - 0.1) (t - 0.2) with t = x1: along x1 it dips
    /// between t = 0.1 and t = 0.2.
    fn cubic(x: &[f64], scale: f64) -> f64 {
        scaled_cubic(x, scale, 0.1)
    }

    fn scaled_cubic(x: &[f64], scale: f64, root: f64) -> f64 {
        let t = x[1];
        x[0] + scale * t * (t - root) * (t - 2.0 * root)
    }

    /// The least value of `offset + scaled_cubic` over a segment, exact
    /// when x0 is fixed.
    fn exact_cubic_bound(
        scale: f64,
        root: f64,
        offset: f64,
    ) -> impl Fn(&[f64], &[f64]) -> Option<DVector<f64>> {
        move |from: &[f64], to: &[f64]| {
            let (low, high) = (from[1].min(to[1]), from[1].max(to[1]));
            let turning = root / 3.0_f64.sqrt();
            let least = [low, high, root - turning, root + turning]
                .into_iter()
                .filter(|t| (low..=high).contains(t))
                .map(|t| scaled_cubic(&[0.0, t], scale, root))
                .fold(f64::INFINITY, f64::min);
            Some(DVector::from_element(
                1,
                offset + from[0].min(to[0]) + least,
            ))
        }
    }

    fn lipschitz(lipschitz: f64, scale: f64) -> impl Fn(&[f64], &[f64]) -> Option<DVector<f64>> {
        move |from: &[f64], to: &[f64]| {
            Some(DVector::from_element(
                1,
                cubic(from, scale) - lipschitz * distance(from, to),
            ))
        }
    }

    #[test]
    fn a_dip_between_samples_is_held_before_it() {
        let declared = |x: &[f64]| DVector::from_element(1, cubic(x, 100.0));
        // On t in [0, 0.2] the slope is at most 2 along x1 and 1 along x0.
        let bound = lipschitz(3.0, 100.0);
        let constraints = TransitionConstraints {
            declared: Some(&declared),
            declared_lower_bounds: Some(&bound),
            ..TransitionConstraints::default()
        };
        let held = keep([0.01, 0.0], [0.01, 0.2], constraints).unwrap();
        assert!(held.held_by_limits);
        assert!(!held.sampled_departure);
        // The margin first reaches zero just past t = 0.11.
        assert!(held.variables[1] < 0.1102, "{:?}", held.variables);
        assert!(declared(&held.variables)[0] >= 0.0);
    }

    #[test]
    fn a_dip_after_the_departure_sliver_is_held_before_it() {
        // Resting at zero and rising: the sliver applies, but the dip lies
        // past it, where the move is bounded.
        let declared = |x: &[f64]| DVector::from_element(1, cubic(x, 100.0));
        // On t in [0, 1] the slope along x1 is at most 242.
        let bound = lipschitz(250.0, 100.0);
        let constraints = TransitionConstraints {
            declared: Some(&declared),
            declared_lower_bounds: Some(&bound),
            ..TransitionConstraints::default()
        };
        let held = keep([0.0, 0.0], [0.0, 1.0], constraints).unwrap();
        assert!(held.held_by_limits);
        assert!(held.sampled_departure);
        assert!(held.variables[1] < 0.1, "{:?}", held.variables);
        assert!(declared(&held.variables)[0] >= 0.0);
    }

    #[test]
    fn an_exact_bound_holds_a_shallow_dip() {
        // The dip reaches about -0.006 at its least.
        let scale = 20.0;
        let declared = |x: &[f64]| DVector::from_element(1, 0.002 + cubic(x, scale));
        let bound = exact_cubic_bound(scale, 0.1, 0.002);
        let constraints = TransitionConstraints {
            declared: Some(&declared),
            declared_lower_bounds: Some(&bound),
            ..TransitionConstraints::default()
        };
        let held = keep([0.0, 0.0], [0.0, 0.2], constraints).unwrap();
        assert!(held.held_by_limits);
        assert!(held.variables[1] < 0.12, "{:?}", held.variables);
        assert!(declared(&held.variables)[0] >= 0.0);
    }

    #[test]
    fn a_start_above_its_floor_gets_no_sliver_over_an_early_dip() {
        // The same dip squeezed into the first ten-thousandth of the
        // move, and risen far above the start by the probe. The start is
        // above its floor, so the dip must be bounded, not sampled past.
        let (scale, root) = (1.56e10, 1e-4);
        let declared = |x: &[f64]| DVector::from_element(1, 0.002 + scaled_cubic(x, scale, root));
        assert!(declared(&[0.0, 1e-3])[0] > declared(&[0.0, 0.0])[0]);
        let bound = exact_cubic_bound(scale, root, 0.002);
        let constraints = TransitionConstraints {
            declared: Some(&declared),
            declared_lower_bounds: Some(&bound),
            ..TransitionConstraints::default()
        };
        let held = keep([0.0, 0.0], [0.0, 1.0], constraints).unwrap();
        assert!(held.held_by_limits);
        assert!(!held.sampled_departure);
        assert!(held.variables[1] < root * 1.2, "{:?}", held.variables);
        assert!(declared(&held.variables)[0] >= 0.0);
    }

    #[test]
    fn a_mechanism_crossing_without_bounds_is_held_or_flagged() {
        let problem = Plane {
            mechanism: |x| DVector::from_element(1, cubic(x, 100.0)),
            ..PLANE
        };
        let step = |limits| {
            constrain_step(
                &problem,
                &[0.01, 0.0],
                &[0.01, 0.2],
                limits,
                TransitionConstraints::default(),
            )
            .unwrap()
        };
        let kept = step(LimitsMode::KeepWithinLimits);
        assert!(kept.held_by_mechanism);
        assert!(kept.uncertified_sweep);
        assert_eq!(kept.variables, [0.01, 0.0]);
        let reported = step(LimitsMode::ReportOnly);
        assert!(!reported.held_by_mechanism);
        assert!(reported.uncertified_sweep);
        assert_eq!(reported.variables, [0.01, 0.2]);
    }
}
