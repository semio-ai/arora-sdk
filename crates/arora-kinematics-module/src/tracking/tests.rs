//! Continuity, rate independence and reach of the tracking solve, on chains
//! defined here: a six-revolute arm,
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

/// Six revolute joints with Denavit–Hartenberg
/// parameters (each joint turns about z, then `d` along z, `a` along x and
/// `alpha` about x), limited to ±π.
fn six_joint_arm() -> Chain {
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
        ("six_joint_arm", six_joint_arm(), Target::Pose),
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
/// `start`; every answer is checked to lie within the joint limits.
fn follow(chain: &Chain, goals: &[Goal], start: &[f64]) -> Vec<Tracked> {
    let mut previous = start.to_vec();
    goals
        .iter()
        .map(|goal| {
            let t = track(chain, goal, &previous, &Options::default());
            assert_within_limits(chain, &t.joints);
            previous = t.joints.clone();
            t
        })
        .collect()
}

fn assert_within_limits(chain: &Chain, joints: &[f64]) {
    for (q, j) in joints.iter().zip(&chain.joints) {
        assert!(
            *q >= j.min && *q <= j.max,
            "{} at {q} outside [{}, {}]",
            j.name,
            j.min,
            j.max
        );
    }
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

/// The most a frame's joint step may differ from the least-squares step
/// `J⁺ Δgoal`, as a fraction of that step's size.
const LEAST_SQUARES: f64 = 0.15;

/// The continuity constant pinned for lines that stay reachable and away
/// from singular poses and limits: no joint moves more than this many
/// radians per metre of weighted goal step in one frame. The filters nearly
/// imply it (a smallest singular value of 0.03 allows about 33 rad/m to
/// follow the line exactly), so it catches jumps between solutions, not a
/// poor way of following the line; [`follows_least_squares`] checks that.
const CONTINUITY: f64 = 30.0;

/// Whether each frame's joint step stays close to the least-squares step
/// that follows the goal's move, `J⁺ Δgoal` (in the solve's own joint
/// units, where a prismatic joint's cap counts as a revolute one's), on
/// frames on target, away from singular poses and where that step stays
/// within the limits: the largest relative difference found.
fn follows_least_squares(chain: &Chain, goals: &[Goal], frames: &[Tracked]) -> f64 {
    let options = Options::default();
    let unit: Vec<f64> = (0..chain.dof())
        .map(|i| match kinematics::dof_kind(chain, i) {
            JointKind::Revolute => 1.0,
            JointKind::Prismatic => options.max_slide / options.max_step,
        })
        .collect();
    let mut worst: f64 = 0.0;
    for i in 1..frames.len() {
        let (before, after) = (&frames[i - 1], &frames[i]);
        if before.status != Status::OnTarget
            || after.status != Status::OnTarget
            || smallest_singular_value(chain, &before.joints, &goals[i]) < SINGULAR
        {
            continue;
        }
        let was = match goals[i - 1] {
            Goal::Pose(p) => p,
            Goal::Position(p) => {
                Isometry3::from_parts(Translation3::from(p), UnitQuaternion::identity())
            }
            _ => continue,
        };
        let moved = kinematics::error(chain, &was, &goals[i]);
        let (_, mut j) = kinematics::jacobian(chain, &before.joints, &goals[i]);
        for (k, mut column) in j.column_iter_mut().enumerate() {
            column *= unit[k];
        }
        let scaled = j.pseudo_inverse(1e-12).unwrap() * moved;
        let expected =
            DVector::from_iterator(chain.dof(), (0..chain.dof()).map(|k| scaled[k] * unit[k]));
        let step = DVector::from_iterator(
            chain.dof(),
            (0..chain.dof()).map(|k| after.joints[k] - before.joints[k]),
        );
        // Where the least-squares step would cross a limit, the tracker
        // rightly holds that joint and moves the others instead.
        let crosses = (0..chain.dof()).any(|k| {
            let q = before.joints[k] + expected[k];
            q <= chain.joints[k].min || q >= chain.joints[k].max
        });
        if expected.norm() > 1e-9 && !crosses {
            worst = worst.max((step - &expected).norm() / expected.norm());
        }
    }
    worst
}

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
        let mut least_squares: f64 = 0.0;
        for line in short_lines(&chain, kind, 40, &mut rng) {
            let goals = line.goals();
            let frames = follow(&chain, &goals, &line.start);
            if let Some(ratio) = continuity(&chain, &goals, &frames) {
                ratios.push(ratio);
            }
            least_squares = least_squares.max(follows_least_squares(&chain, &goals, &frames));
        }
        eprintln!("{name}: largest relative difference from J⁺Δgoal {least_squares:.3}");
        assert!(
            least_squares <= LEAST_SQUARES,
            "{name}: a frame's step differs from J⁺Δgoal by {least_squares:.3} of it"
        );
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
    assert_eq!(broken, ["six_joint_arm", "long arm"]);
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
    let six_joint_arm = six_joint_arm();
    let mut outward = 0;
    while outward < 4 {
        // Out from 0.5 m to 1.3 m from the shoulder along a random direction,
        // at the orientation of a random reachable pose.
        let tip = fk(&six_joint_arm, &random_joints(&six_joint_arm, &mut rng));
        let d = rng.direction();
        let at = |r: f64| {
            Goal::Pose(Isometry3::from_parts(
                Translation3::from(d * r + Vector3::new(0.0, 0.0, 0.089)),
                tip.rotation,
            ))
        };
        if let Some(line) = seeded(&six_joint_arm, at(0.5), at(1.3)) {
            lines.push(("six_joint_arm out of reach", six_joint_arm.clone(), line));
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
        let line = seeded(&six_joint_arm, at(-0.25), at(0.25)).expect("reachable");
        lines.push((
            "six_joint_arm across the shoulder axis",
            six_joint_arm.clone(),
            line,
        ));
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
                assert_eq!(
                    frame.status,
                    Status::Lagging,
                    "{name}: a capped frame {frame:?} from {previous:?}"
                );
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
            let mut c = Continuation::new(&chain, path, &line.start, Options::default()).unwrap();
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
            )
            .unwrap();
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
        )
        .unwrap();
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
            // Within half a call's cap of the answer: 0.05 rad, or 5 mm of slide.
            let start: Vec<f64> = (0..chain.dof())
                .map(|i| {
                    let near = match kinematics::dof_kind(&chain, i) {
                        JointKind::Revolute => 0.05,
                        JointKind::Prismatic => 0.005,
                    };
                    answer[i] + rng.range(-near, near)
                })
                .collect();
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

#[test]
fn a_stalled_serial_search_prefers_an_alternate_within_declared_limits() {
    struct PositiveElbow;

    impl MarginSource<[f64]> for PositiveElbow {
        fn values(&self, joints: &[f64]) -> DVector<f64> {
            DVector::from_element(1, joints[1])
        }
    }

    let arm = planar();
    let goal = Goal::Position(Vector3::new(0.6, 0.3, 0.0));
    let reference = [0.9, -1.5];
    let nearest = solve_near(&arm, &goal, &reference);
    assert!(nearest.reached);
    assert!(nearest.joints[1] < 0.0);
    let problem = SerialProblem::new(&arm, &goal, &reference).with_margins(&PositiveElbow);
    let allowed = problem.search(&reference).unwrap();
    assert!(problem.converged(&allowed));
    assert!(problem.is_valid(&allowed));
    assert!(allowed[1] > 0.0);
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

    fn cap(&self, _: usize, options: &Options) -> f64 {
        options.max_step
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

    fn margins(&self, x: &[f64]) -> DVector<f64> {
        DVector::from_column_slice(&[1.0 - x[0] * x[0] - x[1] * x[1]])
    }

    fn margin_gradients(&self, x: &[f64], rows: &[usize]) -> DMatrix<f64> {
        DMatrix::from_row_slice(rows.len(), 2, &[-2.0 * x[0], -2.0 * x[1]])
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

#[test]
fn tracking_releases_a_margin_that_does_not_bind_the_projected_step() {
    struct Wedge;

    impl Problem for Wedge {
        fn variables(&self) -> usize {
            2
        }

        fn bounds(&self, _: usize) -> (f64, f64) {
            (f64::NEG_INFINITY, f64::INFINITY)
        }

        fn cap(&self, _: usize, options: &Options) -> f64 {
            options.max_step
        }

        fn residual(&self, x: &[f64]) -> DVector<f64> {
            DVector::from_column_slice(&[x[0] + 1.0, x[1] + 2.0])
        }

        fn linearize(&self, x: &[f64]) -> (DVector<f64>, DMatrix<f64>) {
            (self.residual(x), DMatrix::identity(2, 2))
        }

        fn converged(&self, x: &[f64]) -> bool {
            self.residual(x).norm() < 1e-9
        }

        fn margins(&self, x: &[f64]) -> DVector<f64> {
            DVector::from_column_slice(&[4.0 * x[0], x[0] + x[1]])
        }
    }

    // The first row has the largest raw violation, but the nearest point
    // on the second row alone satisfies it strictly.
    let options = Options {
        max_step: 1.0,
        iterations: 1,
        ..Options::default()
    };
    let result = track_problem(&Wedge, &[0.0, 0.0], &options, &mut Stall::default()).unwrap();
    assert_eq!(result.status, TrackStatus::Lagging);
    assert!(Wedge.is_valid(&result.variables));
    assert!((result.variables[0] - 0.5).abs() < 1e-5, "{result:?}");
    assert!((result.variables[1] + 0.5).abs() < 1e-5, "{result:?}");
}

/// The tip's weighted error at `joints`, squared: what the solve lowers.
fn weighted_error(chain: &Chain, goal: &Goal, joints: &[f64]) -> f64 {
    kinematics::error(chain, &fk(chain, joints), goal).norm_squared()
}

/// Calls of [`track`] toward a goal that stays put, each from the last.
fn settle(chain: &Chain, goal: &Goal, start: &[f64], calls: usize) -> Vec<Tracked> {
    let mut previous = start.to_vec();
    (0..calls)
        .map(|_| {
            let t = track(chain, goal, &previous, &Options::default());
            assert_within_limits(chain, &t.joints);
            previous = t.joints.clone();
            t
        })
        .collect()
}

#[test]
fn tracking_leaves_a_stretched_singular_start() {
    // Fully stretched, the error's gradient over the joints is exactly zero
    // for a goal straight inward; a nearby solution exists.
    let arm = planar();
    let goal = Goal::Position(Vector3::new(0.899, 0.0, 0.0));
    let calls = settle(&arm, &goal, &[0.0, 0.0], 10);
    assert!(
        calls.iter().all(|t| t.status != Status::NoProgress),
        "{calls:?}"
    );
    assert_eq!(calls.last().unwrap().status, Status::OnTarget);
}

#[test]
fn tracking_reaches_a_goal_beside_a_singular_pose() {
    // The arm at its zero pose is stretched out; a goal 1 cm inward at the
    // same orientation has a solution about 0.26 rad away.
    let arm = six_joint_arm();
    let zero = vec![0.0; 6];
    let tip = fk(&arm, &zero);
    let p = tip.translation.vector;
    let inward = -Vector3::new(p.x, p.y, 0.0).normalize() * 0.01;
    let goal = Goal::Pose(Isometry3::from_parts(
        Translation3::from(p + inward),
        tip.rotation,
    ));
    let calls = settle(&arm, &goal, &zero, 6);
    let first_on = calls.iter().position(|t| t.status == Status::OnTarget);
    assert!(first_on.is_some_and(|k| k <= 4), "{calls:?}");
    for t in &calls[..first_on.unwrap()] {
        assert_eq!(t.status, Status::Lagging, "{t:?}");
    }
}

#[test]
fn no_progress_means_out_of_reach_or_pinned() {
    // Out of reach and static: the chain settles at the closest pose, then
    // holds it exactly and says it makes no progress.
    let arm = long_arm();
    let start = arm.defaults();
    let tip = fk(&arm, &start);
    let far = Goal::Pose(Isometry3::from_parts(
        Translation3::new(2.0, 0.5, 0.6),
        tip.rotation,
    ));
    let calls = settle(&arm, &far, &start, 120);
    let held = &calls[100..];
    assert!(
        held.iter().all(|t| t.status == Status::NoProgress),
        "{:?}",
        held[0]
    );
    assert!(
        held.iter().all(|t| t.joints == held[0].joints),
        "the posture drifts"
    );
    // Pinned by a limit: the leg's toe asked above what the knee allows.
    let leg = leg();
    let up = Goal::Position(Vector3::new(0.05, 0.0, -0.05));
    let start = solve_near(
        &leg,
        &Goal::Position(Vector3::new(0.05, 0.0, -0.35)),
        &leg.defaults(),
    )
    .joints;
    let calls = settle(&leg, &up, &start, 60);
    assert_eq!(calls.last().unwrap().status, Status::NoProgress);
    // Lagging only while the error falls.
    for pair in calls.windows(2) {
        if pair[1].status == Status::Lagging {
            let e = |t: &Tracked| t.position_error;
            assert!(e(&pair[1]) < e(&pair[0]), "{pair:?}");
        }
    }
}

#[test]
fn a_redundant_arm_holds_its_posture_on_a_static_goal() {
    // Reached, then left alone: no drift between calls.
    let arm = long_arm();
    let mut rng = Rng(41);
    let answer = random_joints(&arm, &mut rng);
    let goal = Goal::Pose(fk(&arm, &answer));
    let start: Vec<f64> = answer.iter().map(|q| q + 0.002).collect();
    let calls = settle(&arm, &goal, &start, 40);
    let settled = calls
        .iter()
        .position(|t| t.status == Status::OnTarget)
        .unwrap();
    assert!(calls[settled..]
        .iter()
        .all(|t| t.joints == calls[settled].joints));
    // Nudged back and forth around it, it returns to where it was.
    let nudge = |dx: f64| {
        let mut p = fk(&arm, &answer);
        p.translation.vector.x += dx;
        Goal::Pose(p)
    };
    let mut q = calls[settled].joints.clone();
    for k in 0..40 {
        let g = nudge(if k % 2 == 0 { 0.004 } else { -0.004 });
        q = track(&arm, &g, &q, &Options::default()).joints;
    }
    let back = settle(&arm, &goal, &q, 5).pop().unwrap();
    assert!(
        largest_change(&back.joints, &calls[settled].joints) < 0.01,
        "{:?}",
        back.joints
    );
}

#[test]
fn a_chain_at_a_limit_slides_along_it() {
    // The elbow may bend at most 0.5 rad; the goal wants more. The shoulder
    // still turns the tip as near the goal as the bent elbow allows.
    let mut arm = planar();
    arm.joints[1].min = 0.0;
    arm.joints[1].max = 0.5;
    let reach = (0.5f64 + 0.4 * 0.5f64.cos()).hypot(0.4 * 0.5f64.sin());
    let goal = Goal::Position(Vector3::new(0.0, 0.6, 0.0));
    let calls = settle(&arm, &goal, &[1.0, 0.4], 30);
    let last = calls.last().unwrap();
    assert_eq!(last.joints[1], 0.5);
    assert!(
        (last.position_error - (reach - 0.6)).abs() < 1e-6,
        "{last:?}"
    );
    assert_eq!(last.status, Status::NoProgress);
    // Every call that moves reduces the error, at the limit as before it.
    for pair in calls.windows(2) {
        if pair[1].joints != pair[0].joints {
            assert!(pair[1].position_error < pair[0].position_error, "{pair:?}");
        }
    }
    let settled = calls
        .iter()
        .position(|t| t.status == Status::NoProgress)
        .unwrap();
    assert!(settled <= 8, "slides slowly: {settled} calls");
}

#[test]
fn a_far_catch_up_descends_without_wandering() {
    // Half a turn round the base, nearly: a long catch-up, a cap at a time.
    // Every call lowers the error, no call moves a joint past its cap, the
    // chain arrives, and its path in joint space is at most 2.2 times the
    // straight distance (a descent bends the arm out and back on the way).
    let arm = six_joint_arm();
    let home = vec![0.0, -1.2, 1.4, -0.2, 1.57, 0.0];
    let tip = fk(&arm, &home);
    let turn = UnitQuaternion::from_axis_angle(&Vector3::z_axis(), 3.0);
    let goal = Goal::Pose(Isometry3::from_parts(
        Translation3::from(turn * tip.translation.vector),
        turn * tip.rotation,
    ));
    let calls = settle(&arm, &goal, &home, 80);
    let arrived = calls.iter().position(|t| t.status == Status::OnTarget);
    assert!(arrived.is_some_and(|k| k <= 45), "arrived at {arrived:?}");
    let mut joints = vec![home.clone()];
    joints.extend(calls.iter().map(|t| t.joints.clone()));
    let distance = |a: &[f64], b: &[f64]| -> f64 {
        a.iter()
            .zip(b)
            .map(|(x, y)| (x - y) * (x - y))
            .sum::<f64>()
            .sqrt()
    };
    let mut error = weighted_error(&arm, &goal, &home);
    for pair in joints.windows(2) {
        assert!(largest_change(&pair[0], &pair[1]) <= 0.1 + 1e-12);
        let next = weighted_error(&arm, &goal, &pair[1]);
        assert!(next <= error, "the error rose from {error} to {next}");
        error = next;
    }
    let path: f64 = joints.windows(2).map(|w| distance(&w[0], &w[1])).sum();
    let straight = distance(joints.last().unwrap(), &home);
    assert!(path <= 2.2 * straight, "path {path} for {straight}");
}

#[test]
fn a_prismatic_joint_has_its_own_cap() {
    let arm = long_arm();
    let start = arm.defaults();
    let mut target = arm.defaults();
    target[0] = 0.0;
    target[3] = 0.4;
    let goal = Goal::Pose(fk(&arm, &target));
    let options = Options::default();
    let mut previous = start.clone();
    for t in settle(&arm, &goal, &start, 40) {
        assert!((t.joints[0] - previous[0]).abs() <= options.max_slide + 1e-12);
        for (k, was) in previous.iter().enumerate().skip(1) {
            assert!((t.joints[k] - was).abs() <= options.max_step + 1e-12);
        }
        previous = t.joints;
    }
}

#[test]
fn out_of_range_options_take_their_defaults() {
    let arm = six_joint_arm();
    let goal = Goal::Pose(fk(&arm, &[0.3, -1.0, 1.2, 0.1, 1.4, 0.2]));
    let start = [0.0, -1.2, 1.4, -0.2, 1.57, 0.0];
    let wild = Options {
        max_step: -1.0,
        max_slide: f64::NAN,
        iterations: 20,
        position_spacing: 0.0,
        rotation_spacing: f64::NEG_INFINITY,
        catch_up_points: 0,
        max_points: 0,
    };
    assert_eq!(
        track(&arm, &goal, &start, &wild),
        track(&arm, &goal, &start, &Options::default())
    );
    let none = Options {
        iterations: 0,
        ..Options::default()
    };
    assert_eq!(track(&arm, &goal, &start, &none).joints, start);
    let path = line(&Goal::Pose(fk(&arm, &start)), &goal).unwrap();
    let mut c = Continuation::new(&arm, path, &start, wild).unwrap();
    c.at(&arm, 0.5);
}

#[test]
fn the_grid_keeps_every_step_within_the_spacing() {
    let arm = leg();
    let path = |s: f64| Goal::Position(Vector3::new(0.3 + 0.5 * s * s * s, 0.2, 0.0));
    // The coarse grid, and the fine one within it.
    let options = ten_seconds();
    let c = Continuation::new(&arm, path, &arm.defaults(), options).unwrap();
    assert!(c.split > 1);
    for n in [c.points(), c.points() * c.split] {
        let mut longest: f64 = 0.0;
        for k in 1..=n {
            let (p, _) =
                goal_distance(&path((k - 1) as f64 / n as f64), &path(k as f64 / n as f64));
            longest = longest.max(p);
        }
        assert!(
            longest <= options.position_spacing,
            "{longest} over {n} points"
        );
    }
}

#[test]
fn goals_that_are_not_finite_move_nothing() {
    let arm = leg();
    let start = arm.defaults();
    let from = fk(&arm, &start).translation.vector;
    let to = from + Vector3::new(0.0, 0.0, 0.5);
    // A grid sample that is not finite refuses the path.
    let holed = move |s: f64| {
        Goal::Position(if s == 0.5 {
            Vector3::repeat(f64::NAN)
        } else {
            from.lerp(&to, s)
        })
    };
    assert!(Continuation::new(&arm, holed, &start, Options::default()).is_none());
    // One the grid misses stops the joints where they are.
    let at = 0.123_456;
    let pitted = move |s: f64| {
        Goal::Position(if s == at {
            Vector3::repeat(f64::NAN)
        } else {
            from.lerp(&to, s)
        })
    };
    let mut c = Continuation::new(&arm, pitted, &start, Options::default()).unwrap();
    let before = c.at(&arm, (at * c.points() as f64).floor() / c.points() as f64);
    let there = c.at(&arm, at);
    assert_eq!(there.joints, before.joints);
    assert_eq!(there.status, Status::NoProgress);
    let t = track(
        &arm,
        &Goal::Position(Vector3::new(f64::NAN, 0.0, 0.0)),
        &start,
        &Options::default(),
    );
    assert_eq!((t.joints, t.status), (start, Status::NoProgress));
}

#[test]
fn seeking_back_starts_from_a_checkpoint_and_agrees_with_a_fresh_walk() {
    let arm = leg();
    let start = arm.defaults();
    let from = fk(&arm, &start).translation.vector;
    let to = from + Vector3::new(2.0, 0.5, 0.3);
    let path = || line(&Goal::Position(from), &Goal::Position(to)).unwrap();
    let mut walked = Continuation::new(&arm, path(), &start, Options::default()).unwrap();
    assert!(walked.points() > 2 * CHECKPOINT);
    walked.at(&arm, 1.0);
    assert_eq!(walked.checkpoints.len(), walked.points() / CHECKPOINT + 1);
    for s in [0.8, 0.1, 0.55] {
        let back = walked.at(&arm, s);
        let mut fresh = Continuation::new(&arm, path(), &start, Options::default()).unwrap();
        assert_eq!(back, fresh.at(&arm, s));
    }
    // A seek back walks again from the checkpoint at or before it: at most
    // a checkpoint's spacing of grid points, plus the step off the grid.
    let walks = std::cell::Cell::new(0usize);
    let counted = |s: f64| {
        walks.set(walks.get() + 1);
        path()(s)
    };
    let mut c = Continuation::new(&arm, counted, &start, Options::default()).unwrap();
    c.at(&arm, 1.0);
    walks.set(0);
    c.at(&arm, 0.7);
    assert!(0.7 * c.points() as f64 > 2.0 * CHECKPOINT as f64);
    assert!(walks.get() <= CHECKPOINT + 1, "{} goals", walks.get());
}

#[test]
fn a_fresh_solve_measures_free_joints_by_the_shorter_way_round() {
    // A joint that turns without limits: 0.1 and 0.1 + 2π are one pose.
    let arm = chain(
        vec![dof("spin", f64::NEG_INFINITY, f64::INFINITY, 0.0)],
        vec![revolute(0, Z), fixed([1.0, 0.0, 0.0], 0.0)],
    );
    let goal = Goal::Position(Vector3::new(0.1f64.cos(), 0.1f64.sin(), 0.0));
    let turn = 2.0 * PI;
    let s = solve_near(&arm, &goal, &[turn + 0.05]);
    assert!(s.reached);
    assert!((s.joints[0] - (turn + 0.1)).abs() < 1e-4, "{:?}", s.joints);
    let s = solve_near(&arm, &goal, &[-turn - 0.3]);
    assert!((s.joints[0] - (0.1 - turn)).abs() < 1e-4, "{:?}", s.joints);
}

/// The plane's lens where two unit discs, centred half a metre either side
/// of the origin, overlap.
struct Lens {
    target: [f64; 2],
}

impl Problem for Lens {
    fn variables(&self) -> usize {
        2
    }

    fn bounds(&self, _: usize) -> (f64, f64) {
        (-10.0, 10.0)
    }

    fn cap(&self, _: usize, options: &Options) -> f64 {
        options.max_step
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

    fn margins(&self, x: &[f64]) -> DVector<f64> {
        let (a, b) = (x[0] + 0.5, x[0] - 0.5);
        DVector::from_column_slice(&[1.0 - a * a - x[1] * x[1], 1.0 - b * b - x[1] * x[1]])
    }

    fn margin_gradients(&self, x: &[f64], rows: &[usize]) -> DMatrix<f64> {
        let (a, b) = (x[0] + 0.5, x[0] - 0.5);
        DMatrix::from_fn(rows.len(), 2, |r, c| {
            let center = if rows[r] == 0 { a } else { b };
            [-2.0 * center, -2.0 * x[1]][c]
        })
    }
}

#[test]
fn the_core_keeps_two_margins_at_once() {
    // Drawn straight up and a little right from inside the lens: it slides
    // along one disc's edge into the lens's upper corner, where both
    // margins hold it.
    let lens = Lens { target: [0.3, 2.0] };
    let options = Options::default();
    let mut x = vec![0.1, -0.2];
    for _ in 0..40 {
        let (next, _, _) = step(&lens, &x, &options);
        assert!(largest_change(&x, &next) <= options.max_step + 1e-12);
        let m = lens.margins(&next);
        assert!(m.iter().all(|v| *v >= 0.0), "{next:?}");
        x = next;
    }
    let corner = [0.0, 0.75f64.sqrt()];
    assert!(largest_change(&x, &corner) < 1e-4, "{x:?}");
    assert_eq!(step(&lens, &x, &options).1, Status::NoProgress);
}

#[test]
fn tracking_handles_direction_goals_and_tiny_chains() {
    // A look-at: the arm's tool axis follows a point along a line.
    let arm = six_joint_arm();
    let home = vec![0.0, -1.2, 1.4, -0.2, 1.57, 0.0];
    let tip = fk(&arm, &home);
    let aim = Vector3::z();
    let ahead = tip.translation.vector + tip.rotation * aim * 0.5;
    let goals: Vec<Goal> = (0..=FRAMES)
        .map(|i| Goal::Direction {
            point: ahead + Vector3::new(0.0, 0.2, 0.0) * (i as f64 / FRAMES as f64),
            aim,
        })
        .collect();
    let frames = follow(&arm, &goals, &home);
    assert!(frames.iter().all(|t| t.status == Status::OnTarget));
    assert!(frames
        .windows(2)
        .all(|w| largest_change(&w[0].joints, &w[1].joints) < 0.02));
    // One joint: a link swung round its circle.
    let one = chain(
        vec![dof("swing", -PI, PI, 0.0)],
        vec![revolute(0, Z), fixed([0.3, 0.0, 0.0], 0.0)],
    );
    let goals: Vec<Goal> = (0..=FRAMES)
        .map(|i| {
            let a = 1.2 * i as f64 / FRAMES as f64;
            Goal::Position(Vector3::new(0.3 * a.cos(), 0.3 * a.sin(), 0.0))
        })
        .collect();
    let frames = follow(&one, &goals, &[0.0]);
    assert!(frames.iter().all(|t| t.status == Status::OnTarget));
    assert!((frames.last().unwrap().joints[0] - 1.2).abs() < 1e-4);
    // No joints: nothing moves, and the status says whether the fixed tip
    // meets the goal.
    let none = chain(Vec::new(), vec![fixed([0.3, 0.0, 0.0], 0.0)]);
    let here = track(
        &none,
        &Goal::Position(Vector3::new(0.3, 0.0, 0.0)),
        &[],
        &Options::default(),
    );
    assert_eq!((here.joints.len(), here.status), (0, Status::OnTarget));
    let away = track(
        &none,
        &Goal::Position(Vector3::new(0.0, 0.3, 0.0)),
        &[],
        &Options::default(),
    );
    assert_eq!(away.status, Status::NoProgress);
}

/// Whether a steepest-descent step, held at the limits and cut to the
/// per-call caps (or any halving of it), lowers the weighted error at
/// `joints` by the step's own progress fraction.
fn descent_lowers(chain: &Chain, goal: &Goal, joints: &[f64]) -> bool {
    let options = Options::default();
    let (tip, j) = kinematics::jacobian(chain, joints, goal);
    let e = kinematics::error(chain, &tip, goal);
    let here = e.norm_squared();
    let cap = |i: usize| match kinematics::dof_kind(chain, i) {
        JointKind::Revolute => options.max_step,
        JointKind::Prismatic => options.max_slide,
    };
    // Downhill: along Jᵀe, weighed by each joint's cap.
    let down = j.tr_mul(&e);
    let d: Vec<f64> = (0..chain.dof())
        .map(|i| {
            let lim = &chain.joints[i];
            let v = down[i] * cap(i) / options.max_step;
            if (joints[i] <= lim.min && v < 0.0) || (joints[i] >= lim.max && v > 0.0) {
                0.0
            } else {
                v
            }
        })
        .collect();
    let most = (0..d.len())
        .map(|i| d[i].abs() / cap(i))
        .fold(0.0, f64::max);
    if most == 0.0 {
        return false;
    }
    let mut length = 1.0 / most;
    for _ in 0..40 {
        let q: Vec<f64> = (0..d.len())
            .map(|i| (joints[i] + d[i] * length).clamp(chain.joints[i].min, chain.joints[i].max))
            .collect();
        if weighted_error(chain, goal, &q) <= here * (1.0 - 1e-9) {
            return true;
        }
        length *= 0.5;
    }
    false
}

/// Calls toward a static goal: the error never rises, and a call returns
/// no progress only where no capped steepest-descent step lowers the error.
fn assert_descends(chain: &Chain, goal: &Goal, calls: &[Tracked], start: &[f64]) {
    let mut error = weighted_error(chain, goal, start);
    let mut previous = start.to_vec();
    for t in calls {
        let next = weighted_error(chain, goal, &t.joints);
        assert!(next <= error, "the error rose from {error} to {next}");
        if t.status == Status::NoProgress {
            assert!(
                !descent_lowers(chain, goal, &previous),
                "no progress at {previous:?}, where steepest descent lowers the error"
            );
        }
        error = next;
        previous = t.joints.clone();
    }
}

#[test]
fn a_reachable_goal_in_another_basin_is_still_approached() {
    let arm = six_joint_arm();
    let start = [-0.352, -0.784, -0.506, -0.655, -2.044, -0.485];
    let goal = Goal::Pose(fk(&arm, &[0.682, -1.044, 2.089, -2.118, 1.854, -0.013]));
    let calls = settle(&arm, &goal, &start, 200);
    assert_descends(&arm, &goal, &calls, &start);
    assert_ne!(calls[0].status, Status::NoProgress);
    let last = calls.last().unwrap();
    assert!(last.status == Status::OnTarget || !descent_lowers(&arm, &goal, &last.joints));
}

#[test]
fn static_goals_from_far_starts_are_descended_to_the_end() {
    let mut rng = Rng(53);
    for (name, chain, kind) in chains() {
        let mut arrived = 0;
        for _ in 0..20 {
            let start = random_joints(&chain, &mut rng);
            let goal = goal_of(kind, &fk(&chain, &random_joints(&chain, &mut rng)));
            let calls = settle(&chain, &goal, &start, 150);
            assert_descends(&chain, &goal, &calls, &start);
            let last = calls.last().unwrap();
            if last.status == Status::OnTarget {
                arrived += 1;
            } else {
                assert!(
                    !descent_lowers(&chain, &goal, &last.joints),
                    "{name}: stopped at {last:?} where descent lowers the error"
                );
            }
        }
        eprintln!("{name}: {arrived} of 20 far static goals reached");
    }
}

#[test]
fn tracking_leaves_a_nearly_stretched_start() {
    let arm = planar();
    for (start, x) in [
        ([0.0, 1e-9], 0.899),
        ([0.0, -1e-9], 0.899),
        ([0.0, 1e-12], 0.5),
    ] {
        let goal = Goal::Position(Vector3::new(x, 0.0, 0.0));
        let calls = settle(&arm, &goal, &start, 30);
        assert_eq!(
            calls.last().unwrap().status,
            Status::OnTarget,
            "from {start:?}"
        );
        assert_descends(&arm, &goal, &calls, &start);
    }
}

#[test]
fn the_escape_takes_whichever_way_the_limits_allow() {
    // Stretched, with the elbow able to bend one way only: each sign of the
    // curvature direction is the only one that leaves.
    for (min, max) in [(0.0, PI), (-PI, 0.0)] {
        let mut arm = planar();
        arm.joints[1].min = min;
        arm.joints[1].max = max;
        let goal = Goal::Position(Vector3::new(0.899, 0.0, 0.0));
        let calls = settle(&arm, &goal, &[0.0, 0.0], 30);
        assert_eq!(
            calls.last().unwrap().status,
            Status::OnTarget,
            "elbow in [{min}, {max}]"
        );
    }
}

/// The plane outside the unit disc: an obstacle a point must go round.
struct Obstacle {
    target: [f64; 2],
}

impl Problem for Obstacle {
    fn variables(&self) -> usize {
        2
    }

    fn bounds(&self, _: usize) -> (f64, f64) {
        (-10.0, 10.0)
    }

    fn cap(&self, _: usize, options: &Options) -> f64 {
        options.max_step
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

    fn margins(&self, x: &[f64]) -> DVector<f64> {
        DVector::from_column_slice(&[x[0] * x[0] + x[1] * x[1] - 1.0])
    }

    fn margin_gradients(&self, x: &[f64], rows: &[usize]) -> DMatrix<f64> {
        DMatrix::from_row_slice(rows.len(), 2, &[2.0 * x[0], 2.0 * x[1]])
    }
}

#[test]
fn the_core_slides_round_an_obstacle() {
    // On top of the disc, drawn to a point beyond its far side: the straight
    // way is blocked, so it slides round the edge, never inside, and then
    // on to the point.
    let obstacle = Obstacle {
        target: [0.3, -2.0],
    };
    let options = Options::default();
    let mut x = vec![0.0, 1.0];
    let mut error = obstacle.residual(&x).norm();
    for k in 0..80 {
        let (next, status, _) = step(&obstacle, &x, &options);
        if k == 0 {
            assert_eq!(status, Status::Lagging);
        }
        assert!(largest_change(&x, &next) <= options.max_step + 1e-12);
        assert!(
            next[0] * next[0] + next[1] * next[1] - 1.0 >= 0.0,
            "{next:?}"
        );
        let e = obstacle.residual(&next).norm();
        assert!(e <= error);
        (x, error) = (next, e);
    }
    assert!(largest_change(&x, &obstacle.target) < 1e-6, "{x:?}");
}

#[test]
fn a_redundant_arm_keeps_its_posture_over_repeated_loops() {
    // Out 10 cm and back, five times over: each cycle returns the joints to
    // within 0.01 rad of where it began.
    let arm = long_arm();
    let mut rng = Rng(61);
    let start = random_joints(&arm, &mut rng);
    let tip = fk(&arm, &start);
    let at = |s: f64| {
        let mut p = tip;
        p.translation.vector += Vector3::new(0.1, 0.05, -0.03) * s;
        Goal::Pose(p)
    };
    let cycle: Vec<Goal> = (0..=30)
        .map(|i| at(i as f64 / 30.0))
        .chain((0..=30).rev().map(|i| at(i as f64 / 30.0)))
        .collect();
    let mut q = start.clone();
    for k in 0..5 {
        let frames = follow(&arm, &cycle, &q);
        let end = &frames.last().unwrap().joints;
        assert!(
            largest_change(end, &q) < 0.01,
            "cycle {k}: moved {}",
            largest_change(end, &q)
        );
        q = end.clone();
    }
}

#[test]
fn checkpoints_agree_with_a_fresh_walk_on_a_reachable_path() {
    let arm = six_joint_arm();
    let start = vec![0.0, -1.2, 1.4, -0.2, 1.57, 0.0];
    let tip = fk(&arm, &start);
    let to = Isometry3::from_parts(
        Translation3::from(tip.translation.vector + Vector3::new(-0.15, 0.2, 0.1)),
        UnitQuaternion::from_axis_angle(&Vector3::z_axis(), 0.6) * tip.rotation,
    );
    let options = Options {
        position_spacing: 0.001,
        ..Options::default()
    };
    let path = || line(&Goal::Pose(tip), &Goal::Pose(to)).unwrap();
    let mut seeking = Continuation::new(&arm, path(), &start, options).unwrap();
    assert!(
        seeking.points() > 4 * CHECKPOINT,
        "{} points",
        seeking.points()
    );
    let mut rng = Rng(71);
    for _ in 0..45 {
        let s = rng.next();
        let mut fresh = Continuation::new(&arm, path(), &start, options).unwrap();
        assert_eq!(seeking.at(&arm, s), fresh.at(&arm, s), "at {s}");
    }
}

#[test]
fn a_fresh_solve_weighs_slide_against_turn() {
    // A slide along x carrying a 0.5 m link that turns about z: two answers
    // for a point, one turning 0.74 rad, one sliding 0.36 m and not turning.
    // Counting 0.1 m of slide as a radian, the turn is nearer.
    let arm = chain(
        vec![dof("slide", -1.0, 1.0, 0.0), dof("turn", -PI, PI, 0.0)],
        vec![
            moving(0, JointKind::Prismatic, X, 1.0),
            revolute(1, Z),
            fixed([0.5, 0.0, 0.0], 0.0),
        ],
    );
    let goal = Goal::Position(Vector3::new(0.5 * 1.2f64.cos(), 0.5 * 1.2f64.sin(), 0.0));
    let s = solve_near(&arm, &goal, &[0.0, PI - 1.2]);
    assert!(s.reached);
    assert!(
        s.joints[0].abs() < 1e-4 && (s.joints[1] - 1.2).abs() < 1e-4,
        "{:?}",
        s.joints
    );
}

#[test]
fn a_fresh_solve_compares_free_joints_a_turn_apart() {
    // Two free-turning joints. The reference is a turn round from where the
    // seeds look; the nearest answer is a seed's, moved by a turn.
    let arm = chain(
        vec![
            dof("shoulder", f64::NEG_INFINITY, f64::INFINITY, 0.0),
            dof("elbow", f64::NEG_INFINITY, f64::INFINITY, 0.0),
        ],
        vec![
            revolute(0, Z),
            fixed([0.5, 0.0, 0.0], 0.0),
            revolute(1, Z),
            fixed([0.4, 0.0, 0.0], 0.0),
        ],
    );
    let (x, y) = (0.6, 0.5);
    let goal = Goal::Position(Vector3::new(x, y, 0.0));
    let cos = (x * x + y * y - 0.25 - 0.16) / (2.0 * 0.5 * 0.4);
    let branch = |e: f64| [y.atan2(x) - (0.4 * e.sin()).atan2(0.5 + 0.4 * e.cos()), e];
    let (up, down) = (branch(cos.acos()), branch(-cos.acos()));
    let turn = 2.0 * PI;
    // Near the elbow-down answer, a turn round, with the elbow barely bent
    // the other way.
    let reference = [down[0] + turn, 0.05];
    let distance = |a: &[f64; 2]| (a[0] + turn - reference[0]).hypot(a[1] - reference[1]);
    assert!(distance(&down) < distance(&up));
    let s = solve_near(&arm, &goal, &reference);
    assert!(s.reached);
    assert!(
        (s.joints[0] - (down[0] + turn)).abs() < 1e-4 && (s.joints[1] - down[1]).abs() < 1e-4,
        "{:?} not {:?}",
        s.joints,
        [down[0] + turn, down[1]]
    );
}

#[test]
fn a_chain_left_behind_catches_up_on_the_grid() {
    // Out of reach and back: the toe's goal goes 40 cm past reach and
    // returns by s = 0.75. With 60 grid points over the path the leg is on
    // target again within 6 grid points of the goal's return.
    let arm = leg();
    let start = arm.defaults();
    let home = fk(&arm, &start).translation.vector;
    let out = Vector3::new(0.0, 0.0, -0.4);
    let path =
        move |s: f64| Goal::Position(home + out * (1.0 - ((s - 0.375) / 0.375).abs()).max(0.0));
    let options = Options {
        catch_up_points: 60,
        ..Options::default()
    };
    let mut c = Continuation::new(&arm, path, &start, options).unwrap();
    let n = c.points();
    let back = (0.75 * n as f64).ceil() as usize;
    for k in back + 6..=n {
        assert_eq!(
            c.at(&arm, k as f64 / n as f64).status,
            Status::OnTarget,
            "at {k} of {n}"
        );
    }
}

#[test]
fn a_jump_takes_one_grid_step_and_is_caught_up() {
    let arm = leg();
    let start = arm.defaults();
    let home = fk(&arm, &start).translation.vector;
    let jumped = move |s: f64| {
        Goal::Position(if s < 0.5 {
            home
        } else {
            home + Vector3::new(0.08, 0.0, 0.05)
        })
    };
    let options = Options {
        catch_up_points: 60,
        ..Options::default()
    };
    let mut c = Continuation::new(&arm, jumped, &start, options).unwrap();
    assert!(c.points() <= 128, "{} points", c.points());
    assert_eq!(c.at(&arm, 1.0).status, Status::OnTarget);
    // A path that needs more points than allowed is refused.
    let long = move |s: f64| Goal::Position(home + Vector3::new(1.0, 0.0, 0.0) * s);
    let few = Options {
        max_points: 50,
        ..Options::default()
    };
    assert!(Continuation::new(&arm, long, &start, few).is_none());
}

/// The plane outside a thin ellipse, 2 m wide and 4 cm thick, centred on
/// the origin: a wall a point must go round, never through.
struct Wall {
    target: [f64; 2],
}

impl Problem for Wall {
    fn variables(&self) -> usize {
        2
    }

    fn bounds(&self, _: usize) -> (f64, f64) {
        (-10.0, 10.0)
    }

    fn cap(&self, _: usize, options: &Options) -> f64 {
        options.max_step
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

    fn margins(&self, x: &[f64]) -> DVector<f64> {
        let b = 0.02;
        DVector::from_column_slice(&[x[0] * x[0] + (x[1] / b).powi(2) - 1.0])
    }

    fn margin_gradients(&self, x: &[f64], rows: &[usize]) -> DMatrix<f64> {
        let b = 0.02;
        DMatrix::from_row_slice(rows.len(), 2, &[2.0 * x[0], 2.0 * x[1] / (b * b)])
    }
}

#[test]
fn the_core_does_not_tunnel_through_a_thin_wall() {
    // On top of the wall, drawn to a point below it: a step straight down
    // would land clear of the wall on its far side. The step loses the part
    // that pushes into the wall, so the point slides along the top instead
    // and only ever passes below the wall's line beyond its end.
    let wall = Wall {
        target: [0.3, -0.5],
    };
    let options = Options::default();
    let mut x = vec![0.0, 0.02];
    for _ in 0..200 {
        let (next, _, _) = step(&wall, &x, &options);
        assert!(
            next[1] >= 0.0 || next[0].abs() >= 1.0,
            "went through the wall to {next:?}"
        );
        x = next;
    }
    assert!(x[0].abs() >= 1.0 || x[1] >= 0.0);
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

#[test]
fn a_chain_with_every_joint_held_does_not_move() {
    let arm = planar().holding(&["shoulder".into(), "elbow".into()]);
    let start = vec![0.3, -0.4];
    let there = Goal::Pose(fk(&arm, &start));
    let elsewhere = Goal::Position(fk(&arm, &[1.0, 0.5]).translation.vector);

    let missed = track(&arm, &elsewhere, &start, &Options::default());
    assert_eq!(missed.joints, start);
    assert_eq!(missed.status, Status::NoProgress);
    assert_eq!(missed.iterations, 0);
    assert!(missed.position_error > 0.1);
    assert_eq!(missed, track(&arm, &elsewhere, &start, &Options::default()));

    let met = track(&arm, &there, &start, &Options::default());
    assert_eq!(met.joints, start);
    assert_eq!(met.status, Status::OnTarget);
}

#[test]
fn a_continuation_over_a_chain_with_every_joint_held_stays_put() {
    let arm = planar().holding(&["shoulder".into(), "elbow".into()]);
    let start = vec![0.3, -0.4];
    let from = fk(&arm, &start).translation.vector;
    let to = fk(&arm, &[1.0, 0.5]).translation.vector;
    let path = |s: f64| Goal::Position(from + (to - from) * s);
    let mut walk = Continuation::new(&arm, path, &start, Options::default()).unwrap();
    for s in [0.0, 0.4, 1.0, 0.2] {
        let at = walk.at(&arm, s);
        assert_eq!(at.joints, start);
        assert_eq!(
            at.status,
            if s == 0.0 {
                Status::OnTarget
            } else {
                Status::NoProgress
            }
        );
    }
}

#[test]
fn a_fresh_solve_with_every_joint_held_returns_the_reference() {
    let arm = planar().holding(&["shoulder".into(), "elbow".into()]);
    let reference = vec![0.3, -0.4];
    let goal = Goal::Position(fk(&arm, &[1.0, 0.5]).translation.vector);
    let solution = solve_near(&arm, &goal, &reference);
    assert_eq!(solution.joints, reference);
    assert!(!solution.reached);
    assert!(solution.position_error > 0.1);
    assert_eq!(solution, solve_near(&arm, &goal, &reference));
}

/// A reachable path of `duration` seconds from the tip at `start`: the goal
/// circles 5 cm round and rocks 0.15 rad about a tilted axis once every 5
/// seconds, never moving faster than about 7 cm/s.
fn slow_loop(chain: &Chain, start: &[f64], duration: f64) -> impl Fn(f64) -> Goal {
    let tip = fk(chain, start);
    let axis = nalgebra::Unit::new_normalize(Vector3::new(0.3, -0.5, 1.0));
    move |s: f64| {
        let a = 2.0 * PI * s * duration / 5.0;
        let offset = Vector3::new(
            0.05 * a.sin(),
            0.05 * (1.0 - a.cos()),
            0.02 * (2.0 * a).sin(),
        );
        Goal::Pose(Isometry3::from_parts(
            Translation3::from(tip.translation.vector + offset),
            UnitQuaternion::from_axis_angle(&axis, 0.15 * a.sin()) * tip.rotation,
        ))
    }
}

/// Native time to lay the grid of a reachable 10- and 30-second path and
/// walk it to its end, with 120 grid points a second; run on demand:
/// `cargo test --release -p arora-kinematics-module continuation_walk_timing -- --ignored --nocapture`.
#[test]
#[ignore]
fn continuation_walk_timing() {
    use std::time::Instant;
    let six_joint_arm_home = vec![0.0, -1.2, 1.4, -0.2, 1.57, 0.0];
    for (name, chain, start) in [
        ("six_joint_arm", six_joint_arm(), six_joint_arm_home),
        ("long arm", long_arm(), long_arm().defaults()),
    ] {
        for duration in [10.0, 30.0] {
            let goal = slow_loop(&chain, &start, duration);
            let calls = std::cell::Cell::new(0usize);
            let counted = |s: f64| {
                calls.set(calls.get() + 1);
                goal(s)
            };
            let options = Options {
                catch_up_points: (duration * 120.0) as usize,
                ..Options::default()
            };
            let mut best = f64::INFINITY;
            let mut end = None;
            let mut laid = 0;
            for _ in 0..5 {
                calls.set(0);
                let t0 = Instant::now();
                let mut c = Continuation::new(&chain, &counted, &start, options).unwrap();
                laid = calls.get();
                calls.set(0);
                end = Some((c.at(&chain, 1.0).status, c.points(), c.split));
                best = best.min(t0.elapsed().as_secs_f64() * 1e3);
            }
            let (status, points, split) = end.unwrap();
            eprintln!(
                "{name} {duration} s: {laid} path evaluations to lay the grid, {} tracking calls over {points} coarse steps of {split} fine steps, {best:.2} ms, ends {status:?}",
                calls.get()
            );
        }
    }
}

/// The leg's toe from where the defaults put it: drawn 4 cm forward and
/// back once over the path while, from s = 0.25 to 0.75, it is drawn 15 cm
/// down and back, past reach from about s = 0.35 to 0.65.
fn down_past_reach(leg: &Chain) -> impl Fn(f64) -> Goal {
    let home = fk(leg, &leg.defaults()).translation.vector;
    move |s: f64| {
        let tent = (1.0 - ((s - 0.5) / 0.25).abs()).max(0.0);
        Goal::Position(home + Vector3::new(0.04 * (2.0 * PI * s).sin(), 0.0, -0.15 * tent))
    }
}

/// The options a player of a 10-second path passes: 120 points a second.
fn ten_seconds() -> Options {
    Options {
        catch_up_points: 1200,
        ..Options::default()
    }
}

#[test]
fn a_reachable_path_costs_its_coarse_grid() {
    // Ten seconds of slow motion, on target throughout: one call per coarse
    // grid step, however dense the catch-up grid.
    let arm = six_joint_arm();
    let start = vec![0.0, -1.2, 1.4, -0.2, 1.57, 0.0];
    let goal = slow_loop(&arm, &start, 10.0);
    let spacing = Continuation::new(&arm, &goal, &start, Options::default())
        .unwrap()
        .points();
    let calls = std::cell::Cell::new(0usize);
    let counted = |s: f64| {
        calls.set(calls.get() + 1);
        goal(s)
    };
    let mut c = Continuation::new(&arm, &counted, &start, ten_seconds()).unwrap();
    assert_eq!(c.points(), spacing);
    assert!(c.points() * c.split >= 1200);
    calls.set(0);
    assert_eq!(c.at(&arm, 1.0).status, Status::OnTarget);
    eprintln!("{} calls for {spacing} coarse grid steps", calls.get());
    assert!(spacing <= 100, "{spacing} coarse grid steps");
    assert!(
        calls.get() <= spacing + spacing / 10,
        "{} calls",
        calls.get()
    );
}

/// The coarse intervals, by index, that a fresh walk of `c`'s path takes in
/// fine steps.
fn fine_intervals<F: Fn(f64) -> Goal>(arm: &Chain, c: &mut Continuation<F>) -> Vec<usize> {
    (0..c.points())
        .filter(|&k| {
            c.at(arm, k as f64 / c.points() as f64);
            c.walk.fine
        })
        .collect()
}

#[test]
fn a_chain_behind_walks_finely_and_on_target_coarsely() {
    let arm = leg();
    let start = arm.defaults();
    let path = down_past_reach(&arm);
    let calls = std::cell::Cell::new(0usize);
    let counted = |s: f64| {
        calls.set(calls.get() + 1);
        path(s)
    };
    let mut c = Continuation::new(&arm, &counted, &start, ten_seconds()).unwrap();
    let (n, split) = (c.points(), c.split);
    calls.set(0);
    c.at(&arm, 1.0);
    let walked = calls.get();
    let fine = fine_intervals(&arm, &mut c);
    eprintln!(
        "{n} coarse intervals of {split} fine steps; {} walked finely, {walked} calls",
        fine.len()
    );
    // A walk of the fine grid everywhere. Where both are on target they
    // differ only by where each call stopped within the tolerances: a
    // coarse step starts its call further from the goal than the fine
    // steps do, and stops at a different point of the tolerance ball.
    let mut fine_walk = vec![track(&arm, &path(0.0), &start, &Options::default())];
    for p in 1..=n * split {
        let previous = &fine_walk[p - 1].joints;
        let next = track(
            &arm,
            &path(p as f64 / (n * split) as f64),
            previous,
            &c.options,
        );
        fine_walk.push(next);
    }
    let mut largest: f64 = 0.0;
    let mut first_back = None;
    let mut behind = Vec::new();
    for k in 0..=n {
        let here = c.at(&arm, k as f64 / n as f64);
        if k < n && here.status != Status::OnTarget {
            behind.push(k);
        }
        let there = &fine_walk[k * split];
        if here.status == Status::OnTarget && there.status == Status::OnTarget {
            largest = largest.max(largest_change(&here.joints, &there.joints));
        }
        if k > n / 2 && first_back.is_none() && here.status == Status::OnTarget {
            first_back = Some(k);
            // Caught up as soon as the fine walk everywhere.
            assert_eq!(there.status, Status::OnTarget, "at {k} of {n}");
            let earlier = &fine_walk[(k - 1) * split];
            assert_ne!(earlier.status, Status::OnTarget, "at {} of {n}", k - 1);
        }
    }
    eprintln!("largest difference on target {largest:.2e} rad, back on target at {first_back:?}");
    assert!(first_back.is_some());
    assert!(largest <= 1e-3, "{largest} rad");
    // The intervals walked finely are those that start behind (the path has
    // no jump), some 30 % of them; each costs a call per fine step.
    assert_eq!(fine, behind);
    assert!(split >= 10, "{split} fine steps an interval");
    assert!(
        (n / 5..=n / 2).contains(&fine.len()),
        "{} of {n} intervals fine",
        fine.len()
    );
    assert_eq!(walked, fine.len() * split + (n - fine.len()));
}

#[test]
fn a_mixed_walk_does_not_depend_on_the_sampling_rate_or_seeking() {
    let arm = leg();
    let start = arm.defaults();
    let path = down_past_reach(&arm);
    let fresh = || Continuation::new(&arm, &path, &start, ten_seconds()).unwrap();
    let sampled = |rate: usize| {
        let mut c = fresh();
        (0..=rate)
            .map(|k| c.at(&arm, k as f64 / rate as f64))
            .collect::<Vec<_>>()
    };
    let (a, b, c) = (sampled(30), sampled(60), sampled(120));
    for k in 0..=30 {
        assert_eq!(a[k], b[2 * k], "30 and 60 at {k}/30");
        assert_eq!(a[k], c[4 * k], "30 and 120 at {k}/30");
    }
    // Seeks to every coarse point, just inside the first fine step of
    // every fine interval and midway through a fine step, in a scrambled
    // order, agree with fresh walks.
    let mut seeking = fresh();
    let (n, split) = (seeking.points(), seeking.split);
    let fine = fine_intervals(&arm, &mut seeking);
    assert!(!fine.is_empty() && fine.len() < n);
    let fine_points = (n * split) as f64;
    let mut targets: Vec<f64> = (0..=n).map(|k| k as f64 / n as f64).collect();
    for &k in &fine {
        targets.push((k * split) as f64 / fine_points + 1e-6 / fine_points);
        targets.push((k * split + split / 2) as f64 / fine_points + 0.5 / fine_points);
    }
    let mut rng = Rng(83);
    for i in (1..targets.len()).rev() {
        let j = (rng.next() * (i + 1) as f64) as usize;
        targets.swap(i, j);
    }
    seeking.at(&arm, 1.0);
    for s in targets {
        assert_eq!(seeking.at(&arm, s), fresh().at(&arm, s), "at {s}");
    }
}

/// The six-joint arm's tip at `start`, held for a 10-second path but for one
/// excursion of 5 cm along x and back, shaped by `away` (0 at rest, 1 at
/// the far end).
fn excursion(arm: &Chain, start: &[f64], away: fn(f64) -> f64) -> impl Fn(f64) -> Goal {
    let tip = fk(arm, start);
    move |s: f64| {
        let mut p = tip;
        p.translation.vector.x += 0.05 * away(s);
        Goal::Pose(p)
    }
}

/// The worst position error of `path` sampled at 1,200 frames, leaving out
/// the `settle` frames after each frame where `away` changes by more than a
/// spacing (a jump, which a chain catches up a cap per frame).
fn worst_error_at_1200_frames(away: fn(f64) -> f64, settle: usize) -> (f64, usize, usize) {
    let arm = six_joint_arm();
    let start = vec![0.0, -1.2, 1.4, -0.2, 1.57, 0.0];
    let path = excursion(&arm, &start, away);
    let mut c = Continuation::new(&arm, &path, &start, ten_seconds()).unwrap();
    let mut worst: f64 = 0.0;
    let mut since_jump = usize::MAX;
    for k in 0..=1200 {
        let s = k as f64 / 1200.0;
        if k > 0 && 0.05 * (away(s) - away((k - 1) as f64 / 1200.0)).abs() > 0.01 {
            since_jump = 0;
        }
        let t = c.at(&arm, s);
        if since_jump >= settle {
            worst = worst.max(t.position_error);
        }
        since_jump = since_jump.saturating_add(1);
    }
    (worst, c.points(), c.split)
}

#[test]
fn a_goal_out_and_back_within_a_coarse_interval_is_followed() {
    // Out over 75 ms of the 10 seconds and back over as many: whether the
    // grid's measure samples it or not, the tip follows it.
    let (worst, n, split) =
        worst_error_at_1200_frames(|s| (1.0 - ((s - 0.5078) / 0.0075).abs()).max(0.0), 0);
    eprintln!("{n} coarse steps of {split}; worst position error {worst:.2e} m");
    assert!(worst <= solver().position_tolerance, "{worst} m");
}

#[test]
fn a_smooth_move_out_and_back_within_one_coarse_interval_is_followed() {
    // 4 cm out and back within 7 ms, between two of the 128 measuring
    // samples, so the whole path is one coarse interval; no fine step is
    // longer than the spacing, so only the distance from the interval's
    // start shows that one call from there cannot follow it.
    let (worst, n, split) = worst_error_at_1200_frames(
        |s| 0.8 * (1.0 - ((s - 0.503_906_25) / 0.0035).abs()).max(0.0),
        0,
    );
    eprintln!("{n} coarse steps of {split}; worst position error {worst:.2e} m");
    assert_eq!((n, split), (1, 1200));
    assert!(worst <= solver().position_tolerance, "{worst} m");
}

#[test]
fn a_jump_out_and_back_within_a_coarse_interval_is_followed() {
    // Out at once for 10 ms, then back at once: two jumps inside one coarse
    // interval whose ends meet. A few frames catch up after each.
    let (worst, n, split) = worst_error_at_1200_frames(
        |s| {
            if (0.505..0.515).contains(&s) {
                1.0
            } else {
                0.0
            }
        },
        4,
    );
    eprintln!("{n} coarse steps of {split}; worst position error {worst:.2e} m");
    assert!(worst <= solver().position_tolerance, "{worst} m");
}

struct StalledLine {
    searches: std::cell::Cell<usize>,
    goal: f64,
}

impl Problem for StalledLine {
    fn variables(&self) -> usize {
        1
    }

    fn bounds(&self, _: usize) -> (f64, f64) {
        (-2.0, 2.0)
    }

    fn cap(&self, _: usize, options: &Options) -> f64 {
        options.max_step
    }

    fn residual(&self, x: &[f64]) -> DVector<f64> {
        DVector::from_element(1, x[0] - self.goal)
    }

    fn linearize(&self, x: &[f64]) -> (DVector<f64>, DMatrix<f64>) {
        (self.residual(x), DMatrix::identity(1, 1))
    }

    fn converged(&self, x: &[f64]) -> bool {
        (x[0] - self.goal).abs() < 1e-8
    }

    fn margins(&self, x: &[f64]) -> DVector<f64> {
        DVector::from_element(1, -x[0])
    }

    fn mechanism_margins(&self, _: &[f64]) -> DVector<f64> {
        DVector::zeros(0)
    }

    fn search(&self, _: &[f64]) -> Option<Vec<f64>> {
        self.searches.set(self.searches.get() + 1);
        Some(vec![self.goal])
    }
}

#[test]
fn tracker_searches_once_per_stall_and_never_moves_to_the_alternate() {
    let mut problem = StalledLine {
        searches: 0.into(),
        goal: 1.0,
    };
    let options = Options::default();
    let mut stall = Stall::default();
    for _ in 0..3 {
        let answer = track_problem(&problem, &[0.0], &options, &mut stall).unwrap();
        assert_eq!(answer.variables, [0.0]);
        assert_eq!(answer.status, TrackStatus::Blocked);
        assert_eq!(
            answer.alternate,
            Some(Alternate {
                variables: vec![1.0],
                within_limits: false,
            })
        );
    }
    assert_eq!(problem.searches.get(), 1);

    problem.goal = 1.5;
    let answer = track_problem(&problem, &[0.0], &options, &mut stall).unwrap();
    assert_eq!(answer.status, TrackStatus::AtEdge);
    assert!(answer.alternate.is_none());
    assert_eq!(problem.searches.get(), 1);

    problem.goal = -0.5;
    let answer = track_problem(&problem, &[0.0], &options, &mut stall).unwrap();
    assert_eq!(answer.status, TrackStatus::Lagging);
    assert_eq!(problem.searches.get(), 1);

    problem.goal = 1.0;
    let answer = track_problem(&problem, &[0.0], &options, &mut stall).unwrap();
    assert_eq!(answer.status, TrackStatus::Blocked);
    assert_eq!(problem.searches.get(), 2);
}

#[test]
fn generic_tracking_rejects_non_finite_targets() {
    let arm = planar();
    let goal = Goal::Orientation(UnitQuaternion::new_unchecked(nalgebra::Quaternion::new(
        1.0,
        f64::NAN,
        0.0,
        0.0,
    )));
    let problem = SerialProblem::new(&arm, &goal, &[0.0, 0.0]);
    let options = Options::default();
    let mut stall = Stall::default();
    assert!(track_problem(&problem, problem.start(), &options, &mut stall).is_none());
    let serial = track(&arm, &goal, problem.start(), &options);
    assert_eq!(serial.joints, [0.0, 0.0]);
    assert_eq!(serial.status, Status::NoProgress);
}

#[test]
fn a_dragged_serial_goal_keeps_its_alternate_through_a_stall() {
    /// The shoulder may not pass 1 rad, and the elbow stays bent down.
    struct Corner;

    impl MarginSource<[f64]> for Corner {
        fn values(&self, joints: &[f64]) -> DVector<f64> {
            DVector::from_column_slice(&[1.0 - joints[0], -0.1 - joints[1]])
        }
    }

    let arm = planar();
    let target = fk(&arm, &[1.3, -0.6]).translation.vector;
    // Elbow down, the goal needs the shoulder at 1.3; elbow up, at about 0.77.
    let mut joints = vec![0.7, -0.6];
    let mut stall = Stall::default();
    let mut statuses = Vec::new();
    for step in 0..30 {
        // The goal holds still until the stall, then moves a millimetre a call.
        let shift = if statuses.contains(&TrackStatus::Blocked) {
            0.001 * step as f64
        } else {
            0.0
        };
        let moved = target + Vector3::new(0.0, shift, 0.0);
        // Well inside the 0.9 m reach, so an alternate exists throughout.
        assert!(moved.norm() < 0.89);
        let goal = Goal::Position(moved);
        let problem = SerialProblem::new(&arm, &goal, &joints).with_margins(&Corner);
        let answer =
            track_problem(&problem, problem.start(), &Options::default(), &mut stall).unwrap();
        if answer.status == TrackStatus::Blocked {
            let alternate = answer.alternate.as_ref().unwrap();
            assert!(problem.converged(&alternate.variables));
        }
        statuses.push(answer.status);
        joints = answer.variables;
    }
    let first = statuses
        .iter()
        .position(|status| *status == TrackStatus::Blocked)
        .expect("the margins block the goal");
    assert!(
        statuses[first..]
            .iter()
            .all(|status| *status == TrackStatus::Blocked),
        "{statuses:?}"
    );
}

#[test]
fn a_start_outside_its_margins_is_refused_even_without_progress() {
    struct BentElbow;

    impl MarginSource<[f64]> for BentElbow {
        fn values(&self, joints: &[f64]) -> DVector<f64> {
            DVector::from_element(1, joints[1] - 1.0)
        }
    }

    // Every joint held, so the step cannot move from the start.
    let arm = planar().holding(&["shoulder".into(), "elbow".into()]);
    let goal = Goal::Position(Vector3::new(0.3, 0.3, 0.0));
    let outside = [0.0, 0.5];
    let problem = SerialProblem::new(&arm, &goal, &outside).with_margins(&BentElbow);
    assert!(!problem.is_valid(&outside));
    assert!(track_problem(
        &problem,
        problem.start(),
        &Options::default(),
        &mut Stall::default()
    )
    .is_none());
}
