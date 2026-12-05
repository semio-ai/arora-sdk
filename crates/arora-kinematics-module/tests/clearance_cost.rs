//! Synthetic clearance-step workloads. Run ignored tests in a release build.

use arora_kinematics_module::{
    chain::{Chain, Dof, JointKind, Solver, Step},
    clearance::{Clearance, ClearanceSpec, ClearanceStepper, LinkTransforms},
    tracking::LimitsMode,
};
use nalgebra::{Matrix4, Rotation3, Translation3, Vector3};
use std::{collections::BTreeMap, time::Instant};

const DOFS: usize = 6;
const MOVES: usize = 200;

fn fixed(x: f64, y: f64, z: f64) -> Step {
    Step::Fixed {
        translation: [x, y, z],
        rotation: [0.0, 0.0, 0.0, 1.0],
    }
}

fn chain(tip: String, joints: &[Dof], steps: Vec<Step>) -> Chain {
    Chain {
        root: "root".into(),
        tip,
        joints: joints.to_vec(),
        steps,
        held: vec![],
        solver: Solver {
            rotation_weight: 1.0,
            position_tolerance: 1e-5,
            rotation_tolerance: 1e-5,
        },
    }
}

fn moving_steps() -> Vec<Step> {
    let axes = [
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.0, 0.0, 1.0],
        [0.0, 0.0, 1.0],
        [0.0, 0.0, 1.0],
    ];
    let mut steps = Vec::new();
    for (i, axis) in axes.into_iter().enumerate() {
        steps.push(Step::Joint {
            name: format!("joint{i}"),
            kind: if i < 2 {
                JointKind::Prismatic
            } else {
                JointKind::Revolute
            },
            axis,
            dof: i,
            multiplier: 1.0,
            offset: 0.0,
        });
        if i >= 2 {
            steps.push(fixed(0.03, 0.0, 0.0));
        }
    }
    steps
}

fn moving_frame(q: &[f64]) -> Matrix4<f64> {
    let mut frame = Translation3::new(q[0], q[1], 0.0).to_homogeneous();
    for &angle in &q[2..] {
        frame *= Rotation3::from_axis_angle(&Vector3::z_axis(), angle).to_homogeneous();
        frame *= Translation3::new(0.03, 0.0, 0.0).to_homogeneous();
    }
    frame
}

fn fixture(rows: usize) -> (ClearanceStepper, Clearance, Vec<f64>) {
    let joints: Vec<_> = (0..DOFS)
        .map(|i| Dof {
            id: format!("joint{i}"),
            name: format!("joint{i}"),
            min: -2.0,
            max: 2.0,
            default: 0.0,
        })
        .collect();
    let mut shapes =
        vec![serde_json::json!({"link":"moving", "shape":{"kind":"sphere", "radius":0.1}})];
    let mut pairs = Vec::new();
    let mut links = vec![chain("moving".into(), &joints, moving_steps())];
    let start = vec![0.083, 0.0, 0.0, 0.0, 0.0, 0.0];
    let mut transforms = LinkTransforms::from([("moving".into(), moving_frame(&start))]);
    for i in 0..rows {
        let name = format!("fixed{i}");
        let x = if i == 0 { 0.0 } else { -10.0 - i as f64 * 0.01 };
        shapes.push(serde_json::json!({"link":name, "shape":{"kind":"sphere", "radius":0.1}}));
        pairs.push(serde_json::json!({"links":["moving", name], "gap":0.0}));
        links.push(chain(name.clone(), &joints, vec![fixed(x, 0.0, 0.0)]));
        transforms.insert(name, Translation3::new(x, 0.0, 0.0).to_homogeneous());
    }
    let spec: ClearanceSpec =
        serde_json::from_value(serde_json::json!({"shapes":shapes, "pairs":pairs})).unwrap();
    let clearance = Clearance::prepare(&spec, &[], &transforms).unwrap();
    assert_eq!(clearance.pairs().len(), rows);
    let stepper = ClearanceStepper::new(clearance.clone(), &links, &joints, None).unwrap();
    (stepper, clearance, start)
}

fn transforms(q: &[f64], rows: usize) -> LinkTransforms {
    let mut result = BTreeMap::from([("moving".into(), moving_frame(q))]);
    for i in 0..rows {
        let x = if i == 0 { 0.0 } else { -10.0 - i as f64 * 0.01 };
        result.insert(
            format!("fixed{i}"),
            Translation3::new(x, 0.0, 0.0).to_homogeneous(),
        );
    }
    result
}

fn run_cost(rows: usize) {
    let (mut stepper, clearance, mut state) = fixture(rows);
    let mut durations = Vec::with_capacity(MOVES);
    let mut all_durations = Vec::with_capacity(MOVES);
    let mut tangent = 0.0;
    let mut iterations = 0;
    let mut segments = Vec::with_capacity(MOVES);
    for i in 0..MOVES {
        let sign = if (i / 10) % 2 == 0 { 1.0 } else { -1.0 };
        let target = [
            0.02,
            sign * 0.08,
            sign * 0.005,
            -sign * 0.005,
            sign * 0.005,
            -sign * 0.005,
        ];
        let before = Instant::now();
        let step = stepper
            .step(&state, &target, &[true; DOFS], LimitsMode::KeepWithinLimits)
            .unwrap();
        let elapsed = before.elapsed();
        all_durations.push(elapsed.as_secs_f64() * 1000.0);
        segments.push((state.clone(), step.variables.clone()));
        let movement: f64 = state
            .iter()
            .zip(&step.variables)
            .map(|(a, b)| (b - a).abs())
            .sum();
        tangent += (step.variables[1] - state[1]).abs();
        iterations += step.iterations;
        if movement > 1e-12 {
            durations.push(elapsed.as_secs_f64() * 1000.0);
        }
        state = step.variables;
    }
    for (start, end) in segments {
        for sample in 0..=10 {
            let t = sample as f64 / 10.0;
            let q: Vec<_> = start
                .iter()
                .zip(&end)
                .map(|(a, b)| a + t * (b - a))
                .collect();
            let margins = clearance.signed_margins(&transforms(&q, rows)).unwrap();
            assert!(
                margins.iter().all(|&m| m >= -1e-8),
                "unclear path: {margins:?}"
            );
        }
    }
    assert!(tangent > 0.01, "fixture did not slide: {tangent}");
    assert!(
        durations.len() >= 10,
        "too few delivered moves: {}",
        durations.len()
    );
    fn stats(values: &mut [f64]) -> (f64, f64, f64) {
        values.sort_by(f64::total_cmp);
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let p95 = values[(values.len() * 95).div_ceil(100) - 1];
        (mean, p95, values[values.len() - 1])
    }
    let (mean, p95, worst) = stats(&mut durations);
    let (all_mean, all_p95, all_worst) = stats(&mut all_durations);
    println!("rows={rows} joints={DOFS} attempts={MOVES} delivered={} tangential_distance={tangent:.6} substeps={iterations} delivered_mean_ms={mean:.6} delivered_p95_ms={p95:.6} delivered_worst_ms={worst:.6} all_mean_ms={all_mean:.6} all_p95_ms={all_p95:.6} all_worst_ms={all_worst:.6}", durations.len());
}

#[test]
#[ignore = "release timing workload"]
fn clearance_cost_six_joint_one_pair() {
    run_cost(1);
}

#[test]
#[ignore = "release timing workload"]
fn clearance_cost_six_joint_458_pairs() {
    run_cost(458);
}
