use arora_kinematics_module::clearance::{
    Clearance, ClearanceSpec, LinkPair, LinkShape, LinkTransforms, Shape,
};
use nalgebra::Translation3;

const IDENTITY: [[f64; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

fn transforms(a: f64, b: f64) -> LinkTransforms {
    [
        (
            "a".to_owned(),
            Translation3::new(a, 0.0, 0.0).to_homogeneous(),
        ),
        (
            "b".to_owned(),
            Translation3::new(b, 0.0, 0.0).to_homogeneous(),
        ),
    ]
    .into_iter()
    .collect()
}

#[test]
fn public_clearance_reports_overlap_tangency_and_gap_breach() {
    let spec = ClearanceSpec {
        shapes: ["a", "b"]
            .into_iter()
            .map(|link| LinkShape {
                link: link.to_owned(),
                shape: Shape::Sphere { radius: 0.05 },
                link_from_shape: [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                    [0.0, 0.0, 0.0, 1.0],
                ],
            })
            .collect(),
        pairs: vec![LinkPair {
            links: ["a".to_owned(), "b".to_owned()],
            gap: 0.03,
        }],
    };
    let rest = transforms(0.0, 0.2);
    let clearance = Clearance::prepare(&spec, &[], &rest).expect("valid clearance declaration");
    assert_eq!(clearance.pairs().len(), 1);
    assert_eq!(
        clearance.pair_breach(0, &transforms(0.0, 0.05)).unwrap(),
        Some(true)
    );
    // Tangency breaches the prescribed gap, but has no overlap depth.
    assert_eq!(
        clearance
            .pair_clearance(0, &transforms(0.0, 0.1))
            .unwrap()
            .margin,
        -0.03
    );
    assert_eq!(
        clearance.pair_breach(0, &transforms(0.0, 0.1)).unwrap(),
        Some(false)
    );
    // The shapes are separated, but less than the required 0.03 m gap.
    let within_gap = clearance
        .pair_clearance(0, &transforms(0.0, 0.12))
        .unwrap()
        .margin;
    assert!((within_gap - -0.01).abs() < 1e-9);
    assert_eq!(
        clearance.pair_breach(0, &transforms(0.0, 0.12)).unwrap(),
        Some(false)
    );
}

#[test]
fn gradients_within_the_difference_step_of_contact_are_one_sided() {
    let spec = ClearanceSpec {
        shapes: ["a", "b"]
            .into_iter()
            .map(|link| LinkShape {
                link: link.to_owned(),
                shape: Shape::Sphere { radius: 0.05 },
                link_from_shape: [
                    [1.0, 0.0, 0.0, 0.0],
                    [0.0, 1.0, 0.0, 0.0],
                    [0.0, 0.0, 1.0, 0.0],
                    [0.0, 0.0, 0.0, 1.0],
                ],
            })
            .collect(),
        pairs: vec![LinkPair {
            links: ["a".to_owned(), "b".to_owned()],
            gap: 0.0,
        }],
    };
    let clearance = Clearance::prepare(&spec, &[], &transforms(0.0, 0.2)).unwrap();
    // Ten micrometres apart: a central difference of a tenth of a
    // millimetre would put the backward probe in overlap.
    let apart = 0.1 + 1e-5;
    let gradient = clearance
        .gradients(&[apart], &[0], |x| transforms(0.0, x[0]))
        .unwrap();
    assert!((gradient[(0, 0)] - 1.0).abs() < 1e-6, "{gradient}");
    // Approached from the other side, the forward probe overlaps instead.
    let gradient = clearance
        .gradients(&[-apart], &[0], |x| transforms(0.0, -x[0]))
        .unwrap();
    assert!((gradient[(0, 0)] + 1.0).abs() < 1e-6, "{gradient}");
    // Overlapping on both sides, the clamped margin has no slope.
    let gradient = clearance
        .gradients(&[0.05], &[0], |x| transforms(0.0, x[0]))
        .unwrap();
    assert_eq!(gradient[(0, 0)], 0.0);
}

#[test]
fn signed_margins_deepen_with_overlap() {
    let spec = ClearanceSpec {
        shapes: vec![
            LinkShape {
                link: "a".to_owned(),
                shape: Shape::Sphere { radius: 0.05 },
                link_from_shape: IDENTITY,
            },
            LinkShape {
                link: "b".to_owned(),
                shape: Shape::Box {
                    half_extents: [0.05, 0.05, 0.05],
                },
                link_from_shape: IDENTITY,
            },
        ],
        pairs: vec![LinkPair {
            links: ["a".to_owned(), "b".to_owned()],
            gap: 0.01,
        }],
    };
    let clearance = Clearance::prepare(&spec, &[], &transforms(0.0, 0.3)).unwrap();
    let apart = transforms(0.0, 0.2);
    assert_eq!(
        clearance.signed_margins(&apart).unwrap(),
        clearance.evaluate(&apart).unwrap()
    );
    let signed = |b: f64| clearance.signed_margins(&transforms(0.0, b)).unwrap()[0];
    // Centres 0.1 apart is contact; each millimetre closer is a millimetre
    // deeper.
    for (b, depth) in [(0.099, 0.001), (0.095, 0.005), (0.08, 0.02)] {
        assert!(
            (signed(b) - (-depth - 0.01)).abs() < 1e-6,
            "{b}: {}",
            signed(b)
        );
        assert_eq!(clearance.evaluate(&transforms(0.0, b)).unwrap()[0], -0.01);
    }
}
