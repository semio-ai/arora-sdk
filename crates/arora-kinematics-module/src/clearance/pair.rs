//! Distance between one moving and one fixed rigid link, each made of convex
//! pieces, for bursts of queries at slowly changing poses.
//!
//! A [`PreparedPair`] holds the pieces, built once, and is shared behind
//! `&self`. Each caller keeps a [`PairCache`] of the last separating direction
//! of every piece pair. The supporting planes normal to any direction bound a
//! pair's separation from below, so a cached direction answers most queries
//! with two support points per pair. A stale, zero or non-finite direction
//! only costs the full query, never a wrong answer.

use anyhow::{ensure, Result};
use nalgebra::{Matrix4, Vector3};

use super::{
    mirrored, placed_plane, placed_support, rigid_transform, rotation_defect, Collider, Shape,
};

#[derive(Clone, Debug)]
struct Piece {
    collider: Collider,
    link_from_shape: Matrix4<f64>,
}

/// The convex pieces of one rigid link, each placed in the link's frame.
#[derive(Clone, Debug)]
pub struct LinkGeometry {
    pieces: Vec<Piece>,
    /// The radius of a ball about the link's origin enclosing every piece.
    reach: f64,
}

impl LinkGeometry {
    /// Prepare pieces given as shapes and their shape-to-link rigid
    /// transforms. Returns an error for no pieces, invalid shapes or
    /// non-rigid transforms.
    pub fn new(pieces: impl IntoIterator<Item = (Shape, Matrix4<f64>)>) -> Result<Self> {
        let pieces = pieces
            .into_iter()
            .map(|(shape, link_from_shape)| {
                ensure!(
                    !mirrored(&link_from_shape),
                    "mirrored link piece {shape:?}: orientation-reversing transforms are not supported"
                );
                ensure!(
                    shape.is_valid() && rigid_transform(&link_from_shape),
                    "invalid link piece {shape:?}"
                );
                Ok(Piece {
                    collider: Collider::new(&shape),
                    link_from_shape,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        ensure!(!pieces.is_empty(), "a link needs at least one piece");
        let reach = pieces
            .iter()
            .map(|piece| {
                piece.link_from_shape.fixed_view::<3, 1>(0, 3).norm()
                    + (1.0 + rotation_defect(&piece.link_from_shape)).sqrt()
                        * piece.collider.shape.radius()
            })
            .fold(0.0, f64::max);
        ensure!(
            reach.is_finite(),
            "link pieces too far from the link's origin"
        );
        Ok(Self { pieces, reach })
    }

    /// The number of pieces.
    pub fn len(&self) -> usize {
        self.pieces.len()
    }

    /// Always false: a link has at least one piece.
    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }
}

/// A moving link and a fixed link whose separation is queried repeatedly.
#[derive(Clone, Debug)]
pub struct PreparedPair {
    moving: LinkGeometry,
    fixed: LinkGeometry,
}

/// The last separating direction of every piece pair of a [`PreparedPair`],
/// owned by the caller. A default cache works with any pair; it is sized on
/// first use, the only time a query allocates.
#[derive(Clone, Debug, Default)]
pub struct PairCache {
    directions: Vec<Vector3<f64>>,
    bounds: Vec<f64>,
    /// Piece-pair checks the cached direction settled, and those that took
    /// the full query.
    screened: u64,
    queried: u64,
}

impl PairCache {
    /// Of the piece-pair checks since the cache was made, how many its
    /// directions settled and how many needed the full query.
    pub fn counts(&self) -> (u64, u64) {
        (self.screened, self.queried)
    }
}

impl PreparedPair {
    /// Pair a moving link with a fixed one.
    pub fn new(moving: LinkGeometry, fixed: LinkGeometry) -> Self {
        Self { moving, fixed }
    }

    /// Whether the smallest separation over all piece pairs is at least
    /// `floor`, in metres. Yes is answered only from lower bounds, so it is
    /// never wrong beyond rounding. Each piece pair is first bounded along its
    /// cached direction; one bounded below `floor` is queried in full, its
    /// direction refreshed, and a full bound below `floor` answers no at
    /// once. A separation at least [`super::GJK_TOLERANCE`] above
    /// `floor` always answers yes. Returns an error for a non-finite floor,
    /// non-rigid or mirrored poses, or a non-finite distance calculation.
    pub fn at_least(
        &self,
        frame_from_moving: &Matrix4<f64>,
        frame_from_fixed: &Matrix4<f64>,
        floor: f64,
        cache: &mut PairCache,
    ) -> Result<bool> {
        ensure!(floor.is_finite(), "non-finite clearance floor {floor}");
        self.check(frame_from_moving, frame_from_fixed, cache)?;
        let fixed_count = self.fixed.pieces.len();
        for (i, moving) in self.moving.pieces.iter().enumerate() {
            let frame_from_a = frame_from_moving * moving.link_from_shape;
            for (j, fixed) in self.fixed.pieces.iter().enumerate() {
                let frame_from_b = frame_from_fixed * fixed.link_from_shape;
                let index = i * fixed_count + j;
                let direction = &mut cache.directions[index];
                if bound_along(moving, &frame_from_a, fixed, &frame_from_b, *direction) >= floor {
                    cache.screened += 1;
                    continue;
                }
                cache.queried += 1;
                let closest = placed_plane(
                    &moving.collider,
                    &frame_from_a,
                    &fixed.collider,
                    &frame_from_b,
                );
                ensure!(closest.margin.is_finite(), "non-finite link pair distance");
                *direction = closest.normal;
                if closest.margin < floor {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// A lower bound, in metres, on the smallest separation over all piece
    /// pairs, at most [`super::GJK_TOLERANCE`] below it, and zero on overlap.
    /// A pair whose cached-direction bound is no less than the smallest
    /// separation found is not queried. Returns an error for non-rigid or
    /// mirrored poses or a non-finite distance calculation.
    pub fn distance(
        &self,
        frame_from_moving: &Matrix4<f64>,
        frame_from_fixed: &Matrix4<f64>,
        cache: &mut PairCache,
    ) -> Result<f64> {
        self.check(frame_from_moving, frame_from_fixed, cache)?;
        let fixed_count = self.fixed.pieces.len();
        let frames = |index: usize| {
            let (moving, fixed) = (
                &self.moving.pieces[index / fixed_count],
                &self.fixed.pieces[index % fixed_count],
            );
            (
                moving,
                frame_from_moving * moving.link_from_shape,
                fixed,
                frame_from_fixed * fixed.link_from_shape,
            )
        };
        // Bound every pair along its cached direction, then query the pair
        // with the smallest bound first, so the others are compared with a
        // small running minimum.
        let mut first = 0;
        for index in 0..cache.bounds.len() {
            let (moving, frame_from_a, fixed, frame_from_b) = frames(index);
            let bound = bound_along(
                moving,
                &frame_from_a,
                fixed,
                &frame_from_b,
                cache.directions[index],
            );
            cache.bounds[index] = bound;
            if bound < cache.bounds[first] {
                first = index;
            }
        }
        let mut smallest = f64::INFINITY;
        for index in std::iter::once(first).chain((0..cache.bounds.len()).filter(|&i| i != first)) {
            if cache.bounds[index] >= smallest {
                cache.screened += 1;
                continue;
            }
            cache.queried += 1;
            let (moving, frame_from_a, fixed, frame_from_b) = frames(index);
            let closest = placed_plane(
                &moving.collider,
                &frame_from_a,
                &fixed.collider,
                &frame_from_b,
            );
            ensure!(closest.margin.is_finite(), "non-finite link pair distance");
            cache.directions[index] = closest.normal;
            smallest = smallest.min(closest.margin);
        }
        Ok(smallest)
    }

    fn check(
        &self,
        frame_from_moving: &Matrix4<f64>,
        frame_from_fixed: &Matrix4<f64>,
        cache: &mut PairCache,
    ) -> Result<()> {
        ensure!(
            !mirrored(frame_from_moving) && !mirrored(frame_from_fixed),
            "mirrored link pose: orientation-reversing transforms are not supported"
        );
        ensure!(
            rigid_transform(frame_from_moving) && rigid_transform(frame_from_fixed),
            "invalid or non-rigid link pose"
        );
        // The full query rejects pieces whose separation is too large to
        // square. Every piece pair lies within this distance, so checking it
        // once holds the screened pairs to the same rule.
        let apart = (frame_from_moving.fixed_view::<3, 1>(0, 3)
            - frame_from_fixed.fixed_view::<3, 1>(0, 3))
        .norm()
            + self.moving.reach
            + self.fixed.reach;
        ensure!(
            (apart * apart).is_finite(),
            "link pair too far apart to measure"
        );
        let count = self.moving.pieces.len() * self.fixed.pieces.len();
        if cache.directions.len() != count {
            cache.directions = vec![Vector3::zeros(); count];
            cache.bounds = vec![f64::NEG_INFINITY; count];
        }
        Ok(())
    }
}

/// The gap between the two pieces' supporting planes normal to `direction`,
/// which points from the fixed piece toward the moving one. Every point of
/// each piece lies behind its plane, so this bounds the separation from below
/// for any direction. A zero or non-finite direction bounds nothing.
fn bound_along(
    moving: &Piece,
    frame_from_a: &Matrix4<f64>,
    fixed: &Piece,
    frame_from_b: &Matrix4<f64>,
    direction: Vector3<f64>,
) -> f64 {
    let length = direction.norm();
    if !(length.is_finite() && length > 0.0) {
        return f64::NEG_INFINITY;
    }
    let normal = direction / length;
    let gap = normal.dot(
        &(placed_support(&moving.collider.shape, frame_from_a, -normal)
            - placed_support(&fixed.collider.shape, frame_from_b, normal)),
    );
    if gap.is_nan() {
        f64::NEG_INFINITY
    } else {
        gap
    }
}

#[cfg(test)]
mod tests {
    use std::hint::black_box;
    use std::time::Instant;

    use nalgebra::{Matrix4, UnitQuaternion, Vector3};

    use super::super::parity::{placed, Random};
    use super::super::{placed_plane, reference, Shape, GJK_TOLERANCE};
    use super::{LinkGeometry, PairCache, PreparedPair};

    /// Rounding in a distance at this scale, far below any tolerance.
    const ROUNDING: f64 = 1e-12;

    fn at(offset: [f64; 3]) -> Matrix4<f64> {
        placed(UnitQuaternion::identity(), Vector3::from(offset))
    }

    /// A cylinder between two discs and two boxes.
    fn cylinder_and_plates() -> PreparedPair {
        let disc = Shape::Cylinder {
            radius: 0.09,
            half_length: 0.002,
        };
        let plate = Shape::Box {
            half_extents: [0.002, 0.08, 0.08],
        };
        PreparedPair::new(
            LinkGeometry::new([(
                Shape::Cylinder {
                    radius: 0.05,
                    half_length: 0.04,
                },
                Matrix4::identity(),
            )])
            .unwrap(),
            LinkGeometry::new([
                (disc.clone(), at([0.0, 0.0, -0.06])),
                (disc, at([0.0, 0.0, 0.06])),
                (plate.clone(), at([0.07, 0.0, 0.0])),
                (plate, at([-0.07, 0.0, 0.0])),
            ])
            .unwrap(),
        )
    }

    fn hull(random: &mut Random, points: usize, half: f64) -> Shape {
        Shape::ConvexHull {
            points: (0..points).map(|_| random.point(half)).collect(),
        }
    }

    /// A hull inside a shell of 24 hulls spread over a sphere.
    fn hull_and_shell(points: usize) -> PreparedPair {
        let mut random = Random(0x0005_4E11);
        let golden = std::f64::consts::PI * (3.0 - 5f64.sqrt());
        let shell = (0..24).map(|index| {
            let z = 1.0 - 2.0 * (index as f64 + 0.5) / 24.0;
            let ring = (1.0 - z * z).sqrt();
            let angle = golden * index as f64;
            let direction = Vector3::new(ring * angle.cos(), ring * angle.sin(), z);
            (
                hull(&mut random, points, 0.02),
                placed(random.rotation(), direction * 0.1),
            )
        });
        let shell: Vec<_> = shell.collect();
        PreparedPair::new(
            LinkGeometry::new([(hull(&mut random, points, 0.035), Matrix4::identity())]).unwrap(),
            LinkGeometry::new(shell).unwrap(),
        )
    }

    /// The smallest uncached lower bound over the piece pairs, and the
    /// smallest upper bound from either parry or the reference GJK, between
    /// which the true distance lies.
    fn truth(pair: &PreparedPair, moving: &Matrix4<f64>, fixed: &Matrix4<f64>) -> (f64, f64) {
        let (mut lower, mut upper) = (f64::INFINITY, f64::INFINITY);
        for a in &pair.moving.pieces {
            let frame_from_a = moving * a.link_from_shape;
            for b in &pair.fixed.pieces {
                let frame_from_b = fixed * b.link_from_shape;
                let new = placed_plane(&a.collider, &frame_from_a, &b.collider, &frame_from_b);
                let old = reference::separating_plane(
                    &a.collider.shape,
                    &frame_from_a,
                    &b.collider.shape,
                    &frame_from_b,
                );
                lower = lower.min(new.margin);
                upper = upper.min(new.distance_upper).min(old.distance_upper);
            }
        }
        (lower, upper)
    }

    /// Check both questions at one pose, over floors around the distance.
    fn check(
        pair: &PreparedPair,
        moving: &Matrix4<f64>,
        cache: &mut PairCache,
        random: &mut Random,
        label: &str,
    ) {
        let fixed = Matrix4::identity();
        let (lower, upper) = truth(pair, moving, &fixed);
        let distance = pair.distance(moving, &fixed, cache).unwrap();
        assert!(
            (distance - lower).abs() <= GJK_TOLERANCE && distance <= upper + ROUNDING,
            "{label}: distance {distance}, uncached {lower}, upper {upper}"
        );
        let floors = [
            lower - 1e-4,
            lower - 1e-6,
            lower,
            lower + 5e-6,
            upper,
            upper + 1e-9,
            lower + 1e-3,
            0.005,
            random.uniform(0.0, 0.03),
        ];
        for floor in floors {
            let yes = pair.at_least(moving, &fixed, floor, cache).unwrap();
            // Every upper bound is a distance between points of two pieces,
            // computed, like the lower bounds, to within rounding.
            assert!(
                !yes || upper + ROUNDING >= floor,
                "{label}: wrong yes, {upper} < {floor}"
            );
            assert!(
                yes || lower < floor,
                "{label}: no, but the uncached bound {lower} ≥ {floor}"
            );
        }
    }

    fn scenes() -> [(&'static str, PreparedPair, f64); 2] {
        [
            ("cylinder against plates", cylinder_and_plates(), 0.025),
            ("hull against 24 hulls", hull_and_shell(40), 0.04),
        ]
    }

    fn random_pose(random: &mut Random, reach: f64) -> Matrix4<f64> {
        placed(
            UnitQuaternion::from_scaled_axis(random.unit() * random.uniform(0.0, 0.8)),
            random.unit() * random.uniform(0.0, reach),
        )
    }

    #[test]
    fn prepared_pair_answers_match_uncached_bounds_at_random_poses() {
        let mut random = Random(0x0000_0A11);
        for (name, pair, reach) in scenes() {
            let mut cache = PairCache::default();
            for case in 0..2000 {
                let pose = random_pose(&mut random, reach);
                check(
                    &pair,
                    &pose,
                    &mut cache,
                    &mut random,
                    &format!("{name} {case}"),
                );
            }
        }
    }

    #[test]
    fn prepared_pair_answers_hold_with_a_poisoned_cache() {
        let mut random = Random(0x0BAD_CA5E);
        for (name, pair, reach) in scenes() {
            // A cache sized for another pair is resized, not trusted.
            let mut cache = PairCache::default();
            let other = PreparedPair::new(
                LinkGeometry::new([(Shape::Sphere { radius: 0.01 }, Matrix4::identity())]).unwrap(),
                LinkGeometry::new([(Shape::Sphere { radius: 0.01 }, at([1.0, 0.0, 0.0]))]).unwrap(),
            );
            other
                .distance(&Matrix4::identity(), &Matrix4::identity(), &mut cache)
                .unwrap();
            for case in 0..1000 {
                let pose = random_pose(&mut random, reach);
                pair.distance(&pose, &Matrix4::identity(), &mut cache)
                    .unwrap();
                for (direction, bound) in cache.directions.iter_mut().zip(&mut cache.bounds) {
                    *direction = match random.next() % 6 {
                        0 => random.unit(),
                        1 => Vector3::zeros(),
                        2 => Vector3::repeat(f64::NAN),
                        3 => Vector3::new(f64::INFINITY, 0.0, 1.0),
                        4 => random.unit() * 1e300,
                        _ => random.unit() * 1e-300,
                    };
                    *bound = f64::NAN;
                }
                check(
                    &pair,
                    &pose,
                    &mut cache,
                    &mut random,
                    &format!("{name} {case}"),
                );
            }
        }
    }

    fn spheres(gap: f64) -> PreparedPair {
        let sphere = Shape::Sphere { radius: 0.1 };
        PreparedPair::new(
            LinkGeometry::new([(sphere.clone(), Matrix4::identity())]).unwrap(),
            LinkGeometry::new([(sphere, at([0.2 + gap, 0.0, 0.0]))]).unwrap(),
        )
    }

    #[test]
    fn prepared_pair_normalises_a_cached_direction_before_bounding() {
        let pair = spheres(0.05);
        let mut cache = PairCache::default();
        let fixed = Matrix4::identity();
        assert!(pair.at_least(&fixed, &fixed, 0.04, &mut cache).unwrap());
        for direction in &mut cache.directions {
            *direction *= 1e6;
        }
        assert!(!pair.at_least(&fixed, &fixed, 0.1, &mut cache).unwrap());
    }

    #[test]
    fn prepared_pair_rejects_bad_floors_and_poses() {
        // Overlapping, so no floor above zero is met.
        let pair = PreparedPair::new(
            LinkGeometry::new([(Shape::Sphere { radius: 0.1 }, Matrix4::identity())]).unwrap(),
            LinkGeometry::new([(
                Shape::Box {
                    half_extents: [0.1; 3],
                },
                Matrix4::identity(),
            )])
            .unwrap(),
        );
        let mut cache = PairCache::default();
        let identity = Matrix4::identity();
        for floor in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(pair
                .at_least(&identity, &identity, floor, &mut cache)
                .is_err());
        }
        let scaled = Matrix4::new_scaling(1.1);
        let mirrored = Matrix4::from_diagonal(&nalgebra::Vector4::new(1.0, -1.0, 1.0, 1.0));
        for pose in [scaled, mirrored] {
            assert!(pair.at_least(&pose, &identity, 0.0, &mut cache).is_err());
            assert!(pair.at_least(&identity, &pose, 0.0, &mut cache).is_err());
            assert!(pair.distance(&pose, &identity, &mut cache).is_err());
        }
    }

    #[test]
    fn prepared_pair_reports_separations_too_large_to_square_as_errors() {
        // Two spheres, the fixed one 0.25 m along +X, and two fixed pieces
        // in a second pair. Directions cached at the rest pose make every
        // screened bound grow as the moving link goes toward -X.
        let identity = Matrix4::identity();
        let two = PreparedPair::new(
            LinkGeometry::new([(Shape::Sphere { radius: 0.1 }, identity)]).unwrap(),
            LinkGeometry::new([
                (Shape::Sphere { radius: 0.1 }, at([0.25, 0.0, 0.0])),
                (Shape::Sphere { radius: 0.1 }, at([0.25, 0.3, 0.0])),
            ])
            .unwrap(),
        );
        for pair in [spheres(0.05), two] {
            let mut cache = PairCache::default();
            pair.distance(&identity, &identity, &mut cache).unwrap();
            let cases = [
                (at([-1e160, 0.0, 0.0]), identity),
                (at([-1e308, 0.0, 0.0]), at([1e308, 0.0, 0.0])),
            ];
            for (moving, fixed) in cases {
                let mut warm = cache.clone();
                let answer = pair.at_least(&moving, &fixed, 0.001, &mut warm);
                assert!(answer.is_err(), "at least: {answer:?}");
                let mut warm = cache.clone();
                let answer = pair.distance(&moving, &fixed, &mut warm);
                assert!(answer.is_err(), "distance: {answer:?}");
            }
        }
    }

    #[test]
    fn link_geometry_rejects_empty_invalid_and_non_rigid_pieces() {
        let sphere = Shape::Sphere { radius: 0.1 };
        assert!(LinkGeometry::new([]).is_err());
        assert!(
            LinkGeometry::new([(Shape::Sphere { radius: -0.1 }, Matrix4::identity())]).is_err()
        );
        assert!(
            LinkGeometry::new([(Shape::ConvexHull { points: vec![] }, Matrix4::identity())])
                .is_err()
        );
        assert!(LinkGeometry::new([(sphere.clone(), Matrix4::new_scaling(0.5))]).is_err());
        let mirrored = Matrix4::from_diagonal(&nalgebra::Vector4::new(-1.0, 1.0, 1.0, 1.0));
        assert!(LinkGeometry::new([(sphere.clone(), mirrored)]).is_err());
        let geometry = LinkGeometry::new([(sphere, Matrix4::identity())]).unwrap();
        assert_eq!((geometry.len(), geometry.is_empty()), (1, false));
    }

    /// A smooth path of poses, `step` apart in time.
    fn path(reach: f64, turn: f64, step: f64, count: usize) -> Vec<Matrix4<f64>> {
        (0..count)
            .map(|index| {
                let t = index as f64 * step;
                placed(
                    UnitQuaternion::from_scaled_axis(
                        Vector3::new((0.5 * t).sin(), (0.9 * t).cos(), (1.1 * t).sin()) * turn,
                    ),
                    Vector3::new(t.sin(), (1.3 * t).sin(), (0.7 * t).sin()) * reach,
                )
            })
            .collect()
    }

    #[test]
    fn prepared_pair_follows_a_slowly_varying_path() {
        let floor = 0.005;
        for (name, pair, reach) in scenes() {
            let (mut distance_cache, mut floor_cache) =
                (PairCache::default(), PairCache::default());
            for (index, pose) in path(0.6 * reach, 0.3, 0.002, 3000).iter().enumerate() {
                let (lower, upper) = truth(&pair, pose, &Matrix4::identity());
                let distance = pair
                    .distance(pose, &Matrix4::identity(), &mut distance_cache)
                    .unwrap();
                assert!(
                    (distance - lower).abs() <= GJK_TOLERANCE && distance <= upper + ROUNDING,
                    "{name} {index}: distance {distance}, uncached {lower}"
                );
                let yes = pair
                    .at_least(pose, &Matrix4::identity(), floor, &mut floor_cache)
                    .unwrap();
                // A cached direction can settle a pair whose uncached bound
                // sits just under the floor, but never one apart less than it.
                assert!(
                    yes == (lower >= floor)
                        || (yes && upper + ROUNDING >= floor && floor - lower <= GJK_TOLERANCE),
                    "{name} {index}: answered {yes}, uncached bound {lower}, upper {upper}"
                );
            }
            let (screened, queried) = distance_cache.counts();
            assert!(
                screened > queried,
                "{name}: {screened} screened, {queried} queried"
            );
        }
    }

    /// Run with `cargo test --release -p arora-kinematics-module
    /// prepared_pair_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing, not a check"]
    fn prepared_pair_timing() {
        let floor = 0.005;
        for (name, pair, reach, turn) in [
            (
                "cylinder against four plates",
                cylinder_and_plates(),
                0.0105,
                0.07,
            ),
            (
                "40-point hull against 24 hulls",
                hull_and_shell(40),
                0.02,
                0.3,
            ),
        ] {
            let fixed = Matrix4::identity();
            let poses = path(reach, turn, 0.001, 20_000);
            let truths: Vec<_> = poses
                .iter()
                .map(|pose| truth(&pair, pose, &fixed).0)
                .collect();
            let share = |low: f64, high: f64| {
                truths.iter().filter(|&&d| (low..high).contains(&d)).count() as f64
                    / truths.len() as f64
                    * 100.0
            };
            let time = |query: &mut dyn FnMut(&Matrix4<f64>)| {
                let start = Instant::now();
                for pose in &poses {
                    query(black_box(pose));
                }
                start.elapsed().as_secs_f64() * 1e9 / poses.len() as f64
            };
            let mut cache = PairCache::default();
            let floor_ns = time(&mut |pose| {
                black_box(pair.at_least(pose, &fixed, floor, &mut cache).unwrap());
            });
            let (floor_screened, floor_queried) = cache.counts();
            let mut cache = PairCache::default();
            let distance_ns = time(&mut |pose| {
                black_box(pair.distance(pose, &fixed, &mut cache).unwrap());
            });
            let (distance_screened, distance_queried) = cache.counts();
            let uncached_ns = time(&mut |pose| {
                black_box(truth_lower(&pair, pose, &fixed));
            });
            let rate =
                |screened: u64, queried: u64| 100.0 * screened as f64 / (screened + queried) as f64;
            println!(
                "{name}: clear under 5 mm {:.0}%, 5 to 30 mm {:.0}%, over 30 mm {:.0}%\n  \
                 at least 5 mm: {floor_ns:.0} ns per call, {:.1}% of pair checks screened\n  \
                 distance: {distance_ns:.0} ns per call, {:.1}% of pairs screened\n  \
                 every pair queried: {uncached_ns:.0} ns per call",
                share(f64::NEG_INFINITY, 0.005),
                share(0.005, 0.03),
                share(0.03, f64::INFINITY),
                rate(floor_screened, floor_queried),
                rate(distance_screened, distance_queried),
            );
        }
    }

    fn truth_lower(pair: &PreparedPair, moving: &Matrix4<f64>, fixed: &Matrix4<f64>) -> f64 {
        let mut lower = f64::INFINITY;
        for a in &pair.moving.pieces {
            let frame_from_a = moving * a.link_from_shape;
            for b in &pair.fixed.pieces {
                let frame_from_b = fixed * b.link_from_shape;
                lower = lower.min(
                    placed_plane(&a.collider, &frame_from_a, &b.collider, &frame_from_b).margin,
                );
            }
        }
        lower
    }
}
