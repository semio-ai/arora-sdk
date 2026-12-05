//! Portable solver and tree tests using geometry-only RobotData fixtures.
use arora::Arora;
use arora_kinematics_module::{
    chain::{chain_from_glb, Solver},
    core::levels_core,
    device::{build_device, load_tree},
    kinematics::{self, Goal, Target},
    mechanism::{self, Constraint},
    serial::{self, Serial},
    stewart::{Stewart, StewartSpec},
    tracking::{
        continue_step, track_problem, Alternate, ContinuationOptions, DiscontinuityMode,
        MarginSource, Options, PlatformProblem, Problem, ProblemTracked, Stall, TrackStatus,
        TransitionConstraints, TransitionState,
    },
};
use arora_types::{
    data::{Key, StateChange},
    value::Value,
};
use nalgebra::{DVector, Isometry3, Translation3, UnitQuaternion, Vector3};
use serde_json::{json, Value as Json};
use std::time::Duration;

fn glb(json: &Json) -> Vec<u8> {
    let mut body = serde_json::to_vec(json).unwrap();
    while !body.len().is_multiple_of(4) {
        body.push(b' ');
    }
    let mut bytes = b"glTF".to_vec();
    bytes.extend(2u32.to_le_bytes());
    bytes.extend(((20 + body.len()) as u32).to_le_bytes());
    bytes.extend((body.len() as u32).to_le_bytes());
    bytes.extend(b"JSON");
    bytes.extend(body);
    bytes
}

fn solver() -> Solver {
    Solver {
        rotation_weight: 0.2,
        position_tolerance: 1e-7,
        rotation_tolerance: 1e-6,
    }
}

fn arm_glb() -> Vec<u8> {
    glb(&json!({"asset":{"version":"2.0"}, "nodes":[
        {"children":[1],"extensions":{"RobotData":{"id":"root","name":"duplicate"}}},
        {"children":[2],"extensions":{"RobotData":{"id":"turn","name":"duplicate","type":"revolute","axis":{"x":0,"y":0,"z":1},"features":{"jointValue":{"value":{"id":"angle","default":0,"constraints":{"min":-1.5,"max":1.5}}}}}}},
        {"translation":[1,0,0],"extensions":{"RobotData":{"id":"tip","name":"duplicate"}}}
    ]}))
}

#[test]
fn serial_reads_ids_solves_reachable_and_reports_unreachable_targets() {
    let chain = chain_from_glb(&arm_glb(), "root", "tip", solver()).unwrap();
    assert_eq!(chain.joints[0].id, "angle");
    let target = Goal::Position(kinematics::fk(&chain, &[0.7]).translation.vector);
    let answer = kinematics::ik(&chain, &target, &[0.0]);
    assert!(answer.reached);
    assert!((answer.joints[0] - 0.7).abs() < 1e-6);
    let far = Goal::Position(nalgebra::Vector3::new(2.0, 0.0, 0.0));
    let missed = kinematics::ik(&chain, &far, &[0.0]);
    assert!(!missed.reached);
    assert!((missed.position_error - 1.0).abs() < 1e-7);
    assert_eq!(missed, kinematics::ik(&chain, &far, &[0.0]));
    let held = chain.holding(&["angle".into()]);
    assert_eq!(kinematics::ik(&held, &target, &[0.2]).joints, [0.2]);
    assert_eq!(held.sanitize(&[f64::NAN]), [0.0]);
}

#[test]
fn instances_register_independently_and_tree_outputs_residuals_in_one_tick() {
    let spec = json!({"root":"root", "tip":"tip", "target":{"type":"position"}, "solver":solver()});
    let first = mechanism::register("serial", "portable/one", &arm_glb(), &spec).unwrap();
    mechanism::register("serial", "portable/two", &arm_glb(), &spec).unwrap();
    assert!(mechanism::mechanism("portable/two").is_some());
    let p = first.fk(&[0.6]);
    let source = format!("parallel\n  unpack(values: @answer._ret, out_0: {{portable/joint/target}})\n  unpack(values: @miss._ret, out_0: {{portable/arm/ik/position_error}}, out_1: {{portable/arm/ik/rotation_error}})\n\nanswer: serial_ik(chain: \"portable/one\", blend: 1, target: f64[{}, {}, {}], joints: f64[0])\nmiss: serial_residual(chain: \"portable/one\", joints: @answer._ret, goal: f64[{}, {}, {}])\n", p[0], p[1], p[2], p[0], p[1], p[2]);
    let mut device = build_device().unwrap();
    load_tree(&mut device, &source).unwrap();
    tick(&mut device);
    assert!((read(&device, "portable/joint/target") - 0.6).abs() < 1e-6);
    assert!(read(&device, "portable/arm/ik/position_error") < 1e-7);
    assert_eq!(read(&device, "portable/arm/ik/rotation_error"), 0.0);
    serial::register(
        "portable/direct",
        Serial {
            chain: chain_from_glb(&arm_glb(), "root", "tip", solver()).unwrap(),
            target: Target::Position,
        },
    );
    assert_eq!(
        serial::levels_serial::serial_fk("portable/direct".into(), vec![0.0]),
        [1.0, 0.0, 0.0]
    );
}

fn platform() -> Stewart {
    let geometry: Json =
        serde_json::from_str(include_str!("data/pollen_geometry.gltf.json")).unwrap();
    let spec: StewartSpec = serde_json::from_str(include_str!("data/pollen_spec.json")).unwrap();
    Stewart::from_glb(&glb(&geometry), &spec).unwrap()
}

#[test]
fn stewart_geometry_roundtrips_and_preserves_feasible_sliding() {
    let h = platform();
    let mut previous = h.zero;
    for i in 0..12 {
        let mut pose = h.zero * Translation3::new(0.002 * (i as f64).sin(), 0.001, 0.002);
        pose.rotation *= UnitQuaternion::from_euler_angles(0.03, -0.02, i as f64 * 0.003);
        let motors = h.valid(&pose).expect("near-neutral pose valid");
        let back = h.fk_near(&motors, Some(&previous));
        assert!((back.translation.vector - pose.translation.vector).norm() < 1e-7);
        assert!(back.rotation.angle_to(&pose.rotation) < 1e-6);
        assert!(h.diagnose(&motors, &pose).rod_error < 1e-8);
        previous = back;
    }
    let far = Translation3::new(0.0, 0.0, 0.1) * h.zero;
    let (edge, motors, reached) = h.closest(&far, &h.zero);
    assert!(!reached);
    assert!(h.valid(&edge).is_some());
    assert!(h.diagnose(&motors, &far).position_error > 0.01);
    for (pose, motors) in h.slide(&far, &h.zero) {
        assert!(h.valid(&pose).is_some());
        assert!(h.diagnose(&motors, &pose).rod_error < 1e-5);
        assert!(motors
            .iter()
            .zip(&h.rods)
            .all(|(m, r)| *m >= r.motor.min - 1e-9 && *m <= r.motor.max + 1e-9));
    }
}

/// The half-space limiting the platform's root-frame x coordinate.
struct TranslationLimit(f64);

impl MarginSource<Isometry3<f64>> for TranslationLimit {
    fn values(&self, pose: &Isometry3<f64>) -> DVector<f64> {
        DVector::from_element(1, self.0 - pose.translation.x)
    }
}

#[test]
fn platform_tracking_distinguishes_declared_limits_from_mechanical_reach() {
    let platform = platform();
    let origin = platform.zero;
    let goal = Translation3::new(0.002, 0.0, 0.0) * origin;
    let limit = TranslationLimit(origin.translation.x + 0.0004);
    let options = Options {
        max_slide: 0.0006,
        ..Options::default()
    };
    let mut previous = origin;
    let mut stall = Stall::default();
    let blocked = (0..8).find_map(|_| {
        let problem = PlatformProblem::new(&platform, &goal, &previous).with_margins(&limit);
        let answer = track_problem(&problem, problem.start(), &options, &mut stall).unwrap();
        assert!(problem.is_valid(&answer.variables));
        assert!(problem.motors(&answer.variables).is_some());
        assert!(answer.variables[0].abs() <= options.max_slide);
        let pose = problem.pose(&answer.variables);
        if answer.status == TrackStatus::Blocked {
            let alternate = answer.alternate.unwrap();
            assert!(!alternate.within_limits);
            assert!(problem.motors(&alternate.variables).is_some());
            assert!(problem.converged(&alternate.variables));
            Some(pose)
        } else {
            previous = pose;
            None
        }
    });
    let blocked = blocked.expect("mechanically reachable target is blocked by its declaration");
    assert!((blocked.translation.x - limit.0).abs() < 1e-7);

    let moved_goal = Translation3::new(0.0025, 0.0, 0.0) * origin;
    let problem = PlatformProblem::new(&platform, &moved_goal, &blocked).with_margins(&limit);
    let answer = track_problem(&problem, problem.start(), &options, &mut stall).unwrap();
    assert_eq!(answer.status, TrackStatus::Blocked);
    assert!(problem.converged(&answer.alternate.unwrap().variables));

    let mut previous = origin;
    let mut stall = Stall::default();
    for _ in 0..8 {
        let problem = PlatformProblem::new(&platform, &goal, &previous);
        let answer = track_problem(&problem, problem.start(), &options, &mut stall).unwrap();
        assert!(answer.variables[0].abs() <= options.max_slide);
        assert!(problem.motors(&answer.variables).is_some());
        previous = problem.pose(&answer.variables);
        if answer.status == TrackStatus::OnTarget {
            assert!(previous.translation.x > limit.0);
            return;
        }
    }
    panic!("mechanically reachable target should track with no enforced declaration");
}

#[test]
fn platform_transition_can_retreat_from_the_mechanical_edge() {
    let platform = platform();
    let origin = platform.zero;
    let outside = Translation3::new(0.0, 0.0, 0.05) * origin;
    let options = Options::default();
    let mut pose = origin;
    let mut stall = Stall::default();
    let mut transition = TransitionState::default();
    let mut step = |pose, target| {
        let problem = PlatformProblem::new(&platform, target, &pose);
        let sample = transition
            .step(
                &problem,
                problem.start(),
                &options,
                ContinuationOptions::default(),
                &mut stall,
                TransitionConstraints::default(),
            )
            .unwrap();
        assert!(problem.motors(&sample.variables).is_some());
        (problem.pose(&sample.variables), sample)
    };
    for _ in 0..40 {
        (pose, _) = step(pose, &outside);
    }
    assert!(pose.translation.z - origin.translation.z > 0.02);
    let edge = PlatformProblem::new(&platform, &outside, &pose);
    assert!(edge.mechanism_margins(edge.start()).min() < 1e-7);

    let (retreat, first) = step(pose, &origin);
    assert!(!first.held_by_mechanism, "{first:?}");
    assert!(!first.uncertified_sweep, "{first:?}");
    assert!(retreat.translation.z < pose.translation.z);
    pose = retreat;
    for _ in 0..39 {
        (pose, _) = step(pose, &origin);
    }
    assert!((pose.translation.vector - origin.translation.vector).norm() < 1e-6);
    assert!(pose.rotation.angle_to(&origin.rotation) < 1e-6);
}

#[test]
fn platform_tracking_and_lag_cap_translation_and_rotation_by_norm() {
    let platform = platform();
    let origin = platform.zero;
    let mut goal = Translation3::new(0.002, 0.002, 0.002) * origin;
    goal.rotation = UnitQuaternion::from_scaled_axis(Vector3::repeat(0.1)) * origin.rotation;
    let problem = PlatformProblem::new(&platform, &goal, &origin);
    let options = Options {
        max_slide: 0.001,
        max_step: 0.05,
        ..Options::default()
    };
    let check = |variables: &[f64]| {
        let pose = problem.pose(variables);
        let distance = (pose.translation.vector - origin.translation.vector).norm();
        let angle = pose.rotation.angle_to(&origin.rotation);
        assert!(distance <= options.max_slide + 1e-12, "{distance}");
        assert!(angle <= options.max_step + 1e-12, "{angle}");
        assert!(distance > options.max_slide * 0.5, "{distance}");
        assert!(angle > options.max_step * 0.5, "{angle}");
    };

    let tracked =
        track_problem(&problem, problem.start(), &options, &mut Stall::default()).unwrap();
    assert_eq!(tracked.status, TrackStatus::Lagging);
    check(&tracked.variables);

    let alternate = problem.coordinates(&goal);
    assert!(problem.motors(&alternate).is_some());
    let lagged = continue_step(
        &problem,
        problem.start(),
        ProblemTracked {
            variables: problem.start().to_vec(),
            status: TrackStatus::Blocked,
            iterations: 0,
            alternate: Some(Alternate {
                variables: alternate.to_vec(),
                within_limits: true,
            }),
        },
        &options,
        ContinuationOptions {
            discontinuity: DiscontinuityMode::Lag,
            ..ContinuationOptions::default()
        },
        &mut TransitionState::default(),
        TransitionConstraints::default(),
    )
    .unwrap();
    assert_eq!(lagged.status, TrackStatus::Lagging);
    check(&lagged.variables);
}

#[test]
fn platform_tracking_linearizes_in_its_current_pose_chart() {
    let platform = platform();
    let mut origin = platform.zero;
    origin.rotation *= UnitQuaternion::from_euler_angles(0.1, -0.07, 0.05);
    let mut goal = Translation3::new(0.003, -0.001, 0.002) * origin;
    goal.rotation *= UnitQuaternion::from_euler_angles(-0.2, 0.3, 0.1);
    let problem = PlatformProblem::new(&platform, &goal, &origin);
    assert_eq!(problem.pose(problem.start()), origin);

    let x = [0.001, 0.002, -0.001, -0.04, 0.05, 0.06];
    let restored = problem.coordinates(&problem.pose(&x));
    for (a, b) in x.iter().zip(restored) {
        assert!((a - b).abs() < 1e-12);
    }
    let (residual, jacobian) = problem.linearize(&x);
    assert_eq!(residual, problem.residual(&x));
    let h = 1e-6;
    for c in 0..x.len() {
        let mut ahead = x;
        let mut behind = x;
        ahead[c] += h;
        behind[c] -= h;
        let difference = (problem.residual(&ahead) - problem.residual(&behind)) / (2.0 * h);
        assert!((difference - jacobian.column(c)).amax() < 1e-8);
    }
}

#[test]
fn kinds_match_the_host_functions_and_residual_contract() {
    let device = build_device().unwrap();
    let methods = device.describe_methods(None);
    let kinds = mechanism::kinds();
    assert_eq!(
        kinds[0].targets,
        ["pose", "position", "orientation", "direction"]
    );
    assert_eq!(kinds[0].constraint, Constraint::Box);
    assert_eq!(kinds[1].targets, ["pose"]);
    assert_eq!(kinds[1].constraint, Constraint::Coupled);
    assert_eq!(
        kinds[1].residuals,
        [
            "position_error",
            "rotation_error",
            "rod_error",
            "limit_excess"
        ]
    );
    for kind in kinds {
        for function in kind.functions {
            assert!(methods.iter().any(|m| &m.name == function), "{function}");
        }
    }
    assert_eq!(
        levels_core::splice(vec![1., 2.], vec![3.], vec![1., 0.]),
        [1., 3.]
    );
}

fn write(device: &Arora, values: Vec<(String, Value)>) {
    let mut change = StateChange::new();
    for (key, value) in values {
        change.set.insert(Key::new(key), Some(value));
    }
    device.store().write(change).expect("the store takes it");
}

fn read(device: &Arora, key: &str) -> f64 {
    match device.store().read(&[Key::new(key)]).pop().flatten() {
        Some(Value::F64(v)) => v,
        other => panic!("{key}: {other:?}"),
    }
}

fn tick(device: &mut Arora) {
    device
        .step(Duration::from_millis(10))
        .expect("the step runs");
    assert_eq!(*device.behavior_error().borrow(), None);
}

/// A joint vector longer than one `gather` takes is built by `gather_after`
/// calls in a row, as the page's tree does for a chain of more than eight
/// joints.
#[test]
fn a_joint_vector_runs_past_eight_joints() {
    let keys: Vec<String> = (0..11).map(|i| format!("robot/joints/j{i}")).collect();
    let part = |r: std::ops::Range<usize>| {
        r.map(|i| format!("v{}: {{{}}}", i % 8, keys[i]))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let tree = format!(
        "parallel\n  unpack(values: @all._ret, {})\n\nfirst: gather({})\nall: gather_after(head: @first._ret, {})\n",
        (0..11).map(|i| format!("out_{i}: {{robot/out/{i}}}")).collect::<Vec<_>>().join(", "),
        part(0..8),
        part(8..11),
    );
    let mut device = build_device().unwrap();
    load_tree(&mut device, &tree).expect("the tree loads");
    write(
        &device,
        keys.iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), Value::F64(i as f64 * 0.5)))
            .collect(),
    );
    tick(&mut device);
    for i in 0..11 {
        assert_eq!(read(&device, &format!("robot/out/{i}")), i as f64 * 0.5);
    }
}

/// The tree's blend follows the lead track: wholly at one level between two
/// keys it leads, and easing from one to the other across a span between
/// keys led by each, with no speed at either key.
#[test]
fn the_blend_follows_the_lead_track() {
    use arora_kinematics_module::core::span_blend;
    assert_eq!(span_blend(0.0, 0.0, 0.4), 0.0);
    assert_eq!(span_blend(1.0, 1.0, 0.4), 1.0);
    assert_eq!(span_blend(0.0, 1.0, 0.0), 0.0);
    assert_eq!(span_blend(0.0, 1.0, 1.0), 1.0);
    assert_eq!(span_blend(1.0, 0.0, 0.5), 0.5);
    let slope = |b: f64, a: f64, u: f64| (span_blend(b, a, u + 1e-6) - span_blend(b, a, u)) / 1e-6;
    assert!(slope(0.0, 1.0, 0.0).abs() < 1e-5 && slope(0.0, 1.0, 1.0 - 1e-6).abs() < 1e-5);
    // In a tree, a port carries the blend to the chain's functions.
    let tree = "parallel\n  unpack(values: @rig._ret, out_0: {robot/out})\n\nw: lead_blend(before: {robot/lead/before}, after: {robot/lead/after}, phase: {robot/lead/phase})\nrig: resolve_chain(blend: @w._ret, ik: f64[2], joints: f64[1])\n";
    let mut device = build_device().unwrap();
    load_tree(&mut device, tree).expect("the tree loads");
    for (before, after, phase, out) in [
        (0.0, 0.0, 0.5, 1.0),
        (1.0, 1.0, 0.5, 2.0),
        (0.0, 1.0, 0.0, 1.0),
        (0.0, 1.0, 0.3, 2.0),
    ] {
        write(
            &device,
            vec![
                ("robot/lead/before".into(), Value::F64(before)),
                ("robot/lead/after".into(), Value::F64(after)),
                ("robot/lead/phase".into(), Value::F64(phase)),
            ],
        );
        tick(&mut device);
        assert_eq!(
            read(&device, "robot/out"),
            out,
            "lead {before} → {after} at {phase}"
        );
    }
}

/// Observed servo positions can close the mechanism beyond a configured motor
/// limit. The observation must retain that pose; command FK still projects it.
#[test]
fn unchecked_stewart_fk_retains_assembled_motor_overshoot() {
    let mut h = platform();
    for rod in &mut h.rods {
        rod.motor.min = -0.001;
        rod.motor.max = 0.001;
    }
    let requested = Translation3::new(0.0003, -0.0002, 0.0004) * h.zero;
    let (motors, short) = h.ik(&requested);
    assert_eq!(short, 0.0);
    assert!(h.valid(&requested).is_none());
    let checked_before = h.fk_near(&motors, Some(&requested));
    assert!(h.valid(&checked_before).is_some());
    assert!((checked_before.translation.vector - requested.translation.vector).norm() > 1e-5);

    let observed = h
        .fk_unchecked_near(&motors, Some(&h.zero))
        .expect("out-of-limit motors still close");
    assert!((observed.translation.vector - requested.translation.vector).norm() < 1e-9);
    assert!(observed.rotation.angle_to(&requested.rotation) < 1e-8);
    assert!(h.valid(&observed).is_none());
    let (back, short) = h.ik(&observed);
    assert_eq!(short, 0.0);
    assert!(back.iter().zip(&motors).all(|(a, b)| (a - b).abs() < 1e-8));
    assert_eq!(
        h.fk_unchecked_near(&motors, None),
        h.fk_unchecked_near(&motors, Some(&h.zero))
    );
    let checked_after = h.fk_near(&motors, Some(&requested));
    assert_eq!(checked_before, checked_after);
}

#[test]
fn unchecked_stewart_fk_rejects_invalid_inputs_and_wrong_assembly_branch() {
    let h = platform();
    assert!(h.fk_unchecked_near(&[], None).is_none());
    assert!(h.fk_unchecked_near(&[0.0; 5], None).is_none());
    assert!(h.fk_unchecked_near(&[0.0; 7], None).is_none());
    assert!(h.fk_unchecked_near(&[f64::NAN; 6], None).is_none());
    assert!(h.fk_unchecked_near(&[f64::INFINITY; 6], None).is_none());
    let mut invalid_seed = h.zero;
    invalid_seed.translation.vector.x = f64::NAN;
    assert!(h
        .fk_unchecked_near(&[0.0; 6], Some(&invalid_seed))
        .is_none());
    // Full turns have the zero pose's geometry but do not match the fixed
    // assembly branch's wrapped motor angles.
    assert!(h
        .fk_unchecked_near(&[std::f64::consts::TAU; 6], None)
        .is_none());
    let distant_seed = Translation3::new(1e100, 1e100, 1e100) * h.zero;
    assert!(h
        .fk_unchecked_near(&[0.0; 6], Some(&distant_seed))
        .is_none());
    let zero = h.fk_unchecked_near(&[0.0; 6], None).unwrap();
    assert!((zero.translation.vector - h.zero.translation.vector).norm() < 1e-9);
    assert!(zero.rotation.angle_to(&h.zero.rotation) < 1e-8);
}

#[test]
fn unchecked_rod_angles_preserve_order_shortfall_and_limit_independence() {
    let mut h = platform();
    let reachable = Translation3::new(0.001, -0.001, 0.002) * h.zero;
    let (motors, aggregate_shortfall) = h.ik(&reachable);
    assert_eq!(aggregate_shortfall, 0.0);
    for (rod, expected) in h.rods.iter_mut().zip(motors) {
        rod.motor.min = -0.0001;
        rod.motor.max = 0.0001;
        let (angle, shortfall) = rod.angle_unchecked(&reachable);
        assert_eq!(angle, expected);
        assert_eq!(shortfall, 0.0);
    }
    assert!(
        h.valid(&reachable).is_none(),
        "limits still constrain checked IK"
    );
    let unreachable = Translation3::new(0.0, 0.0, 0.1) * h.zero;
    let (motors, aggregate_shortfall) = h.ik(&unreachable);
    let reports: Vec<_> = h
        .rods
        .iter()
        .map(|r| r.angle_unchecked(&unreachable))
        .collect();
    assert_eq!(reports.iter().position(|(_, miss)| *miss > 0.0), Some(0));
    assert_eq!(
        reports.iter().map(|(_, miss)| *miss).fold(0.0, f64::max),
        aggregate_shortfall
    );
    assert!(aggregate_shortfall > 0.01);
    for ((angle, _), expected) in reports.iter().zip(motors) {
        assert_eq!(*angle, expected);
        assert!((-std::f64::consts::PI..std::f64::consts::PI).contains(angle));
    }
    let mut invalid = h.zero;
    invalid.translation.vector.z = f64::NAN;
    let (angle, shortfall) = h.rods[0].angle_unchecked(&invalid);
    assert!(angle.is_nan() && shortfall.is_nan());
}

#[test]
fn caller_margin_slide_empty_extras_match_existing_results_exactly() {
    let h = platform();
    for delta in [(0.001, 0.001, 0.001), (0.01, 0.0, 0.1), (0.0, 0.08, 0.0)] {
        let request = Translation3::new(delta.0, delta.1, delta.2) * h.zero;
        let expected = h.closest(&request, &h.zero);
        let actual = h
            .closest_with_margins(&request, &h.zero, |_| Vec::new())
            .unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
fn caller_margin_slide_retains_valid_identity_and_moves_tangentially() {
    let h = platform();
    let from = h.zero;
    // A caller's x ceiling is independent of the mechanism's own limits.
    let ceiling = from.translation.vector.x;
    let margin = |p: &nalgebra::Isometry3<f64>| vec![ceiling - p.translation.vector.x];
    let identity = h.closest_with_margins(&from, &from, margin).unwrap();
    assert_eq!(identity.0, from);
    assert_eq!(identity.2, h.closest(&from, &from).2);
    let request = Translation3::new(0.004, 0.003, 0.0) * from;
    let (at, motors, reached) = h.closest_with_margins(&request, &from, margin).unwrap();
    assert!(!reached);
    assert!(h.valid(&at).is_some());
    assert!(at.translation.vector.x <= ceiling);
    assert!(at.translation.vector.y - from.translation.vector.y > 0.002);
    assert!(motors.iter().all(|m| m.is_finite()));
    assert_eq!(
        h.closest_with_margins(&request, &from, margin).unwrap().0,
        at
    );
}

#[test]
fn caller_margin_slide_rejects_invalid_starts_and_bad_evaluations() {
    let h = platform();
    let valid = h.zero;
    let bad_start = Translation3::new(0.0, 0.0, 0.1) * valid;
    assert!(h
        .closest_with_margins(&valid, &bad_start, |_| Vec::new())
        .is_none());
    assert!(h
        .closest_with_margins(&valid, &valid, |_| vec![-1.0])
        .is_none());
    let mut nan_pose = valid;
    nan_pose.translation.vector.x = f64::NAN;
    assert!(h
        .closest_with_margins(&nan_pose, &valid, |_| Vec::new())
        .is_none());
    assert!(h
        .closest_with_margins(&valid, &nan_pose, |_| Vec::new())
        .is_none());
    assert!(h
        .closest_with_margins(&valid, &valid, |_| vec![f64::INFINITY])
        .is_none());
    assert!(h
        .closest_with_margins(&valid, &valid, |_| vec![f64::NAN])
        .is_none());
    let request = Translation3::new(0.004, 0.003, 0.0) * valid;
    // Invalid callback output on a later pose must not become a valid answer.
    let changes_count = |p: &nalgebra::Isometry3<f64>| {
        if p.translation.vector.x == valid.translation.vector.x {
            vec![0.0]
        } else {
            Vec::new()
        }
    };
    assert!(h
        .closest_with_margins(&request, &valid, changes_count)
        .is_none());
    let later_nan = |p: &nalgebra::Isometry3<f64>| {
        vec![if p.translation.vector.x == valid.translation.vector.x {
            0.0
        } else {
            f64::NAN
        }]
    };
    assert!(h
        .closest_with_margins(&request, &valid, later_nan)
        .is_none());
}

#[test]
fn caller_margin_slide_rejects_overflowing_finite_gradients_without_panicking() {
    let h = platform();
    let from = h.zero;
    let request = Translation3::new(0.004, 0.003, 0.0) * from;
    let huge = |p: &nalgebra::Isometry3<f64>| {
        vec![if p.translation.vector.x <= from.translation.vector.x {
            f64::MAX
        } else {
            -f64::MAX
        }]
    };
    assert!(h.closest_with_margins(&request, &from, huge).is_none());
}

#[test]
fn serial_blend_reverse_roundtrips_do_not_accumulate_convergence_bias() {
    let mut chain = chain_from_glb(&arm_glb(), "root", "tip", solver()).unwrap();
    chain.solver.position_tolerance = 1e-5;
    chain.solver.rotation_tolerance = 1e-4;
    let start = [0.0];
    let target = kinematics::pose_to_array(&kinematics::fk(&chain, &[0.7]));
    let initial = kinematics::ik_blend(&chain, &Target::Pose, 1.0, &target, &start);
    let mut prior = initial.clone();
    for _ in 0..8 {
        let target = kinematics::pose_to_array(&kinematics::fk(&chain, &prior.joints));
        let next = kinematics::ik_blend(&chain, &Target::Pose, 1.0, &target, &start);
        assert!((next.joints[0] - initial.joints[0]).abs() < 1e-8);
        assert_eq!(
            next,
            kinematics::ik_blend(&chain, &Target::Pose, 1.0, &target, &start)
        );
        prior = next;
    }
}
