use super::*;
use crate::{chain::Solver, clearance::ClearanceSpec, kinematics::fk};
use serde_json::json;

const KEEP: LimitsMode = LimitsMode::KeepWithinLimits;
const REPORT: LimitsMode = LimitsMode::ReportOnly;

fn dof(id: &str) -> Dof {
    Dof {
        id: id.into(),
        name: id.into(),
        min: -10.0,
        max: 10.0,
        default: 0.0,
    }
}

fn joint(kind: JointKind, dof: usize, axis: [f64; 3], gain: f64) -> Step {
    Step::Joint {
        name: format!("joint{dof}"),
        kind,
        axis,
        dof,
        multiplier: gain,
        offset: 0.0,
    }
}

fn fixed(x: f64, y: f64, z: f64) -> Step {
    Step::Fixed {
        translation: [x, y, z],
        rotation: [0.0, 0.0, 0.0, 1.0],
    }
}

fn chain(tip: &str, joints: &[Dof], steps: Vec<Step>) -> Chain {
    Chain {
        root: "root".into(),
        tip: tip.into(),
        joints: joints.to_vec(),
        steps,
        held: vec![],
        solver: Solver {
            rotation_weight: 0.1,
            position_tolerance: 1e-5,
            rotation_tolerance: 1e-5,
        },
    }
}

fn geometry(chains: &[Chain], q: &[f64], gap: f64, radius: f64) -> Clearance {
    let spec:ClearanceSpec = serde_json::from_value(json!({
        "shapes":chains.iter().map(|c|json!({"link":c.tip,"shape":{"kind":"sphere","radius":radius}})).collect::<Vec<_>>(),
        "pairs":[{"links":[chains[0].tip,chains[1].tip],"gap":gap}]
    })).unwrap();
    let clearance = Clearance::prepare(&spec, &[], &frames(chains, q)).unwrap();
    assert_eq!(clearance.pairs().len(), 1);
    clearance
}

fn frames(chains: &[Chain], q: &[f64]) -> LinkTransforms {
    chains
        .iter()
        .map(|c| (c.tip.clone(), fk(c, q).to_homogeneous()))
        .collect()
}

fn plane() -> (Vec<Chain>, ClearanceStepper) {
    let joints = [dof("x"), dof("y")];
    let chains = vec![
        chain("a", &joints, vec![]),
        chain(
            "b",
            &joints,
            vec![
                joint(JointKind::Prismatic, 0, [1., 0., 0.], 1.0),
                joint(JointKind::Prismatic, 1, [0., 1., 0.], 1.0),
            ],
        ),
    ];
    let clearance = geometry(&chains, &[1.0, 0.0], 0.0, 0.125);
    let model = ClearanceStepper::new(clearance, &chains, &joints, None).unwrap();
    (chains, model)
}

#[test]
fn projected_move_slides_at_standoff_and_the_delivered_chord_is_clear() {
    let (chains, mut model) = plane();
    let start = [0.252, 0.0];
    let sample = model
        .step(&start, &[0.15, 0.02], &[true, true], KEEP)
        .unwrap();
    assert!(sample.variables[1] > 0.015, "{sample:?}");
    assert!(sample.variables[0] >= 0.252 - 1e-12);
    assert!(!sample.sampled_departure && sample.iterations <= MAX_SUBSTEPS);
    for k in 0..=100 {
        let t = f64::from(k) / 100.0;
        let q = [
            start[0] + t * (sample.variables[0] - start[0]),
            t * sample.variables[1],
        ];
        assert!(
            model
                .clearance
                .signed_margins(&frames(&chains, &q))
                .unwrap()[0]
                >= 0.0
        );
    }
}

#[test]
fn contact_departs_and_recovery_never_commands_deeper_overlap() {
    let (_, mut model) = plane();
    let away = model
        .step(&[0.25, 0.0], &[0.3, 0.0], &[true, true], KEEP)
        .unwrap();
    assert!(away.variables[0] > 0.25, "{away:?}");
    let pressed = model
        .step(&[0.25, 0.0], &[0.15, 0.02], &[true, true], KEEP)
        .unwrap();
    assert!(
        pressed.variables[1] > 0.0 && !pressed.sampled_departure,
        "{pressed:?}"
    );
    let oblique = model
        .step(&[0.25, 0.0], &[0.27, 0.1], &[true, true], KEEP)
        .unwrap();
    assert!(
        oblique.variables[0] > 0.25 && oblique.variables[1] > 0.0,
        "{oblique:?}"
    );
    let deeper = model
        .step(&[0.2, 0.0], &[0.05, 0.0], &[true, true], KEEP)
        .unwrap();
    assert!(
        deeper.start_outside_limits && deeper.variables[0] >= 0.2,
        "{deeper:?}"
    );
    let recovery = model
        .step(&[0.2, 0.0], &[0.4, 0.0], &[true, true], KEEP)
        .unwrap();
    assert!(
        recovery.start_outside_limits && recovery.variables[0] > 0.2,
        "{recovery:?}"
    );
}

#[test]
fn reporting_and_discontinuous_starts_refresh_the_clearance_cache() {
    let (_, mut model) = plane();
    let raw = model
        .step(&[1.0, 0.0], &[0.15, 0.0], &[true, true], REPORT)
        .unwrap();
    assert_eq!(raw.variables, [0.15, 0.0]);
    assert_eq!(raw.violated_margins, [0]);
    let kept = model
        .step(&raw.variables, &[0.05, 0.0], &[true, true], KEEP)
        .unwrap();
    assert!(kept.start_outside_limits && kept.variables[0] >= 0.15);
    let other = model
        .step(&[1.0, 0.0], &[1.5, 1.0], &[true, false], KEEP)
        .unwrap();
    assert_eq!(other.variables, [1.5, 0.0]);
    assert!(!other.start_outside_limits);
    for mode in [KEEP, REPORT] {
        let boxed = model
            .step(&[8.0, 0.0], &[100.0, 1.0], &[true, false], mode)
            .unwrap();
        assert_eq!(boxed.variables, [10.0, 0.0]);
        assert!(boxed.held_by_mechanism);
    }
}

#[test]
fn finite_budget_cannot_cross_an_intermediate_collision() {
    let joints = [dof("turn")];
    let chains = [
        chain("a", &joints, vec![fixed(-1.0, 0.0, 0.0)]),
        chain(
            "b",
            &joints,
            vec![
                joint(JointKind::Revolute, 0, [0., 0., 1.], 1.0),
                fixed(1.0, 0.0, 0.0),
            ],
        ),
    ];
    let clearance = geometry(&chains, &[-0.5], 0.0, 0.1);
    let mut model = ClearanceStepper::new(clearance, &chains, &joints, None).unwrap();
    let mut q = vec![-0.5];
    for _ in 0..8 {
        let s = model
            .step(&q, &[std::f64::consts::TAU - 0.5], &[true], KEEP)
            .unwrap();
        assert!(s.iterations <= MAX_SUBSTEPS && !s.sampled_departure && !s.start_outside_limits);
        q = s.variables;
        assert!(q[0] < 2.0 * 0.1_f64.acos());
    }
    assert!(q[0] > 2.0);
}

#[test]
fn travel_cancels_common_motion_and_accounts_for_mimics_and_prismatic_extension() {
    let joints = [dof("base"), dof("turn"), dof("slide")];
    let base = joint(JointKind::Revolute, 0, [0., 0., 1.], 1.0);
    let chains = [
        chain(
            "a",
            &joints,
            vec![
                base.clone(),
                fixed(-2.0, 0.0, 0.0),
                joint(JointKind::Revolute, 1, [0., 0., 1.], -2.0),
                fixed(0.5, 0.0, 0.0),
            ],
        ),
        chain(
            "b",
            &joints,
            vec![
                base,
                fixed(1.0, 0.0, 0.0),
                joint(JointKind::Revolute, 1, [0., 0., 1.], 1.0),
                joint(JointKind::Prismatic, 2, [1., 0., 0.], 3.0),
            ],
        ),
    ];
    let clearance = geometry(&chains, &[0.0, 0.0, 0.0], 0.0, 0.1);
    let model = ClearanceStepper::new(clearance, &chains, &joints, None).unwrap();
    let row = &model.rows[0];
    assert_eq!(row.travel(&[0., 0., 0.], &[3., 0., 0.]), 0.0);
    // The driven rotation on a contributes 2*(0.5+0.1), the rotation
    // above b's extended slide contributes (3*2+0.1).
    assert!((row.travel(&[0., 0., 2.], &[0., 1., 2.]) - 7.3).abs() < 1e-10);
    for i in 0..21 {
        let q = [0.13 * i as f64, -0.23 * i as f64, 0.11 * i as f64];
        let at = model.pose(&q, vec![f64::NEG_INFINITY]).unwrap();
        let reference = frames(&chains, &q);
        for link in &chains {
            assert!((at.transforms[&link.tip] - reference[&link.tip]).norm() < 1e-12);
        }
        let w = model.signed_witness(0, &at.transforms).unwrap();
        let g = model.gradient(row, &at, &w, &[true; 3]);
        for j in 0..3 {
            let mut lo = q;
            lo[j] -= 1e-6;
            let mut hi = q;
            hi[j] += 1e-6;
            let margin =
                |q: &[f64]| model.clearance.signed_margins(&frames(&chains, q)).unwrap()[0];
            assert!((g[j] - (margin(&hi) - margin(&lo)) / 2e-6).abs() < 1e-6);
        }
    }
}

#[test]
fn recovering_rotation_cannot_deepen_a_breach_between_improving_endpoints() {
    let mut joint_limit = dof("turn");
    joint_limit.max = std::f64::consts::TAU;
    let joints = [joint_limit];
    let chains = [
        chain("a", &joints, vec![fixed(-0.0005, 0.0, 0.0)]),
        chain(
            "b",
            &joints,
            vec![
                joint(JointKind::Revolute, 0, [0.0, 0.0, 1.0], 1.0),
                fixed(0.0001, 0.0, 0.0),
            ],
        ),
    ];
    let spec: ClearanceSpec = serde_json::from_value(json!({
        "shapes":[{"link":"a", "shape":{"kind":"sphere","radius":0.001}},
                  {"link":"b", "shape":{"kind":"sphere","radius":0.00001}}],
        "pairs":[{"links":["a","b"],"gap":0.0}]
    }))
    .unwrap();
    let rest = LinkTransforms::from([
        ("a".into(), Isometry3::identity().to_homogeneous()),
        (
            "b".into(),
            Isometry3::translation(0.01, 0.0, 0.0).to_homogeneous(),
        ),
    ]);
    let clearance = Clearance::prepare(&spec, &[], &rest).unwrap();
    let signed = |q: f64| clearance.signed_margins(&frames(&chains, &[q])).unwrap()[0];
    let start = -std::f64::consts::FRAC_PI_2;
    let dest = std::f64::consts::TAU;
    let floor = signed(start);
    assert!(floor < 0.0 && signed(dest) > floor && signed(std::f64::consts::PI) < floor);
    let mut model = ClearanceStepper::new(clearance.clone(), &chains, &joints, None).unwrap();
    let sample = model.step(&[start], &[dest], &[true], KEEP).unwrap();
    assert!(sample.start_outside_limits);
    for i in 0..=200 {
        let q = start + (sample.variables[0] - start) * f64::from(i) / 200.0;
        assert!(
            signed(q) >= floor - 1e-12,
            "q {q}, margin {}, floor {floor}, {sample:?}",
            signed(q)
        );
    }
}

#[test]
fn outward_rotation_departs_contact_and_a_near_floor_start() {
    let joints = [dof("turn")];
    let chains = [
        chain("a", &joints, vec![fixed(1.0, -0.2, 0.0)]),
        chain(
            "b",
            &joints,
            vec![
                joint(JointKind::Revolute, 0, [0.0, 0.0, 1.0], 1.0),
                fixed(1.0, 0.0, 0.0),
            ],
        ),
    ];
    let clearance = geometry(&chains, &[0.5], 0.0, 0.1);
    let mut model = ClearanceStepper::new(clearance.clone(), &chains, &joints, None).unwrap();
    for start in [0.0, 1e-5] {
        let sample = model.step(&[start], &[0.1], &[true], KEEP).unwrap();
        assert!(
            sample.variables[0] > start + 0.001
                && !sample.sampled_departure
                && sample.iterations <= MAX_SUBSTEPS,
            "{sample:?}"
        );
        for i in 0..=64 {
            let q = start + (sample.variables[0] - start) * f64::from(i) / 64.0;
            assert!(clearance.signed_margins(&frames(&chains, &[q])).unwrap()[0] >= -1e-14);
        }
    }
}

#[test]
fn a_near_floor_tangent_progresses_when_gaining_the_standoff_would_move_away() {
    let (_, mut model) = plane();
    let start = [0.25001, 0.0];
    let target = [0.15, 0.001];
    let sample = model.step(&start, &target, &[true, true], KEEP).unwrap();
    assert!(sample.variables[1] > 0.0009, "{sample:?}");
    assert!(sample.variables[0] >= start[0] - 1e-14 && sample.variables[0] < 0.252);
}
