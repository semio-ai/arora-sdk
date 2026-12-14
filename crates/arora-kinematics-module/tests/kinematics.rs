mod common;

use std::collections::HashMap;

use arora_kinematics_module::chain::{Chain, Step};
use arora_kinematics_module::kinematics::{
    blend_goal, fk, ik, ik_blend, pose_to_array, residual, resolve, Goal, Target,
};
use common::{asset, gltf_walk, leg, ur5, Lcg};
use nalgebra::{UnitQuaternion, Vector3};

const LEGS: [&str; 4] = ["fl", "fr", "bl", "br"];

fn names(chain: &Chain) -> Vec<&str> {
    chain.joints.iter().map(|j| j.name.as_str()).collect()
}

fn within_limits(chain: &Chain, q: &[f64]) {
    for (v, j) in q.iter().zip(&chain.joints) {
        assert!(
            *v >= j.min - 1e-12 && *v <= j.max + 1e-12,
            "{} = {v} outside [{}, {}]",
            j.name,
            j.min,
            j.max
        );
    }
}

#[test]
fn chains_read_their_joints_from_robot_data() {
    let arm = ur5();
    assert_eq!(
        names(&arm),
        [
            "shoulder_pan_joint",
            "shoulder_lift_joint",
            "elbow_joint",
            "wrist_1_joint",
            "wrist_2_joint",
            "wrist_3_joint"
        ]
    );
    for l in LEGS {
        let chain = leg(l);
        let expected = [format!("{l}j1"), format!("{l}j2"), format!("{l}j3")];
        assert_eq!(
            names(&chain),
            expected,
            "the pulley adds no degree of freedom"
        );
        let pulley = chain
            .steps
            .iter()
            .find_map(|s| match s {
                Step::Joint {
                    name,
                    dof,
                    multiplier,
                    offset,
                    ..
                } if *name == format!("{l}j3_pulley") => Some((*dof, *multiplier, *offset)),
                _ => None,
            })
            .expect("the pulley is on the chain");
        assert_eq!(pulley, (1, -1.0, 0.0), "the pulley follows j2, inverted");
    }
}

/// At the default joint values, the chain's FK equals the tip transform the
/// GLB itself carries, since the exporter bakes the defaults (mimics
/// included) into the joint nodes.
#[test]
fn fk_at_defaults_matches_the_glb() {
    let none = HashMap::new();
    let arm = ur5();
    let walked = gltf_walk(&asset("Ur5.glb"), "base_link", "tool0", &none);
    let fk = fk(&arm, &arm.defaults());
    assert!((fk.translation.vector - walked.translation.vector).norm() < 1e-9);
    assert!(fk.rotation.angle_to(&walked.rotation) < 1e-9);

    let glb = asset("Edelweiss.glb");
    for l in LEGS {
        let chain = leg(l);
        let walked = gltf_walk(&glb, "edelweiss", &format!("{l}foot"), &none);
        let fk = arora_kinematics_module::kinematics::fk(&chain, &chain.defaults());
        assert!(
            (fk.translation.vector - walked.translation.vector).norm() < 1e-6,
            "{l}: {fk:?} vs {walked:?}"
        );
    }
}

/// Moving a leg's j2 turns its pulley by minus as much: the chain's FK
/// equals the GLB walked with the pulley set to follow j2, and differs from
/// the GLB walked with the pulley left where it was.
#[test]
fn mimic_joints_follow_their_leader_in_fk() {
    let glb = asset("Edelweiss.glb");
    let y = Vector3::y_axis();
    let x = Vector3::x_axis();
    for l in LEGS {
        let chain = leg(l);
        let (j1, j2, j3, pulley) = (
            format!("{l}j1"),
            format!("{l}j2"),
            format!("{l}j3"),
            format!("{l}j3_pulley"),
        );
        let q: Vec<f64> = [0.3_f64, 0.8, -0.6]
            .iter()
            .zip(&chain.joints)
            .map(|(v, j)| v.clamp(j.min, j.max))
            .collect();
        let mut rotations = HashMap::from([
            (j1.as_str(), UnitQuaternion::from_axis_angle(&x, q[0])),
            (j2.as_str(), UnitQuaternion::from_axis_angle(&y, q[1])),
            (j3.as_str(), UnitQuaternion::from_axis_angle(&y, q[2])),
            (pulley.as_str(), UnitQuaternion::from_axis_angle(&y, -q[1])),
        ]);
        let tip = format!("{l}foot");
        let following = gltf_walk(&glb, "edelweiss", &tip, &rotations);
        let fk = fk(&chain, &q);
        assert!(
            (fk.translation.vector - following.translation.vector).norm() < 1e-9,
            "{l}: the pulley follows j2"
        );
        rotations.remove(pulley.as_str());
        let stuck = gltf_walk(&glb, "edelweiss", &tip, &rotations);
        assert!(
            (fk.translation.vector - stuck.translation.vector).norm() > 1e-3,
            "{l}: a pulley left at its default would put the foot elsewhere"
        );
    }
}

#[test]
fn ik_reaches_reachable_ur5_poses() {
    let arm = ur5();
    let mut rng = Lcg(7);
    for case in 0..25 {
        let q = rng.joints(&arm, 0.05);
        let target = pose_to_array(&fk(&arm, &q));
        let goal = Goal::from_slice(&target).unwrap();
        let solution = ik(&arm, &goal, &arm.defaults());
        within_limits(&arm, &solution.joints);
        let (p, r) = residual(&arm, &solution.joints, &goal);
        assert!(solution.reached, "case {case}: {solution:?}");
        assert!(
            p < 1e-4 && r < 1e-3,
            "case {case}: FK(IK(x)) is {p} m, {r} rad off"
        );
    }
}

#[test]
fn ik_reaches_reachable_foot_positions() {
    let mut rng = Lcg(11);
    for l in LEGS {
        let chain = leg(l);
        for case in 0..25 {
            let q = rng.joints(&chain, 0.02);
            let p = fk(&chain, &q).translation.vector;
            let goal = Goal::Position(p);
            let solution = ik(&chain, &goal, &chain.defaults());
            within_limits(&chain, &solution.joints);
            let (err, _) = residual(&chain, &solution.joints, &goal);
            assert!(err < 1e-4, "{l} case {case}: FK(IK(x)) is {err} m off");
        }
    }
}

/// The weighted cost the solver minimises.
fn cost(chain: &Chain, q: &[f64], goal: &Goal) -> f64 {
    let (p, r) = residual(chain, q, goal);
    p * p + (r * chain.solver.rotation_weight).powi(2)
}

/// Out of reach, the answer is within the limits and at least as close as
/// any of a dense set of configurations within them.
#[test]
fn out_of_reach_targets_get_the_closest_joints_within_limits() {
    // A leg: a target 2 m below and ahead of the hip, far past the leg's
    // length, against a grid over its whole joint space.
    for l in LEGS {
        let chain = leg(l);
        let goal = Goal::Position(Vector3::new(1.0, 0.0, -2.0));
        let solution = ik(&chain, &goal, &chain.defaults());
        within_limits(&chain, &solution.joints);
        assert!(!solution.reached);
        let found = cost(&chain, &solution.joints, &goal);
        let steps = 40;
        let mut best = f64::INFINITY;
        for a in 0..=steps {
            for b in 0..=steps {
                for c in 0..=steps {
                    let q: Vec<f64> = [a, b, c]
                        .iter()
                        .zip(&chain.joints)
                        .map(|(i, j)| j.min + (j.max - j.min) * *i as f64 / steps as f64)
                        .collect();
                    best = best.min(cost(&chain, &q, &goal));
                }
            }
        }
        assert!(found <= best + 1e-9, "{l}: IK {found} vs grid {best}");
    }

    // The arm: a pose 3 m away, against random configurations.
    let arm = ur5();
    let target = [2.0, 2.0, 1.0, 0.0, 0.0, 0.0, 1.0];
    let goal = Goal::from_slice(&target).unwrap();
    let solution = ik(&arm, &goal, &arm.defaults());
    within_limits(&arm, &solution.joints);
    assert!(!solution.reached);
    let found = cost(&arm, &solution.joints, &goal);
    let mut rng = Lcg(3);
    for _ in 0..20000 {
        let q = rng.joints(&arm, 0.0);
        assert!(found <= cost(&arm, &q, &goal) + 1e-9);
    }
    // The arm reaches about a metre; the target is three away.
    assert!(solution.position_error > 1.5, "{solution:?}");
}

#[test]
fn the_same_inputs_give_identical_outputs() {
    let arm = ur5();
    let mut rng = Lcg(5);
    let start = rng.joints(&arm, 0.1);
    for target in [
        pose_to_array(&fk(&arm, &rng.joints(&arm, 0.1))),
        [2.0, 0.0, 0.5, 0.0, 0.0, 0.0, 1.0],
    ] {
        let goal = Goal::from_slice(&target).unwrap();
        let first = ik(&arm, &goal, &start);
        for _ in 0..3 {
            let again = ik(&arm, &goal, &start);
            assert_eq!(
                first.joints.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                again.joints.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
            );
        }
    }
    let chain = leg("fl");
    let goal = Goal::Position(Vector3::new(0.1, 0.1, -0.25));
    assert_eq!(
        ik(&chain, &goal, &[0.2, 0.1, -0.5]),
        ik(&chain, &goal, &[0.2, 0.1, -0.5])
    );
}

#[test]
fn resolve_takes_the_keyed_joints_at_0_and_the_solve_otherwise() {
    let ik = [1.0, 2.0, 3.0];
    let joints = [3.0, 2.0, 1.0];
    assert_eq!(resolve(0.0, &ik, &joints), joints);
    assert_eq!(resolve(1.0, &ik, &joints), ik);
    assert_eq!(resolve(0.5, &ik, &joints), ik);
    assert_eq!(resolve(f64::NAN, &ik, &joints), joints);
    assert_eq!(resolve(0.0, &ik, &[f64::NAN, 4.0]), [1.0, 4.0, 3.0]);
}

#[test]
fn a_blended_goal_runs_from_the_joints_tip_to_the_target() {
    let arm = ur5();
    let mut rng = Lcg(7);
    let joints = rng.joints(&arm, 0.1);
    let tip = pose_to_array(&fk(&arm, &joints));
    let target = pose_to_array(&fk(&arm, &rng.joints(&arm, 0.1)));
    let close = |a: &[f64], b: &[f64]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-9);
    let same_pose = |a: &[f64], b: &[f64]| {
        // q and -q are one rotation.
        close(&a[..3], &b[..3])
            && (close(&a[3..], &b[3..])
                || close(&a[3..], &b[3..].iter().map(|v| -v).collect::<Vec<_>>()))
    };
    assert!(same_pose(
        &blend_goal(&arm, &Target::Pose, 0.0, &target, &joints),
        &tip
    ));
    assert!(same_pose(
        &blend_goal(&arm, &Target::Pose, 1.0, &target, &joints),
        &target
    ));
    let half = blend_goal(&arm, &Target::Pose, 0.5, &target, &joints);
    for i in 0..3 {
        assert!((half[i] - (tip[i] + target[i]) / 2.0).abs() < 1e-9);
    }
    // Halfway in orientation: as far from the tip's as from the target's.
    let rot = |p: &[f64]| {
        nalgebra::UnitQuaternion::from_quaternion(nalgebra::Quaternion::new(p[6], p[3], p[4], p[5]))
    };
    let (a, b) = (
        rot(&half).angle_to(&rot(&tip)),
        rot(&half).angle_to(&rot(&target)),
    );
    assert!((a - b).abs() < 1e-9, "{a} vs {b}");
    // A missing target leaves the tip where the joints put it; a position goal is three values.
    assert!(same_pose(
        &blend_goal(&arm, &Target::Pose, 1.0, &[], &joints),
        &tip
    ));
    assert!(close(
        &blend_goal(&arm, &Target::Position, 1.0, &target[..3], &joints),
        &target[..3]
    ));
}

/// Poses where the arm's Jacobian loses rank: the elbow straight, the wrist
/// axes lined up, and both at once; and a random pose for comparison.
fn ur5_poses_including_singular() -> Vec<Vec<f64>> {
    let mut rng = Lcg(91);
    vec![
        vec![0.0, -1.2, 0.0, -0.2, 1.57, 0.0],
        vec![0.3, -1.0, 1.2, -0.5, 0.0, 0.4],
        vec![0.0, -1.5708, 0.0, -1.5708, 0.0, 0.0],
        vec![0.0; 6],
        rng.joints(&ur5(), 0.1),
    ]
}

#[test]
fn solving_the_current_pose_returns_the_current_joints_even_where_singular() {
    let arm = ur5();
    for q in ur5_poses_including_singular() {
        let tip = pose_to_array(&fk(&arm, &q));
        let goal = Goal::from_slice(&blend_goal(&arm, &Target::Pose, 0.0, &tip, &q)).unwrap();
        assert_eq!(ik(&arm, &goal, &q).joints, arm.sanitize(&q), "{q:?}");
    }
}

#[test]
fn away_from_singular_poses_the_joints_move_in_proportion_to_the_weight() {
    // At a singular pose an exact solve may swing the joints far for a tiny
    // weight (the wrist lined up turns wrist 1 and 3 by most of a radian to
    // let wrist 2 make the turn): that is the geometry, not the solver.
    // `ik_blend` spreads the swing over the blend instead.
    let arm = ur5();
    let q = ur5_poses_including_singular().pop().unwrap();
    let target = pose_to_array(&fk(&arm, &Lcg(5).joints(&arm, 0.1)));
    let moved = |w: f64| {
        let goal = Goal::from_slice(&blend_goal(&arm, &Target::Pose, w, &target, &q)).unwrap();
        ik(&arm, &goal, &q)
            .joints
            .iter()
            .zip(&q)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max)
    };
    // Roughly in proportion: the path curves, and the solver stops within its
    // tolerance, but a jump would be many times over.
    let (a, b) = (moved(1e-3), moved(1e-2));
    assert!(a > 0.0 && a < 1e-2, "{a}");
    assert!(
        (5.0..20.0).contains(&(b / a)),
        "a tenfold weight moved the joints {}-fold",
        b / a
    );
}

/// The largest single-joint move between neighbouring weights, 0.005 apart,
/// over the whole blend, and how far the solve misses the target at 1.
fn climb(q: &[f64], target: &[f64]) -> (f64, f64) {
    let arm = ur5();
    let mut last = arm.sanitize(q);
    let mut largest = 0.0f64;
    let mut miss = 0.0;
    for k in 1..=200 {
        let s = ik_blend(&arm, &Target::Pose, k as f64 * 0.005, target, q);
        largest = largest.max(
            s.joints
                .iter()
                .zip(&last)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f64::max),
        );
        miss = s.position_error;
        last = s.joints;
    }
    (largest, miss)
}

#[test]
fn climbing_the_blend_spreads_a_singular_swing_and_reaches_regular_targets() {
    let arm = ur5();
    let mut rng = Lcg(5);
    let poses = ur5_poses_including_singular();
    let targets: Vec<_> = poses
        .iter()
        .map(|_| pose_to_array(&fk(&arm, &rng.joints(&arm, 0.1))))
        .collect();
    // The wrist lined up: no step of the blend turns a joint by more than a
    // tenth of a radian, where an exact solve from the joints swings 0.7 rad
    // at the first. It leaves the target a few millimetres off at full
    // weight, since reaching it exactly takes the swing.
    let (largest, miss) = climb(&poses[1], &targets[1]);
    assert!(largest < 0.1, "wrist lined up: a step of {largest} rad");
    assert!(miss < 5e-3, "wrist lined up: {miss} m off");
    // A regular pose: smooth throughout, and the target reached.
    let (largest, miss) = climb(&poses[4], &targets[4]);
    assert!(largest < 0.15, "regular: a step of {largest} rad");
    assert!(miss < 1e-5, "regular: {miss} m off");
}

/// A held joint stays where the start has it, in the first descent and every
/// restart, and the others reach as close as they can around it.
#[test]
fn a_held_joint_stays_at_its_start() {
    let free = ur5();
    let ids: Vec<String> = free.joints[..2].iter().map(|d| d.id.clone()).collect();
    let held = ur5().holding(&ids);
    let mut rng = Lcg(77);
    for _ in 0..10 {
        let start = rng.joints(&free, 0.1);
        let target = pose_to_array(&fk(&free, &rng.joints(&free, 0.1)));
        let goal = Goal::from_slice(&target).unwrap();
        let s = ik(&held, &goal, &start);
        assert_eq!(&s.joints[..2], &start[..2], "the held joints moved");
        within_limits(&held, &s.joints);
    }
}

/// An orientation target turns the tip to the asked orientation, wherever
/// that leaves it.
#[test]
fn an_orientation_target_turns_the_tip() {
    let arm = ur5();
    let mut rng = Lcg(91);
    for case in 0..10 {
        let start = rng.joints(&arm, 0.1);
        let asked = Target::Orientation.of(&fk(&arm, &rng.joints(&arm, 0.1)));
        let goal = Target::Orientation.goal(&asked).unwrap();
        let s = ik(&arm, &goal, &start);
        let (p, r) = residual(&arm, &s.joints, &goal);
        assert_eq!(p, 0.0);
        assert!(r < 1e-3, "case {case}: {r} rad off");
        within_limits(&arm, &s.joints);
    }
}

/// A direction target turns the tip's aim axis toward a point: the angle
/// between the axis and the way to the point is what the solve brings to
/// nothing, and its FK stands the point the target's distance along the axis.
#[test]
fn a_direction_target_aims_the_tip_at_a_point() {
    let arm = ur5();
    let look = Target::Direction {
        aim: [0.0, 0.0, 1.0],
        distance: 0.5,
    };
    let mut rng = Lcg(93);
    for case in 0..10 {
        let start = rng.joints(&arm, 0.1);
        let there = fk(&arm, &rng.joints(&arm, 0.1));
        let point = look.of(&there);
        let along = (Vector3::new(point[0], point[1], point[2]) - there.translation.vector).norm();
        assert!(
            (along - 0.5).abs() < 1e-12,
            "FK stands the point at the target's distance"
        );
        let goal = look.goal(&point).unwrap();
        let s = ik(&arm, &goal, &start);
        let (p, r) = residual(&arm, &s.joints, &goal);
        assert_eq!(p, 0.0);
        assert!(r < 1e-3, "case {case}: the aim is {r} rad off the point");
    }
}

/// A blend toward an orientation or a direction runs from where the tip is
/// to the target.
#[test]
fn a_blend_runs_toward_orientations_and_directions() {
    let arm = ur5();
    let mut rng = Lcg(95);
    let joints = rng.joints(&arm, 0.1);
    let tip = fk(&arm, &joints);
    let other = fk(&arm, &rng.joints(&arm, 0.1));
    let close = |a: &[f64], b: &[f64]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-9);
    // q and -q are one rotation.
    let quat = |q: &[f64]| {
        nalgebra::UnitQuaternion::from_quaternion(nalgebra::Quaternion::new(q[3], q[0], q[1], q[2]))
    };
    let orientation = Target::Orientation;
    let target = orientation.of(&other);
    assert!(
        quat(&blend_goal(&arm, &orientation, 0.0, &target, &joints)).angle_to(&tip.rotation) < 1e-9
    );
    assert!(
        quat(&blend_goal(&arm, &orientation, 1.0, &target, &joints)).angle_to(&quat(&target))
            < 1e-9
    );
    // A direction's blend starts where the tip looks, at the target's
    // distance from it, and ends at the target.
    let look = Target::Direction {
        aim: [1.0, 0.0, 0.0],
        distance: 0.3,
    };
    let target = look.of(&other);
    let start = blend_goal(&arm, &look, 0.0, &target, &joints);
    let (from, to) = (
        Vector3::new(start[0], start[1], start[2]),
        Vector3::new(target[0], target[1], target[2]),
    );
    let aim = tip.rotation * Vector3::x();
    assert!(
        ((from - tip.translation.vector).normalize() - aim).norm() < 1e-9,
        "the blend starts on the aim axis"
    );
    assert!(
        ((from - tip.translation.vector).norm() - (to - tip.translation.vector).norm()).abs()
            < 1e-9
    );
    assert!(close(
        &blend_goal(&arm, &look, 1.0, &target, &joints),
        &target
    ));
}
