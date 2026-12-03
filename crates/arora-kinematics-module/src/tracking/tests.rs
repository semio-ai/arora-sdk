//! Continuity, rate independence and reach of the tracking solve, on chains
//! defined here: a six-revolute arm with the published UR5 link parameters,
//! a three-joint leg with a mimic ankle, and an eight-joint arm on a
//! prismatic lift.

use std::f64::consts::PI;

use nalgebra::{DMatrix, DVector, Isometry3, Translation3, UnitQuaternion, Vector3};

use super::*;
use crate::chain::{Dof, JointKind, Solver, Step};
use crate::kinematics::{fk, ik_blend, solve_near, Target, SEARCHES};

/// A fixed linear congruential sequence in [0, 1).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next()
    }

    fn direction(&mut self) -> Vector3<f64> {
        loop {
            let v = Vector3::new(
                self.range(-1., 1.),
                self.range(-1., 1.),
                self.range(-1., 1.),
            );
            if let Some(u) = v.try_normalize(1e-3) {
                return u;
            }
        }
    }
}

fn solver() -> Solver {
    Solver {
        rotation_weight: 0.2,
        position_tolerance: 1e-5,
        rotation_tolerance: 1e-4,
    }
}

fn dof(name: &str, min: f64, max: f64, default: f64) -> Dof {
    Dof {
        id: name.into(),
        name: name.into(),
        min,
        max,
        default,
    }
}

fn moving(dof: usize, kind: JointKind, axis: [f64; 3], multiplier: f64) -> Step {
    Step::Joint {
        name: format!("joint{dof}"),
        kind,
        axis,
        dof,
        multiplier,
        offset: 0.0,
    }
}

fn revolute(dof: usize, axis: [f64; 3]) -> Step {
    moving(dof, JointKind::Revolute, axis, 1.0)
}

/// A translation, then a turn of `roll` about x.
fn fixed(translation: [f64; 3], roll: f64) -> Step {
    let (s, c) = (roll / 2.0).sin_cos();
    Step::Fixed {
        translation,
        rotation: [s, 0.0, 0.0, c],
    }
}

fn chain(joints: Vec<Dof>, steps: Vec<Step>) -> Chain {
    Chain {
        root: "root".into(),
        tip: "tip".into(),
        joints,
        steps,
        held: Vec::new(),
        solver: solver(),
    }
}

const Z: [f64; 3] = [0., 0., 1.];
const Y: [f64; 3] = [0., 1., 0.];
const X: [f64; 3] = [1., 0., 0.];

/// Six revolute joints with the published UR5 Denavit–Hartenberg
/// parameters (each joint turns about z, then `d` along z, `a` along x and
/// `alpha` about x), limited to ±π.
fn ur5() -> Chain {
    let dh = [
        (0.089159, 0.0, PI / 2.0),
        (0.0, -0.425, 0.0),
        (0.0, -0.39225, 0.0),
        (0.10915, 0.0, PI / 2.0),
        (0.09465, 0.0, -PI / 2.0),
        (0.0823, 0.0, 0.0),
    ];
    let mut steps = Vec::new();
    for (i, (d, a, alpha)) in dh.iter().enumerate() {
        steps.push(revolute(i, Z));
        steps.push(fixed([*a, 0.0, *d], *alpha));
    }
    let joints = (0..6)
        .map(|i| dof(&format!("q{i}"), -PI, PI, 0.0))
        .collect();
    chain(joints, steps)
}

/// A leg: hip roll and pitch, a knee, and an ankle that follows the knee by
/// -0.5 (a mimic joint) and carries a toe ahead of it. Three degrees of
/// freedom, solved for the toe's position.
fn leg() -> Chain {
    let joints = vec![
        dof("hip_roll", -0.4, 0.8, 0.0),
        dof("hip_pitch", -1.6, 1.6, 0.3),
        dof("knee", -2.6, -0.05, -0.8),
    ];
    let steps = vec![
        revolute(0, X),
        revolute(1, Y),
        fixed([0.0, 0.0, -0.22], 0.0),
        revolute(2, Y),
        fixed([0.0, 0.0, -0.22], 0.0),
        moving(2, JointKind::Revolute, Y, -0.5),
        fixed([0.06, 0.0, -0.03], 0.0),
    ];
    chain(joints, steps)
}

/// A prismatic lift under a seven-revolute arm: eight degrees of freedom
/// for a pose, so two to spare.
fn long_arm() -> Chain {
    let joints = vec![
        dof("lift", 0.0, 0.4, 0.2),
        dof("a1", -2.9, 2.9, 0.0),
        dof("a2", -2.0, 2.0, 0.3),
        dof("a3", -2.9, 2.9, 0.0),
        dof("a4", -2.0, 2.0, 0.8),
        dof("a5", -2.9, 2.9, 0.0),
        dof("a6", -2.0, 2.0, 0.5),
        dof("a7", -3.0, 3.0, 0.0),
    ];
    let steps = vec![
        moving(0, JointKind::Prismatic, Z, 1.0),
        fixed([0.0, 0.0, 0.1], 0.0),
        revolute(1, Z),
        fixed([0.0, 0.0, 0.2], 0.0),
        revolute(2, Y),
        fixed([0.0, 0.0, 0.2], 0.0),
        revolute(3, Z),
        fixed([0.0, 0.0, 0.2], 0.0),
        revolute(4, Y),
        fixed([0.0, 0.0, 0.2], 0.0),
        revolute(5, Z),
        fixed([0.0, 0.0, 0.19], 0.0),
        revolute(6, Y),
        fixed([0.0, 0.0, 0.08], 0.0),
        revolute(7, Z),
        fixed([0.0, 0.0, 0.05], 0.0),
    ];
    chain(joints, steps)
}

/// The chains under test, each with the kind of goal it is solved for.
fn chains() -> Vec<(&'static str, Chain, Target)> {
    vec![
        ("ur5", ur5(), Target::Pose),
        ("leg", leg(), Target::Position),
        ("long arm", long_arm(), Target::Pose),
    ]
}

fn goal_of(kind: Target, tip: &Isometry3<f64>) -> Goal {
    match kind {
        Target::Position => Goal::Position(tip.translation.vector),
        _ => Goal::Pose(*tip),
    }
}

/// Random joints within the middle 80 % of each range.
fn random_joints(chain: &Chain, rng: &mut Rng) -> Vec<f64> {
    chain
        .joints
        .iter()
        .map(|j| {
            let margin = 0.1 * (j.max - j.min);
            rng.range(j.min + margin, j.max - margin)
        })
        .collect()
}

fn largest_change(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f64::max)
}

/// The weighted size of the move from goal `a` to goal `b`: metres plus the
/// rotation weight times radians.
fn goal_step(chain: &Chain, a: &Goal, b: &Goal) -> f64 {
    let (p, r) = goal_distance(a, b);
    p + chain.solver.rotation_weight * r
}

/// A straight line sampled 60 times over one second.
const FRAMES: usize = 60;

struct Line {
    start: Vec<f64>,
    from: Goal,
    to: Goal,
}

impl Line {
    fn goals(&self) -> Vec<Goal> {
        let path = line(&self.from, &self.to).unwrap();
        (0..=FRAMES)
            .map(|i| path(i as f64 / FRAMES as f64))
            .collect()
    }
}

/// Lines from the tip at random joints: 5 cm in a random direction and, for
/// a pose, a turn of 0.2 rad about a random axis.
fn short_lines(chain: &Chain, kind: Target, count: usize, rng: &mut Rng) -> Vec<Line> {
    (0..count)
        .map(|_| {
            let start = random_joints(chain, rng);
            let tip = fk(chain, &start);
            let shift = rng.direction() * 0.05;
            let turn = UnitQuaternion::from_scaled_axis(rng.direction() * 0.2);
            let end = Isometry3::from_parts(
                Translation3::from(tip.translation.vector + shift),
                turn * tip.rotation,
            );
            Line {
                start,
                from: goal_of(kind, &tip),
                to: goal_of(kind, &end),
            }
        })
        .collect()
}

/// Each frame of `goals` tracked from the one before, the first from
/// `start`.
fn follow(chain: &Chain, goals: &[Goal], start: &[f64]) -> Vec<Tracked> {
    let mut previous = start.to_vec();
    goals
        .iter()
        .map(|goal| {
            let t = track(chain, goal, &previous, &Options::default());
            previous = t.joints.clone();
            t
        })
        .collect()
}

/// The smallest singular value of the weighted Jacobian at `joints`.
fn smallest_singular_value(chain: &Chain, joints: &[f64], goal: &Goal) -> f64 {
    let (_, j) = kinematics::jacobian(chain, joints, goal);
    j.svd(false, false).singular_values.min()
}

/// Away from a singular pose: the weighted Jacobian's smallest singular
/// value is at least this, in metres per radian. A unit weighted goal step
/// then needs at most 1 / SINGULAR radians of joint motion to follow.
const SINGULAR: f64 = 0.03;

/// The continuity constant pinned for lines that stay reachable and away
/// from singular poses and limits: no joint moves more than this many
/// radians per metre of weighted goal step in one frame.
const CONTINUITY: f64 = 30.0;

/// The largest per-frame ratio of joint step to weighted goal step along
/// `frames`, when every frame is on target, away from a singular pose by
/// [`SINGULAR`] and off every limit; `None` otherwise.
fn continuity(chain: &Chain, goals: &[Goal], frames: &[Tracked]) -> Option<f64> {
    let mut worst: f64 = 0.0;
    for (i, (goal, frame)) in goals.iter().zip(frames).enumerate() {
        let at_limit = frame
            .joints
            .iter()
            .zip(&chain.joints)
            .any(|(q, j)| (q - j.min).abs() < 1e-6 || (q - j.max).abs() < 1e-6);
        if frame.status != Status::OnTarget
            || at_limit
            || smallest_singular_value(chain, &frame.joints, goal) < SINGULAR
        {
            return None;
        }
        if i > 0 {
            let step = largest_change(&frames[i - 1].joints, &frame.joints);
            worst = worst.max(step / goal_step(chain, &goals[i - 1], goal));
        }
    }
    Some(worst)
}

#[test]
fn tracking_is_continuous_on_reachable_lines() {
    let mut rng = Rng(7);
    for (name, chain, kind) in chains() {
        let mut ratios = Vec::new();
        for line in short_lines(&chain, kind, 40, &mut rng) {
            let goals = line.goals();
            let frames = follow(&chain, &goals, &line.start);
            if let Some(ratio) = continuity(&chain, &goals, &frames) {
                ratios.push(ratio);
            }
        }
        let worst = ratios.iter().cloned().fold(0.0, f64::max);
        eprintln!(
            "{name}: {} of 40 lines qualify; largest joint step per weighted goal step {worst:.2} rad/m",
            ratios.len()
        );
        assert!(ratios.len() >= 15, "{name}: too few lines qualify");
        assert!(
            worst <= CONTINUITY,
            "{name}: a frame moved {worst:.2} rad per metre of goal step"
        );
    }
}

#[test]
fn the_restarting_blend_breaks_the_bound_on_the_same_lines() {
    // The same lines, solved as playback solves them today: `ik_blend` at
    // full blend from the chain's defaults on every frame.
    let mut rng = Rng(7);
    let mut broken = Vec::new();
    for (name, chain, kind) in chains() {
        let defaults = chain.defaults();
        let mut worst: f64 = 0.0;
        for line in short_lines(&chain, kind, 40, &mut rng) {
            let goals = line.goals();
            let frames = follow(&chain, &goals, &line.start);
            if continuity(&chain, &goals, &frames).is_none() {
                continue;
            }
            let mut previous: Option<Vec<f64>> = None;
            for (i, goal) in goals.iter().enumerate() {
                let tip = match goal {
                    Goal::Position(p) => {
                        Isometry3::from_parts(Translation3::from(*p), UnitQuaternion::identity())
                    }
                    Goal::Pose(p) => *p,
                    _ => unreachable!(),
                };
                let q = ik_blend(&chain, &kind, 1.0, &kind.of(&tip), &defaults).joints;
                if let Some(p) = &previous {
                    let ratio = largest_change(p, &q) / goal_step(&chain, &goals[i - 1], goal);
                    worst = worst.max(ratio);
                }
                previous = Some(q);
            }
            if worst > CONTINUITY {
                break;
            }
        }
        eprintln!("{name}: the restarting blend's largest ratio {worst:.1} rad/m");
        if worst > CONTINUITY {
            broken.push(name);
        }
    }
    // The leg has one solution near each pose and keeps the bound either
    // way; the arms jump between solutions.
    assert_eq!(broken, ["ur5", "long arm"]);
}

/// Lines that leave reach, cross a singular pose or run into a limit, each
/// with joints that meet its start.
fn hard_lines() -> Vec<(&'static str, Chain, Line)> {
    let mut lines = Vec::new();
    let mut rng = Rng(19);
    let seeded = |chain: &Chain, from: Goal, to: Goal| {
        let s = solve_near(chain, &from, &chain.defaults());
        s.reached.then_some(Line {
            start: s.joints,
            from,
            to,
        })
    };
    let down = UnitQuaternion::from_euler_angles(PI, 0.0, 0.0);
    let ur5 = ur5();
    let mut outward = 0;
    while outward < 4 {
        // Out from 0.5 m to 1.3 m from the shoulder along a random direction,
        // at the orientation of a random reachable pose.
        let tip = fk(&ur5, &random_joints(&ur5, &mut rng));
        let d = rng.direction();
        let at = |r: f64| {
            Goal::Pose(Isometry3::from_parts(
                Translation3::from(d * r + Vector3::new(0.0, 0.0, 0.089)),
                tip.rotation,
            ))
        };
        if let Some(line) = seeded(&ur5, at(0.5), at(1.3)) {
            lines.push(("ur5 out of reach", ur5.clone(), line));
            outward += 1;
        }
    }
    for offset in [0.0, 0.005] {
        // Across the shoulder's axis, where the base must turn half a turn.
        let at = |x: f64| {
            Goal::Pose(Isometry3::from_parts(
                Translation3::new(x, offset, 0.4),
                down,
            ))
        };
        let line = seeded(&ur5, at(-0.25), at(0.25)).expect("reachable");
        lines.push(("ur5 across the shoulder axis", ur5.clone(), line));
    }
    let leg = leg();
    let foot = |z: f64| Goal::Position(Vector3::new(0.05, 0.0, z));
    lines.push((
        "leg into the knee limit",
        leg.clone(),
        seeded(&leg, foot(-0.35), foot(-0.05)).expect("reachable"),
    ));
    lines.push((
        "leg out of reach",
        leg.clone(),
        seeded(&leg, foot(-0.35), foot(-0.7)).expect("reachable"),
    ));
    // Out from the tip at the defaults, a metre further along the
    // horizontal direction from the root, keeping the orientation.
    let arm = long_arm();
    let start = arm.defaults();
    let tip = fk(&arm, &start);
    let p = tip.translation.vector;
    let out = Vector3::new(p.x, p.y, 0.0).normalize();
    let to = Isometry3::from_parts(Translation3::from(p + out), tip.rotation);
    lines.push((
        "long arm out of reach",
        arm.clone(),
        Line {
            start,
            from: Goal::Pose(tip),
            to: Goal::Pose(to),
        },
    ));
    lines
}

#[test]
fn tracking_never_jumps_and_says_it_lags() {
    let cap = Options::default().max_step;
    for (name, chain, line) in hard_lines() {
        let frames = follow(&chain, &line.goals(), &line.start);
        let mut lagging = 0;
        let mut previous = &line.start;
        for frame in &frames {
            let step = largest_change(previous, &frame.joints);
            assert!(step <= cap + 1e-12, "{name}: a frame moved {step} rad");
            if step >= cap - 1e-9 {
                assert_eq!(frame.status, Status::Lagging, "{name}: a capped frame");
            }
            if frame.status == Status::Lagging {
                lagging += 1;
            }
            previous = &frame.joints;
        }
        let unmet = frames
            .iter()
            .filter(|f| f.status != Status::OnTarget)
            .count();
        eprintln!("{name}: {unmet} frames off target, {lagging} lagging");
        assert!(lagging > 0, "{name}: no frame reported lagging");
    }
}

#[test]
fn tracking_runs_no_restart_search() {
    let lines = hard_lines();
    let mut rng = Rng(7);
    SEARCHES.with(|s| s.set(0));
    for (_, chain, line) in &lines {
        follow(chain, &line.goals(), &line.start);
    }
    for (_, chain, kind) in chains() {
        for line in short_lines(&chain, kind, 5, &mut rng) {
            follow(&chain, &line.goals(), &line.start);
            let path = super::line(&line.from, &line.to).unwrap();
            let mut c = Continuation::new(&chain, path, &line.start, Options::default());
            c.at(&chain, 1.0);
        }
    }
    assert_eq!(SEARCHES.with(|s| s.get()), 0);
    // The count does see a search: the fresh solve runs one.
    let (_, chain, line) = &lines[0];
    solve_near(chain, &line.to, &line.start);
    assert!(SEARCHES.with(|s| s.get()) > 0);
}

#[test]
fn continuation_does_not_depend_on_the_sampling_rate() {
    let mut rng = Rng(23);
    for (name, chain, kind) in chains() {
        let start = random_joints(&chain, &mut rng);
        let tip = fk(&chain, &start);
        let end = Isometry3::from_parts(
            Translation3::from(tip.translation.vector + rng.direction() * 0.2),
            UnitQuaternion::from_scaled_axis(rng.direction() * 0.6) * tip.rotation,
        );
        let (from, to) = (goal_of(kind, &tip), goal_of(kind, &end));
        let sampled = |rate: usize| {
            let mut c = Continuation::new(
                &chain,
                line(&from, &to).unwrap(),
                &start,
                Options::default(),
            );
            (0..=rate)
                .map(|k| c.at(&chain, k as f64 / rate as f64).joints)
                .collect::<Vec<_>>()
        };
        let (a, b, c) = (sampled(30), sampled(60), sampled(120));
        for k in 0..=30 {
            assert!(
                largest_change(&a[k], &b[2 * k]) <= 1e-12,
                "{name}: 30 and 60 at {k}/30"
            );
            assert!(
                largest_change(&a[k], &c[4 * k]) <= 1e-12,
                "{name}: 30 and 120 at {k}/30"
            );
        }
        // Seeking, forward from nothing or back from later, lands on the
        // same joints.
        let mut seek = Continuation::new(
            &chain,
            line(&from, &to).unwrap(),
            &start,
            Options::default(),
        );
        assert!(
            largest_change(&seek.at(&chain, 0.7).joints, &b[42]) <= 1e-9,
            "{name}: seek forward"
        );
        seek.at(&chain, 0.9);
        assert!(
            largest_change(&seek.at(&chain, 0.3).joints, &b[18]) <= 1e-9,
            "{name}: seek back"
        );
    }
}

#[test]
fn tracking_reaches_what_is_reachable_from_nearby() {
    let mut rng = Rng(31);
    for (name, chain, kind) in chains() {
        let mut missed = Vec::new();
        for _ in 0..100 {
            let answer = random_joints(&chain, &mut rng);
            let goal = goal_of(kind, &fk(&chain, &answer));
            let start: Vec<f64> = answer.iter().map(|q| q + rng.range(-0.05, 0.05)).collect();
            let t = track(&chain, &goal, &start, &Options::default());
            if t.status != Status::OnTarget {
                missed.push((t.position_error, t.rotation_error, t.iterations));
            }
        }
        assert!(missed.is_empty(), "{name}: missed {missed:?}");
    }
}

#[test]
fn tracking_is_deterministic_and_holds_held_joints() {
    let arm = long_arm().holding(&["lift".into()]);
    let mut rng = Rng(5);
    let start = random_joints(&arm, &mut rng);
    let tip = fk(&arm, &random_joints(&arm, &mut rng));
    let goal = Goal::Pose(tip);
    let first = track(&arm, &goal, &start, &Options::default());
    assert_eq!(first, track(&arm, &goal, &start, &Options::default()));
    assert_eq!(first.joints[0], start[0]);
}

/// Two links in a plane, 0.5 m and 0.4 m, turning about z.
fn planar() -> Chain {
    chain(
        vec![dof("shoulder", -PI, PI, 0.0), dof("elbow", -PI, PI, 0.0)],
        vec![
            revolute(0, Z),
            fixed([0.5, 0.0, 0.0], 0.0),
            revolute(1, Z),
            fixed([0.4, 0.0, 0.0], 0.0),
        ],
    )
}

#[test]
fn a_fresh_solve_returns_the_solution_nearest_the_reference() {
    let arm = planar();
    let (x, y) = (0.6, 0.3);
    let goal = Goal::Position(Vector3::new(x, y, 0.0));
    // The two solutions: elbow one way, then the other.
    let cos = (x * x + y * y - 0.25 - 0.16) / (2.0 * 0.5 * 0.4);
    let branches: Vec<[f64; 2]> = [cos.acos(), -cos.acos()]
        .iter()
        .map(|&e| [y.atan2(x) - (0.4 * e.sin()).atan2(0.5 + 0.4 * e.cos()), e])
        .collect();
    let distance = |a: &[f64], b: &[f64; 2]| (a[0] - b[0]).hypot(a[1] - b[1]);
    let mut seen = [false; 2];
    let mut rng = Rng(3);
    for _ in 0..40 {
        let reference = [rng.range(-PI, PI), rng.range(-PI, PI)];
        let s = solve_near(&arm, &goal, &reference);
        assert!(s.reached);
        let nearest = if distance(&reference, &branches[0]) <= distance(&reference, &branches[1]) {
            0
        } else {
            1
        };
        seen[nearest] = true;
        assert!(
            distance(&s.joints, &branches[nearest]) < 1e-4,
            "from {reference:?}: {:?}, not {:?}",
            s.joints,
            branches[nearest]
        );
    }
    assert_eq!(seen, [true, true], "both solutions were nearest somewhere");
}

/// A point in the plane drawn toward a target and kept within the unit
/// disc by a margin.
struct Disc {
    target: [f64; 2],
}

impl Problem for Disc {
    fn variables(&self) -> usize {
        2
    }

    fn bounds(&self, _: usize) -> (f64, f64) {
        (-10.0, 10.0)
    }

    fn residual(&self, x: &[f64]) -> DVector<f64> {
        DVector::from_column_slice(&[x[0] - self.target[0], x[1] - self.target[1]])
    }

    fn linearize(&self, x: &[f64]) -> (DVector<f64>, DMatrix<f64>) {
        (self.residual(x), DMatrix::identity(2, 2))
    }

    fn converged(&self, x: &[f64]) -> bool {
        self.residual(x).norm() < 1e-9
    }

    fn margins(&self, x: &[f64]) -> Option<Margins> {
        Some((
            DVector::from_element(1, 1.0 - x[0] * x[0] - x[1] * x[1]),
            DMatrix::from_row_slice(1, 2, &[-2.0 * x[0], -2.0 * x[1]]),
        ))
    }
}

#[test]
fn the_core_slides_along_a_margin_without_crossing_it() {
    let disc = Disc { target: [2.0, 0.5] };
    let options = Options::default();
    let mut x = vec![0.0, 0.9];
    for _ in 0..60 {
        let (next, status, _) = step(&disc, &x, &options);
        assert!(largest_change(&x, &next) <= options.max_step + 1e-12);
        assert!(1.0 - next[0] * next[0] - next[1] * next[1] >= 0.0);
        assert_ne!(status, Status::OnTarget);
        x = next;
    }
    let closest = Vector3::new(2.0, 0.5, 0.0).normalize();
    assert!(
        (x[0] - closest.x).abs() < 1e-3 && (x[1] - closest.y).abs() < 1e-3,
        "{x:?}"
    );
}

/// Native time per tracking call on each chain, in reach and out of reach.
/// Wall time on a shared machine is noise; this is a guide, run on demand:
/// `cargo test --release -p arora-kinematics-module tracking_timing -- --ignored --nocapture`.
#[test]
#[ignore]
fn tracking_timing() {
    use std::time::Instant;
    let summary = |name: &str, case: &str, mut us: Vec<f64>, budget: f64| {
        us.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let mean = us.iter().sum::<f64>() / us.len() as f64;
        let p95 = us[(us.len() - 1) * 95 / 100];
        let worst = us[us.len() - 1];
        eprintln!(
            "{name} {case}: {} calls, mean {mean:.1} µs, 95th percentile {p95:.1} µs, worst {worst:.1} µs (budget {budget} µs)",
            us.len()
        );
        assert!(mean <= budget, "{name} {case}: mean {mean:.1} µs");
    };
    let timed = |chain: &Chain, goals: &[Goal], start: &[f64], us: &mut Vec<f64>| {
        let mut previous = start.to_vec();
        for goal in goals {
            let t0 = Instant::now();
            let t = track(chain, goal, &previous, &Options::default());
            us.push(t0.elapsed().as_secs_f64() * 1e6);
            previous = t.joints;
        }
    };
    let mut rng = Rng(7);
    for (name, chain, kind) in chains() {
        let mut us = Vec::new();
        for line in short_lines(&chain, kind, 40, &mut rng) {
            timed(&chain, &line.goals(), &line.start, &mut us);
        }
        summary(name, "in reach", us, 150.0);
    }
    for (name, chain, line) in hard_lines() {
        let mut us = Vec::new();
        timed(&chain, &line.goals(), &line.start, &mut us);
        summary(name, "", us, 500.0);
    }
}
