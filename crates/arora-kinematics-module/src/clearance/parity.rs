//! Parity of the parry-backed distance with the reference GJK over random
//! shape pairs and placements, and the timing of both.

use std::hint::black_box;
use std::time::Instant;

use nalgebra::{Matrix4, Translation3, UnitQuaternion, Vector3};

use super::{placed_plane, reference, Collider, Shape, GJK_TOLERANCE};

/// A small deterministic generator, so a failure reproduces.
pub(super) struct Random(pub(super) u64);

impl Random {
    pub(super) fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(super) fn uniform(&mut self, low: f64, high: f64) -> f64 {
        low + (high - low) * (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub(super) fn unit(&mut self) -> Vector3<f64> {
        loop {
            let v = Vector3::new(
                self.uniform(-1.0, 1.0),
                self.uniform(-1.0, 1.0),
                self.uniform(-1.0, 1.0),
            );
            let norm = v.norm();
            if (0.1..=1.0).contains(&norm) {
                return v / norm;
            }
        }
    }

    pub(super) fn rotation(&mut self) -> UnitQuaternion<f64> {
        UnitQuaternion::from_scaled_axis(self.unit() * self.uniform(0.0, std::f64::consts::PI))
    }

    pub(super) fn point(&mut self, half: f64) -> [f64; 3] {
        [
            self.uniform(-half, half),
            self.uniform(-half, half),
            self.uniform(-half, half),
        ]
    }

    /// A shape of the given kind with robot-scale dimensions. One hull in
    /// five spans no volume: a segment or a flat polygon.
    pub(super) fn shape(&mut self, kind: usize) -> Shape {
        match kind {
            0 => Shape::Box {
                half_extents: [
                    self.uniform(0.005, 0.15),
                    self.uniform(0.005, 0.15),
                    self.uniform(0.005, 0.15),
                ],
            },
            1 => Shape::Cylinder {
                radius: self.uniform(0.005, 0.1),
                half_length: self.uniform(0.002, 0.15),
            },
            2 => Shape::Sphere {
                radius: self.uniform(0.005, 0.1),
            },
            3 => Shape::Capsule {
                radius: self.uniform(0.005, 0.08),
                half_length: self.uniform(0.0, 0.15),
            },
            _ => {
                let points = match self.next() % 10 {
                    0 => vec![self.point(0.1), self.point(0.1)],
                    1 => {
                        let rotation = self.rotation();
                        (0..3 + self.next() % 4)
                            .map(|_| {
                                let [x, y, _] = self.point(0.1);
                                (rotation * Vector3::new(x, y, 0.0)).into()
                            })
                            .collect()
                    }
                    _ => (0..4 + self.next() % 12).map(|_| self.point(0.1)).collect(),
                };
                Shape::ConvexHull { points }
            }
        }
    }
}

const KINDS: [&str; 5] = ["box", "cylinder", "sphere", "capsule", "hull"];

pub(super) fn placed(rotation: UnitQuaternion<f64>, offset: Vector3<f64>) -> Matrix4<f64> {
    Translation3::from(offset).to_homogeneous() * rotation.to_homogeneous()
}

/// Move the second shape along `direction` until the parry distance falls
/// within `[low, high]`. The distance of two convex shapes is convex along a
/// line of translations, so bisection between an overlap and a separation
/// finds it.
fn place_at(
    a: &Collider,
    frame_from_a: &Matrix4<f64>,
    b: &Collider,
    rotation: UnitQuaternion<f64>,
    start: Vector3<f64>,
    direction: Vector3<f64>,
    target: f64,
) -> Matrix4<f64> {
    let separation =
        |t: f64| placed_plane(a, frame_from_a, b, &placed(rotation, start + direction * t)).margin;
    let (mut near, mut far) = (0.0, 1.0);
    while separation(far) < target {
        far *= 2.0;
    }
    for _ in 0..80 {
        let middle = 0.5 * (near + far);
        if separation(middle) < target {
            near = middle;
        } else {
            far = middle;
        }
    }
    placed(rotation, start + direction * far)
}

/// The shapes and placements a parity run draws from.
struct Range {
    seed: u64,
    /// Greatest distance of the first shape from the origin, in metres.
    reach: f64,
    /// Log-uniform bounds on a factor applied to every shape's dimensions.
    size: (f64, f64),
    /// Whether half of the boxes get one half extent under 2.5 mm.
    thin: bool,
    /// Greatest relative scaling of a transform's rotation, keeping its
    /// rotation defect within the rigidity tolerance.
    stretch: f64,
}

fn scaled(shape: Shape, factor: f64) -> Shape {
    match shape {
        Shape::Box { half_extents } => Shape::Box {
            half_extents: half_extents.map(|e| e * factor),
        },
        Shape::Cylinder {
            radius,
            half_length,
        } => Shape::Cylinder {
            radius: radius * factor,
            half_length: half_length * factor,
        },
        Shape::Sphere { radius } => Shape::Sphere {
            radius: radius * factor,
        },
        Shape::Capsule {
            radius,
            half_length,
        } => Shape::Capsule {
            radius: radius * factor,
            half_length: half_length * factor,
        },
        Shape::ConvexHull { points } => Shape::ConvexHull {
            points: points.iter().map(|p| p.map(|x| x * factor)).collect(),
        },
    }
}

impl Range {
    fn shape(&self, random: &mut Random, kind: usize) -> Shape {
        let mut shape = random.shape(kind);
        if self.size != (1.0, 1.0) {
            let factor = random.uniform(self.size.0.ln(), self.size.1.ln()).exp();
            shape = scaled(shape, factor);
        }
        if let Shape::Box { half_extents } = &mut shape {
            if self.thin && random.next().is_multiple_of(2) {
                half_extents[(random.next() % 3) as usize] = random.uniform(1e-4, 2.5e-3);
            }
        }
        shape
    }

    fn stretched(&self, random: &mut Random, mut frame: Matrix4<f64>) -> Matrix4<f64> {
        if self.stretch > 0.0 {
            let factor = 1.0 + random.uniform(-self.stretch, self.stretch);
            frame.fixed_view_mut::<3, 3>(0, 0).scale_mut(factor);
        }
        frame
    }
}

#[test]
fn parry_distance_agrees_with_the_reference_gjk() {
    parity(&Range {
        seed: 0x5EED_C1EA_5A1C,
        reach: 0.5,
        size: (1.0, 1.0),
        thin: false,
        stretch: 0.0,
    });
}

/// Far from the origin, thin boxes, shapes up to a few metres, and
/// transforms at the edge of the rigidity tolerance.
#[test]
fn parry_distance_agrees_with_the_reference_gjk_at_large_and_near_rigid_placements() {
    parity(&Range {
        seed: 0x0B16_5CA1,
        reach: 1e3,
        size: (0.03, 30.0),
        thin: true,
        stretch: 2.8e-7,
    });
}

/// A box whose transform scales its rotation by 1 - 2.8e-7, inside the
/// rigidity tolerance, against every shape kind: each upper bound is still
/// the distance between points of the declared shapes, so never below the
/// reference's lower bound.
#[test]
fn near_rigid_upper_bound_never_falls_below_the_reference_lower_bound() {
    let mut random = Random(0x0057_2E7C);
    let shape_a = Shape::Box {
        half_extents: [1.0, 0.5, 0.8],
    };
    let a = Collider::new(&shape_a);
    for case in 0..2000 {
        let shape_b = random.shape(case % KINDS.len());
        let b = Collider::new(&shape_b);
        let mut frame_from_a = placed(random.rotation(), Vector3::from(random.point(0.5)));
        frame_from_a
            .fixed_view_mut::<3, 3>(0, 0)
            .scale_mut(1.0 - 2.8e-7);
        let start = frame_from_a.fixed_view::<3, 1>(0, 3).into_owned();
        let target = 10f64.powf(random.uniform(-9.0, -2.0));
        let (rotation, direction) = (random.rotation(), random.unit());
        let frame_from_b = place_at(&a, &frame_from_a, &b, rotation, start, direction, target);
        let old = reference::separating_plane(&shape_a, &frame_from_a, &shape_b, &frame_from_b);
        let new = placed_plane(&a, &frame_from_a, &b, &frame_from_b);
        assert!(
            new.distance_upper + 1e-14 >= old.margin,
            "case {case}, {shape_b:?}: upper {:e} below reference lower {:e}",
            new.distance_upper,
            old.margin
        );
    }
}

fn parity(range: &Range) {
    let mut random = Random(range.seed);
    let mut largest = (0.0, String::new());
    let mut counts = [0usize; 3];
    let mut loosest = [0.0f64; 2];
    let mut tests = 0;
    for (kind_a, name_a) in KINDS.iter().enumerate() {
        for (kind_b, name_b) in KINDS.iter().enumerate() {
            for case in 0..160 {
                let shape_a = range.shape(&mut random, kind_a);
                let shape_b = range.shape(&mut random, kind_b);
                let (a, b) = (Collider::new(&shape_a), Collider::new(&shape_b));
                let frame_from_a =
                    placed(random.rotation(), Vector3::from(random.point(range.reach)));
                let frame_from_a = range.stretched(&mut random, frame_from_a);
                let rotation = random.rotation();
                let direction = random.unit();
                let start = frame_from_a.fixed_view::<3, 1>(0, 3).into_owned();
                let frame_from_b = match case % 4 {
                    // Overlapping: anywhere up to a fraction of the reach.
                    0 => placed(
                        rotation,
                        start + direction * random.uniform(0.0, 0.5) * shape_a.radius(),
                    ),
                    // Nearly touching, from 1e-9 m to 1 mm apart.
                    1 => {
                        let target = 10f64.powf(random.uniform(-9.0, -3.0));
                        place_at(&a, &frame_from_a, &b, rotation, start, direction, target)
                    }
                    // Separated, by up to half a metre.
                    _ => placed(
                        rotation,
                        start
                            + direction
                                * (shape_a.radius() + shape_b.radius() + random.uniform(0.0, 0.5)),
                    ),
                };
                let frame_from_b = range.stretched(&mut random, frame_from_b);
                let magnitude = start.norm() + shape_a.radius() + shape_b.radius() + 1.0;
                let rounding = 1e-14 * magnitude;
                let old =
                    reference::separating_plane(&shape_a, &frame_from_a, &shape_b, &frame_from_b);
                let new = placed_plane(&a, &frame_from_a, &b, &frame_from_b);
                assert!(old.margin.is_finite() && new.margin.is_finite());
                let label = format!(
                    "{} against {}, case {case}: reference {:e} (upper {:e}), parry {:e} (upper {:e})",
                    name_a, name_b, old.margin, old.distance_upper, new.margin,
                    new.distance_upper
                );
                // Each upper bound is the distance between a point of each
                // shape, so a valid lower bound cannot exceed either.
                let upper = old.distance_upper.min(new.distance_upper);
                assert!(
                    new.margin <= upper + rounding,
                    "lower bound above a distance: {label}"
                );
                // Parry's upper bound is also a distance between points of
                // the declared shapes, so no valid lower bound exceeds it.
                assert!(
                    new.distance_upper + rounding >= old.margin,
                    "upper bound below the reference lower bound: {label}"
                );
                // Both lower bounds sit within the tolerance below the true
                // distance, which lies between the larger lower bound and
                // the smaller upper bound.
                assert!(
                    upper - new.margin <= GJK_TOLERANCE,
                    "parry bound too loose: {label}"
                );
                loosest[0] = loosest[0].max(upper - old.margin);
                loosest[1] = loosest[1].max(upper - new.margin);
                let difference = (new.margin - old.margin).abs();
                assert!(difference <= GJK_TOLERANCE, "disagreement: {label}");
                if difference > largest.0 {
                    largest = (difference, label);
                }
                counts[match (old.margin, upper) {
                    (_, 0.0) => 0,
                    (margin, _) if margin < 1e-3 => 1,
                    _ => 2,
                }] += 1;
                tests += 1;
            }
        }
    }
    println!(
        "reach {} m: {tests} pairs: {} touching or overlapping, {} within 1 mm, {} farther; \
         largest difference {:e} m ({}); largest gap below the smaller upper \
         bound: reference {:e} m, parry {:e} m",
        range.reach, counts[0], counts[1], counts[2], largest.0, largest.1, loosest[0], loosest[1]
    );
}

/// Run with `cargo test --release -p arora-kinematics-module parity_timing
/// -- --ignored --nocapture`.
#[test]
#[ignore = "timing, not a check"]
fn parity_timing() {
    let mut random = Random(0x0711_11E5);
    let hull = |random: &mut Random| Shape::ConvexHull {
        points: (0..12).map(|_| random.point(0.08)).collect(),
    };
    let cases: [(&str, Shape, Shape); 4] = [
        ("box-box", random.shape(0), random.shape(0)),
        ("cylinder-box", random.shape(1), random.shape(0)),
        ("capsule-capsule", random.shape(3), random.shape(3)),
        ("hull-hull", hull(&mut random), hull(&mut random)),
    ];
    for (name, shape_a, shape_b) in cases {
        let (a, b) = (Collider::new(&shape_a), Collider::new(&shape_b));
        let frame_from_a = Matrix4::identity();
        let poses: Vec<_> = (0..256)
            .map(|index| {
                let rotation = random.rotation();
                let direction = random.unit();
                if index % 2 == 0 {
                    let target = 10f64.powf(random.uniform(-6.0, -2.0));
                    place_at(
                        &a,
                        &frame_from_a,
                        &b,
                        rotation,
                        Vector3::zeros(),
                        direction,
                        target,
                    )
                } else {
                    placed(
                        rotation,
                        direction * (shape_a.radius() + shape_b.radius()) * 1.5,
                    )
                }
            })
            .collect();
        let rounds = 200;
        let time = |query: &dyn Fn(&Matrix4<f64>) -> f64| {
            let start = Instant::now();
            for _ in 0..rounds {
                for pose in &poses {
                    black_box(query(black_box(pose)));
                }
            }
            start.elapsed().as_secs_f64() * 1e9 / (rounds * poses.len()) as f64
        };
        let old = time(&|pose| {
            reference::separating_plane(&shape_a, &frame_from_a, &shape_b, pose).margin
        });
        let prepared = time(&|pose| placed_plane(&a, &frame_from_a, &b, pose).margin);
        let rebuilt = time(&|pose| {
            placed_plane(
                &Collider::new(&shape_a),
                &frame_from_a,
                &Collider::new(&shape_b),
                pose,
            )
            .margin
        });
        println!(
            "{name:16} reference {old:8.0} ns   parry prepared {prepared:8.0} ns   \
             parry rebuilt per call {rebuilt:8.0} ns"
        );
    }
}

/// A cylinder against four fixed plates, two discs and two boxes, at poses
/// that change slightly between calls: the full evaluation, and a screen
/// that only bounds each plate along the separating direction of the
/// previous call. Run as [`parity_timing`] is.
#[test]
#[ignore = "timing, not a check"]
fn plate_screen_timing() {
    let mut random = Random(0x00B1_A7E5);
    let cylinder = Shape::Cylinder {
        radius: 0.05,
        half_length: 0.04,
    };
    let plates = [
        (
            Shape::Cylinder {
                radius: 0.09,
                half_length: 0.002,
            },
            Vector3::new(0.0, 0.0, -0.06),
        ),
        (
            Shape::Cylinder {
                radius: 0.09,
                half_length: 0.002,
            },
            Vector3::new(0.0, 0.0, 0.06),
        ),
        (
            Shape::Box {
                half_extents: [0.002, 0.08, 0.08],
            },
            Vector3::new(0.07, 0.0, 0.0),
        ),
        (
            Shape::Box {
                half_extents: [0.002, 0.08, 0.08],
            },
            Vector3::new(-0.07, 0.0, 0.0),
        ),
    ];
    let head = Collider::new(&cylinder);
    let fixed: Vec<_> = plates
        .iter()
        .map(|(shape, at)| {
            (
                Collider::new(shape),
                placed(UnitQuaternion::identity(), *at),
            )
        })
        .collect();
    let mut previous = Matrix4::identity();
    let poses: Vec<_> = (0..2000)
        .map(|_| {
            let step = placed(
                UnitQuaternion::from_scaled_axis(random.unit() * 0.002),
                random.unit() * 0.0002,
            );
            let next = step * previous;
            // Stay near the centre, clear of every plate.
            previous = if next.fixed_view::<3, 1>(0, 3).norm() < 0.004 {
                next
            } else {
                Matrix4::identity()
            };
            previous
        })
        .collect();
    let full = {
        let start = Instant::now();
        for pose in &poses {
            let smallest = fixed
                .iter()
                .map(|(plate, at)| placed_plane(&head, pose, plate, at).margin)
                .fold(f64::INFINITY, f64::min);
            black_box(smallest);
        }
        start.elapsed().as_secs_f64() * 1e9 / poses.len() as f64
    };
    let mut normals: Vec<_> = fixed
        .iter()
        .map(|(plate, at)| placed_plane(&head, &poses[0], plate, at).normal)
        .collect();
    let mut fallbacks = 0usize;
    let floor = 0.003;
    let screened = {
        let start = Instant::now();
        for pose in &poses {
            for ((plate, at), normal) in fixed.iter().zip(&mut normals) {
                let bound = normal.dot(
                    &(super::placed_support(&cylinder, pose, -*normal)
                        - super::placed_support(&plate.shape, at, *normal)),
                );
                if bound < floor {
                    fallbacks += 1;
                    let fresh = placed_plane(&head, pose, plate, at);
                    *normal = fresh.normal;
                    black_box(fresh.margin);
                }
            }
        }
        start.elapsed().as_secs_f64() * 1e9 / poses.len() as f64
    };
    println!(
        "cylinder against four plates: full {full:.0} ns per pose, screened {screened:.0} ns \
         per pose ({fallbacks} of {} plate checks fell back to the query)",
        4 * poses.len()
    );
}
