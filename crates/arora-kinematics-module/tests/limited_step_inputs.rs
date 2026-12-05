use arora_kinematics_module::{
    clearance::{Clearance, ClearanceSpec, LinkMotion, LinkTransforms},
    tracking::{constrain_step, LimitsMode, Options, Problem, TransitionConstraints},
};
use nalgebra::{DMatrix, DVector, Matrix4, Translation3};
use std::collections::BTreeMap;

type SweepBound = fn(&[f64], &[f64]) -> Option<DVector<f64>>;

struct Plane {
    variables: usize,
    mechanism: fn(&[f64]) -> DVector<f64>,
    bound: Option<SweepBound>,
}

impl Problem for Plane {
    fn variables(&self) -> usize {
        self.variables
    }
    fn bounds(&self, _: usize) -> (f64, f64) {
        (-10.0, 10.0)
    }
    fn cap(&self, _: usize, options: &Options) -> f64 {
        options.max_step
    }
    fn residual(&self, _: &[f64]) -> DVector<f64> {
        DVector::zeros(1)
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
    fn mechanism_sweep_lower_bounds(&self, from: &[f64], to: &[f64]) -> Option<DVector<f64>> {
        self.bound.and_then(|bound| bound(from, to))
    }
}

fn empty(_: &[f64]) -> DVector<f64> {
    DVector::zeros(0)
}
fn dip(x: &[f64]) -> DVector<f64> {
    let t = x[1];
    DVector::from_element(1, x[0] + 100.0 * t * (t - 0.1) * (t - 0.2))
}
fn dip_bound(from: &[f64], to: &[f64]) -> Option<DVector<f64>> {
    // On t in [0, 0.2], the magnitude of the t derivative is at most 2.
    Some(DVector::from_element(
        1,
        dip(from)[0] - (to[0] - from[0]).abs() - 2.0 * (to[1] - from[1]).abs(),
    ))
}
fn plane(variables: usize) -> Plane {
    Plane {
        variables,
        mechanism: empty,
        bound: None,
    }
}

fn spheres(
    radius: f64,
    fixed_x: f64,
    moving: impl Fn(&[f64]) -> (f64, f64),
) -> (Clearance, impl Fn(&[f64]) -> LinkTransforms) {
    let spec: ClearanceSpec = serde_json::from_value(serde_json::json!({
        "shapes": [
            {"link":"fixed", "shape":{"kind":"sphere", "radius":radius}},
            {"link":"moving", "shape":{"kind":"sphere", "radius":radius}}
        ],
        "pairs": [{"links":["fixed", "moving"], "gap":0.0}]
    }))
    .unwrap();
    let transforms = move |x: &[f64]| {
        let (px, py) = moving(x);
        BTreeMap::from([
            (
                "fixed".into(),
                Translation3::new(fixed_x, 0.0, 0.0).to_homogeneous(),
            ),
            (
                "moving".into(),
                Translation3::new(px, py, 0.0).to_homogeneous(),
            ),
        ])
    };
    let clearance = Clearance::prepare(
        &spec,
        &[],
        &BTreeMap::from([
            ("fixed".into(), Matrix4::identity()),
            (
                "moving".into(),
                Translation3::new(3.0, 0.0, 0.0).to_homogeneous(),
            ),
        ]),
    )
    .unwrap();
    (clearance, transforms)
}

#[test]
fn circular_move_stops_before_intermediate_collision() {
    let (clearance, transforms) = spheres(0.1, -1.0, |x| (x[0].cos(), x[0].sin()));
    let margin = |x: &[f64]| clearance.signed_margins(&transforms(x)).unwrap();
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
            .swept_lower_bounds(&transforms(from), &motion)
            .ok()
    };
    let start = [-0.5];
    let end = [std::f64::consts::TAU - 0.5];
    assert!(margin(&start)[0] > 0.0 && margin(&end)[0] > 0.0);
    assert!(margin(&[std::f64::consts::PI])[0] < 0.0);
    let result = constrain_step(
        &plane(1),
        &start,
        &end,
        LimitsMode::KeepWithinLimits,
        TransitionConstraints {
            declared: Some(&margin),
            declared_lower_bounds: Some(&bound),
            declared_signed: true,
            ..Default::default()
        },
    )
    .unwrap();
    eprintln!("circular: {result:?}");
    let crossing = std::f64::consts::PI - 2.0 * 0.1_f64.asin();
    assert!(result.variables[0] <= crossing + 1e-9, "{result:?}");
}

#[test]
fn declared_margin_stops_before_intermediate_dip() {
    let start = [0.01, 0.0];
    let end = [0.01, 0.2];
    assert!(dip(&start)[0] > 0.0 && dip(&end)[0] > 0.0 && dip(&[0.01, 0.15])[0] < 0.0);
    let result = constrain_step(
        &plane(2),
        &start,
        &end,
        LimitsMode::KeepWithinLimits,
        TransitionConstraints {
            declared: Some(&dip),
            declared_lower_bounds: Some(&dip_bound),
            ..Default::default()
        },
    )
    .unwrap();
    eprintln!("declared dip: {result:?}");
    assert!(
        dip(&result.variables)[0] >= -1e-9 && result.variables[1] < 0.15,
        "{result:?}"
    );
}

#[test]
fn mechanism_margin_stops_before_intermediate_dip_in_both_modes() {
    let problem = Plane {
        variables: 2,
        mechanism: dip,
        bound: Some(dip_bound),
    };
    for mode in [LimitsMode::KeepWithinLimits, LimitsMode::ReportOnly] {
        let result = constrain_step(
            &problem,
            &[0.01, 0.0],
            &[0.01, 0.2],
            mode,
            TransitionConstraints::default(),
        )
        .unwrap();
        eprintln!("mechanism dip {mode:?}: {result:?}");
        assert!(
            dip(&result.variables)[0] >= -1e-9 && result.variables[1] < 0.15,
            "{mode:?}: {result:?}"
        );
    }
}

#[test]
fn overlapping_start_cannot_move_deeper() {
    let (clearance, transforms) = spheres(0.125, 0.0, |x| (x[0], x[1]));
    let margin = |x: &[f64]| clearance.signed_margins(&transforms(x)).unwrap();
    let bound = |from: &[f64], to: &[f64]| {
        let motion = BTreeMap::from([
            ("fixed".into(), LinkMotion::default()),
            (
                "moving".into(),
                LinkMotion {
                    translation: ((to[0] - from[0]).powi(2) + (to[1] - from[1]).powi(2)).sqrt(),
                    rotation: 0.0,
                },
            ),
        ]);
        clearance
            .swept_lower_bounds(&transforms(from), &motion)
            .ok()
    };
    let start = [0.2, 0.0];
    let result = constrain_step(
        &plane(2),
        &start,
        &[0.05, 0.0],
        LimitsMode::KeepWithinLimits,
        TransitionConstraints {
            declared: Some(&margin),
            declared_lower_bounds: Some(&bound),
            declared_signed: true,
            ..Default::default()
        },
    )
    .unwrap();
    eprintln!("overlap: {result:?}");
    assert!(
        margin(&result.variables)[0] >= margin(&start)[0] - 1e-9,
        "{result:?}"
    );
}
