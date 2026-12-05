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
        self.validate(frame_from_moving, frame_from_fixed)?;
        let count = self.moving.pieces.len() * self.fixed.pieces.len();
        if cache.directions.len() != count {
            cache.directions = vec![Vector3::zeros(); count];
            cache.bounds = vec![f64::NEG_INFINITY; count];
        }
        Ok(())
    }

    fn validate(
        &self,
        frame_from_moving: &Matrix4<f64>,
        frame_from_fixed: &Matrix4<f64>,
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
        Ok(())
    }

    /// The number of fixed pieces, the length of [`Self::piece_margins`]'
    /// readings.
    pub fn fixed_pieces(&self) -> usize {
        self.fixed.pieces.len()
    }

    /// One reading per fixed piece, in the order its [`LinkGeometry`] was
    /// built: the moving link's separation from that piece, in metres, for a
    /// constrained solver that keeps each reading above a margin. Each piece
    /// pair is read along the separating direction `cache` holds for it, and
    /// a piece's reading is the least over the moving pieces.
    ///
    /// - A positive reading is a lower bound on the separation: the gap
    ///   between the two pieces' supporting planes normal to a direction,
    ///   which no direction can place above the true separation. A stale or
    ///   wrong cached direction can only make a reading smaller.
    /// - A pair whose cached direction reads below `floor` is queried in full
    ///   and its direction refreshed, so a reading below `floor` is the full
    ///   query's lower bound, as tight as [`Self::distance`] for that piece.
    ///   The exception is `reuse`: within it of the placement where the
    ///   pair's direction was found (the largest entry of the difference of
    ///   the moving link's placement in the fixed link's frame, in metres
    ///   and rotation-matrix units), the direction is read without a query.
    ///   Readings there are the separation along one fixed direction, which
    ///   changes smoothly with the pose, so finite differences smaller than
    ///   `reuse` see one function rather than the query's own variation
    ///   between nearby poses. Zero disables it.
    /// - When a full query finds the pieces in contact, the reading is the
    ///   signed gap between their supporting planes along the pair's last
    ///   direction (before any, along the line from the fixed piece's origin
    ///   to the moving piece's), capped at zero. It is non-positive, varies
    ///   with the pose and slopes out of contact, but it is not a
    ///   penetration depth: it depends on that direction and can be far more
    ///   negative than the depth.
    /// - Readings depend only on the poses, `floor`, `reuse` and the cache's
    ///   state.
    ///
    /// Returns an error for a non-finite `floor`, a negative or non-finite
    /// `reuse`, `readings` of the wrong length, non-rigid or mirrored poses,
    /// or a non-finite distance calculation.
    pub fn piece_margins(
        &self,
        frame_from_moving: &Matrix4<f64>,
        frame_from_fixed: &Matrix4<f64>,
        floor: f64,
        reuse: f64,
        cache: &mut MarginCache,
        readings: &mut [f64],
    ) -> Result<()> {
        ensure!(floor.is_finite(), "non-finite clearance floor {floor}");
        ensure!(
            reuse.is_finite() && reuse >= 0.0,
            "invalid direction reuse distance {reuse}"
        );
        let fixed_count = self.fixed.pieces.len();
        ensure!(
            readings.len() == fixed_count,
            "{} readings for {fixed_count} fixed pieces",
            readings.len()
        );
        self.validate(frame_from_moving, frame_from_fixed)?;
        let count = self.moving.pieces.len() * fixed_count;
        if cache.directions.len() != count {
            cache.directions = vec![Vector3::zeros(); count];
            cache.found_at = vec![None; count];
        }
        let placement = rigid_inverse(frame_from_fixed) * frame_from_moving;
        readings.fill(f64::INFINITY);
        for (i, moving) in self.moving.pieces.iter().enumerate() {
            let frame_from_a = frame_from_moving * moving.link_from_shape;
            for (j, fixed) in self.fixed.pieces.iter().enumerate() {
                let frame_from_b = frame_from_fixed * fixed.link_from_shape;
                let index = i * fixed_count + j;
                let direction = cache.directions[index];
                let bound = bound_along(moving, &frame_from_a, fixed, &frame_from_b, direction);
                let near = cache.found_at[index]
                    .is_some_and(|at: Matrix4<f64>| (placement - at).amax() < reuse);
                let reading = if bound >= floor || (near && bound.is_finite()) {
                    cache.screened += 1;
                    bound
                } else {
                    cache.queried += 1;
                    let closest = placed_plane(
                        &moving.collider,
                        &frame_from_a,
                        &fixed.collider,
                        &frame_from_b,
                    );
                    ensure!(closest.margin.is_finite(), "non-finite link pair distance");
                    cache.found_at[index] = Some(placement);
                    if closest.margin > 0.0 {
                        cache.directions[index] = closest.normal;
                        closest.margin
                    } else {
                        // In contact: keep a direction that still slopes.
                        if !bound.is_finite() {
                            let between = frame_from_a.fixed_view::<3, 1>(0, 3)
                                - frame_from_b.fixed_view::<3, 1>(0, 3);
                            cache.directions[index] = if between.norm() > 0.0 {
                                between
                            } else {
                                Vector3::x()
                            };
                        }
                        let along = bound_along(
                            moving,
                            &frame_from_a,
                            fixed,
                            &frame_from_b,
                            cache.directions[index],
                        );
                        ensure!(along.is_finite(), "non-finite link pair distance");
                        along.min(0.0)
                    }
                };
                readings[j] = readings[j].min(reading);
            }
        }
        Ok(())
    }
}

/// The inverse of a rigid transform.
fn rigid_inverse(transform: &Matrix4<f64>) -> Matrix4<f64> {
    let rotation = transform.fixed_view::<3, 3>(0, 0).transpose();
    let translation = -(rotation * transform.fixed_view::<3, 1>(0, 3));
    let mut inverse = Matrix4::identity();
    inverse.fixed_view_mut::<3, 3>(0, 0).copy_from(&rotation);
    inverse.fixed_view_mut::<3, 1>(0, 3).copy_from(&translation);
    inverse
}

/// The separating direction of every piece pair of a [`PreparedPair`] that
/// [`PreparedPair::piece_margins`] last refreshed, and the placement it was
/// found at, owned by the caller. A default cache works with any pair; it
/// is sized on first use, the only time a reading allocates.
#[derive(Clone, Debug, Default)]
pub struct MarginCache {
    directions: Vec<Vector3<f64>>,
    /// The moving link's placement in the fixed link's frame when each
    /// direction was found.
    found_at: Vec<Option<Matrix4<f64>>>,
    screened: u64,
    queried: u64,
}

impl MarginCache {
    /// Of the piece-pair readings since the cache was made, how many came
    /// from a cached direction and how many needed the full query.
    pub fn counts(&self) -> (u64, u64) {
        (self.screened, self.queried)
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
    use super::{LinkGeometry, MarginCache, PairCache, PreparedPair};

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

    /// A 192-point hull among seven 48-point hulls: one along each axis
    /// direction but -Z, and one on a diagonal below.
    fn hull_and_seven() -> PreparedPair {
        let mut random = Random(0x0007_4E11);
        let directions = [
            Vector3::x(),
            -Vector3::x(),
            Vector3::y(),
            -Vector3::y(),
            Vector3::z(),
            Vector3::new(1.0, 1.0, -1.0).normalize(),
            Vector3::new(-1.0, -1.0, -1.0).normalize(),
        ];
        let around: Vec<_> = directions
            .iter()
            .map(|direction| {
                (
                    hull(&mut random, 48, 0.02),
                    placed(random.rotation(), direction * 0.1),
                )
            })
            .collect();
        PreparedPair::new(
            LinkGeometry::new([(hull(&mut random, 192, 0.035), Matrix4::identity())]).unwrap(),
            LinkGeometry::new(around).unwrap(),
        )
    }

    fn margin_scenes() -> [(&'static str, PreparedPair, f64); 2] {
        [
            ("cylinder against four plates", cylinder_and_plates(), 0.025),
            ("192-point hull against seven hulls", hull_and_seven(), 0.08),
        ]
    }

    /// Per fixed piece, the least uncached lower bound and the least upper
    /// bound from parry or the reference GJK over the moving pieces.
    fn piece_truths(pair: &PreparedPair, moving: &Matrix4<f64>) -> Vec<(f64, f64)> {
        pair.fixed
            .pieces
            .iter()
            .map(|b| {
                let (mut lower, mut upper) = (f64::INFINITY, f64::INFINITY);
                for a in &pair.moving.pieces {
                    let frame_from_a = moving * a.link_from_shape;
                    let new =
                        placed_plane(&a.collider, &frame_from_a, &b.collider, &b.link_from_shape);
                    let old = reference::separating_plane(
                        &a.collider.shape,
                        &frame_from_a,
                        &b.collider.shape,
                        &b.link_from_shape,
                    );
                    lower = lower.min(new.margin);
                    upper = upper.min(new.distance_upper).min(old.distance_upper);
                }
                (lower, upper)
            })
            .collect()
    }

    /// Read the margins with no direction reuse and check every reading
    /// against the uncached bounds for its piece.
    fn check_margins(
        pair: &PreparedPair,
        moving: &Matrix4<f64>,
        floor: f64,
        cache: &mut MarginCache,
        label: &str,
    ) {
        let mut readings = vec![0.0; pair.fixed_pieces()];
        pair.piece_margins(
            moving,
            &Matrix4::identity(),
            floor,
            0.0,
            cache,
            &mut readings,
        )
        .unwrap();
        for (index, (reading, (lower, upper))) in
            readings.iter().zip(piece_truths(pair, moving)).enumerate()
        {
            let label = format!("{label} piece {index}, floor {floor}");
            assert!(
                reading.is_finite() && *reading <= upper.max(0.0) + ROUNDING,
                "{label}: reading {reading} above upper bound {upper}"
            );
            if *reading < floor {
                // From the full query: as tight as the uncached bound, or
                // non-positive in contact.
                assert!(
                    if lower > 0.0 {
                        (reading - lower).abs() <= GJK_TOLERANCE
                    } else {
                        *reading <= 0.0
                    },
                    "{label}: reading {reading} under the floor, uncached {lower}"
                );
            }
        }
    }

    #[test]
    fn piece_margins_bound_each_piece_at_random_poses() {
        let mut random = Random(0x0000_0B11);
        for (name, pair, reach) in margin_scenes() {
            let mut cache = MarginCache::default();
            for case in 0..1500 {
                let pose = random_pose(&mut random, reach);
                for floor in [0.005, random.uniform(-0.01, 0.03), 0.0] {
                    check_margins(&pair, &pose, floor, &mut cache, &format!("{name} {case}"));
                }
            }
        }
    }

    #[test]
    fn piece_margins_hold_with_a_poisoned_cache() {
        let mut random = Random(0x0BAD_CA5F);
        for (name, pair, reach) in margin_scenes() {
            let mut cache = MarginCache::default();
            let mut readings = vec![0.0; pair.fixed_pieces()];
            for case in 0..800 {
                let pose = random_pose(&mut random, reach);
                pair.piece_margins(
                    &pose,
                    &Matrix4::identity(),
                    0.005,
                    0.0,
                    &mut cache,
                    &mut readings,
                )
                .unwrap();
                for direction in &mut cache.directions {
                    *direction = match random.next() % 7 {
                        0 => random.unit(),
                        1 => Vector3::zeros(),
                        2 => Vector3::repeat(f64::NAN),
                        3 => Vector3::new(f64::INFINITY, 0.0, 1.0),
                        4 => random.unit() * 1e300,
                        5 => *direction * 1e6,
                        _ => random.unit() * 1e-300,
                    };
                }
                for floor in [0.005, random.uniform(-0.01, 0.03)] {
                    check_margins(&pair, &pose, floor, &mut cache, &format!("{name} {case}"));
                }
            }
        }
    }

    #[test]
    fn piece_margins_query_a_stale_direction_below_the_floor() {
        // Directions cached far from the pose read low; under a floor above
        // every separation, each piece is queried and reads its distance.
        let pair = cylinder_and_plates();
        let identity = Matrix4::identity();
        let mut cache = MarginCache::default();
        let mut readings = [0.0; 4];
        let start = at([0.012, -0.01, 0.009]);
        pair.piece_margins(&start, &identity, 1.0, 0.0, &mut cache, &mut readings)
            .unwrap();
        let pose = placed(
            UnitQuaternion::from_scaled_axis(Vector3::new(0.05, -0.05, 0.3)),
            Vector3::new(-0.008, 0.006, -0.006),
        );
        pair.piece_margins(&pose, &identity, 1.0, 0.0, &mut cache, &mut readings)
            .unwrap();
        for (reading, (lower, _)) in readings.iter().zip(piece_truths(&pair, &pose)) {
            assert!(
                lower > 0.0 && (reading - lower).abs() <= GJK_TOLERANCE,
                "{reading}, uncached {lower}"
            );
        }
        assert_eq!(cache.counts(), (0, 8));
    }

    #[test]
    fn piece_margins_in_contact_are_non_positive_and_slope_with_depth() {
        let identity = Matrix4::identity();
        let mut readings = [0.0];
        // Spheres 0.2 m apart at their centres and 0.1 in radius: the gap is
        // `gap`, negative in contact. A fresh cache reads along the line
        // between the centres, a carried one along its last direction.
        let mut carried = MarginCache::default();
        let mut last = f64::INFINITY;
        for step in 0..=40 {
            let gap = 0.02 - 0.001 * step as f64;
            let pair = spheres(gap);
            pair.piece_margins(
                &identity,
                &identity,
                0.005,
                0.0,
                &mut carried,
                &mut readings,
            )
            .unwrap();
            let reading = readings[0];
            assert!(reading < last, "gap {gap}: {reading} after {last}");
            assert!(gap > 0.0 || reading <= 0.0, "gap {gap}: {reading}");
            assert!(
                (reading - gap).abs() <= GJK_TOLERANCE,
                "gap {gap}: {reading}"
            );
            last = reading;
            let mut fresh = MarginCache::default();
            pair.piece_margins(&identity, &identity, 0.005, 0.0, &mut fresh, &mut readings)
                .unwrap();
            assert!(
                (readings[0] - gap).abs() <= GJK_TOLERANCE,
                "fresh, gap {gap}"
            );
        }
        // Concentric pieces have no line between them and still read.
        let pair = spheres(-0.2);
        let mut fresh = MarginCache::default();
        pair.piece_margins(&identity, &identity, 0.005, 0.0, &mut fresh, &mut readings)
            .unwrap();
        assert!((readings[0] + 0.2).abs() <= ROUNDING, "{}", readings[0]);
        // A tilted cylinder pushed into the upper disc reads lower the deeper
        // it goes, and higher on the way back out.
        let pair = cylinder_and_plates();
        let mut cache = MarginCache::default();
        let mut readings = [0.0; 4];
        let tilt = placed(
            UnitQuaternion::from_scaled_axis(Vector3::new(0.0, 0.1, 0.0)),
            Vector3::zeros(),
        );
        let depths: Vec<f64> = (0..=40).map(|step| 0.0005 * step as f64).collect();
        for (inward, order) in [
            (true, depths.clone()),
            (false, depths.into_iter().rev().collect()),
        ] {
            let mut previous = None;
            for depth in order {
                let pose = tilt * at([0.0, 0.0, 0.012 + depth]);
                pair.piece_margins(&pose, &identity, 0.005, 0.0, &mut cache, &mut readings)
                    .unwrap();
                let reading = readings[1];
                let (lower, _) = piece_truths(&pair, &pose)[1];
                assert!(lower > 0.0 || reading <= 0.0, "depth {depth}: {reading}");
                if let Some(previous) = previous {
                    assert!(
                        if inward {
                            reading < previous
                        } else {
                            reading > previous
                        },
                        "depth {depth}: {reading} after {previous}"
                    );
                }
                previous = Some(reading);
            }
            assert!(inward == (previous.unwrap() < -0.01), "{previous:?}");
        }
    }

    #[test]
    fn piece_margins_reuse_a_direction_near_where_it_was_found() {
        // Under a floor above the separation, every reading needs a query
        // unless the pose is within `reuse` of where the direction was found.
        let pair = cylinder_and_plates();
        let identity = Matrix4::identity();
        let mut readings = [0.0; 4];
        let poses: Vec<_> = (0..50)
            .map(|step| at([0.004 + 1e-8 * step as f64, -0.003, 0.002]))
            .collect();
        let mut reusing = MarginCache::default();
        let mut querying = MarginCache::default();
        let mut previous: Option<[f64; 4]> = None;
        for pose in &poses {
            pair.piece_margins(pose, &identity, 1.0, 1e-6, &mut reusing, &mut readings)
                .unwrap();
            // Along fixed directions, a step of 1e-8 m moves each reading by
            // at most that step.
            if let Some(previous) = previous {
                for (now, before) in readings.iter().zip(previous) {
                    assert!((now - before).abs() <= 1e-8 + ROUNDING);
                }
            }
            previous = Some(readings);
            pair.piece_margins(pose, &identity, 1.0, 0.0, &mut querying, &mut readings)
                .unwrap();
        }
        assert_eq!(reusing.counts(), (4 * 49, 4));
        assert_eq!(querying.counts(), (0, 4 * 50));
        // Beyond `reuse`, the direction is found again.
        pair.piece_margins(
            &at([0.004 + 2e-6, -0.003, 0.002]),
            &identity,
            1.0,
            1e-6,
            &mut reusing,
            &mut readings,
        )
        .unwrap();
        assert_eq!(reusing.counts(), (4 * 49, 8));
    }

    #[test]
    fn piece_margins_depend_only_on_the_poses_and_cache() {
        let mut random = Random(0x00DE_7E12);
        for (name, pair, reach) in margin_scenes() {
            let mut cache = MarginCache::default();
            let mut readings = vec![0.0; pair.fixed_pieces()];
            let mut again = readings.clone();
            for case in 0..300 {
                let pose = random_pose(&mut random, reach);
                let mut copy = cache.clone();
                pair.piece_margins(
                    &pose,
                    &Matrix4::identity(),
                    0.005,
                    1e-6,
                    &mut cache,
                    &mut readings,
                )
                .unwrap();
                pair.piece_margins(
                    &pose,
                    &Matrix4::identity(),
                    0.005,
                    1e-6,
                    &mut copy,
                    &mut again,
                )
                .unwrap();
                assert_eq!(readings, again, "{name} {case}");
                assert_eq!(cache.directions, copy.directions, "{name} {case}");
                assert_eq!(cache.counts(), copy.counts(), "{name} {case}");
            }
        }
    }

    #[test]
    fn piece_margins_reject_bad_arguments() {
        let pair = cylinder_and_plates();
        let identity = Matrix4::identity();
        let mut cache = MarginCache::default();
        let mut readings = [0.0; 4];
        for floor in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(pair
                .piece_margins(&identity, &identity, floor, 0.0, &mut cache, &mut readings)
                .is_err());
        }
        for reuse in [-1e-6, f64::NAN, f64::INFINITY] {
            assert!(pair
                .piece_margins(&identity, &identity, 0.0, reuse, &mut cache, &mut readings)
                .is_err());
        }
        for length in [0, 3, 5] {
            assert!(pair
                .piece_margins(
                    &identity,
                    &identity,
                    0.0,
                    0.0,
                    &mut cache,
                    &mut vec![0.0; length]
                )
                .is_err());
        }
        let scaled = Matrix4::new_scaling(1.1);
        let mirrored = Matrix4::from_diagonal(&nalgebra::Vector4::new(1.0, -1.0, 1.0, 1.0));
        for pose in [scaled, mirrored, at([1e160, 0.0, 0.0])] {
            assert!(pair
                .piece_margins(&pose, &identity, 0.0, 0.0, &mut cache, &mut readings)
                .is_err());
            assert!(pair
                .piece_margins(&identity, &pose, 0.0, 0.0, &mut cache, &mut readings)
                .is_err());
        }
        assert!(pair
            .piece_margins(&identity, &identity, 0.0, 0.0, &mut cache, &mut readings)
            .is_ok());
    }

    /// A random walk: each step turns by up to `turn` radians and moves by
    /// up to `step` metres, reflected back inside `reach`.
    fn walk(
        random: &mut Random,
        reach: f64,
        step: f64,
        turn: f64,
        count: usize,
    ) -> Vec<Matrix4<f64>> {
        let (mut offset, mut axis) = (Vector3::zeros(), Vector3::zeros());
        (0..count)
            .map(|_| {
                offset += random.unit() * random.uniform(0.0, step);
                if offset.norm() > reach {
                    offset *= (2.0 * reach - offset.norm()) / offset.norm();
                }
                axis += random.unit() * random.uniform(0.0, turn);
                if axis.norm() > 0.8 {
                    axis *= (1.6 - axis.norm()) / axis.norm();
                }
                placed(UnitQuaternion::from_scaled_axis(axis), offset)
            })
            .collect()
    }

    /// Run with `cargo test --release -p arora-kinematics-module
    /// piece_margins_timing -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing, not a check"]
    fn piece_margins_timing() {
        let (floor, reuse) = (0.005, 1e-6);
        let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        println!("load average: {}", load.trim());
        let mut random = Random(0x0071_3E12);
        for (name, pair, reach) in margin_scenes() {
            let fixed = Matrix4::identity();
            let count = 20_000;
            let steps = walk(&mut random, 0.7 * reach, 1e-3, 1e-2, count);
            // Each step of the walk and six poses 1e-7 from it, one per
            // translation and rotation axis, as a finite-difference solver
            // reads them.
            let differences = steps
                .iter()
                .take(count / 7)
                .flat_map(|pose| {
                    let nudges = (0..6).map(move |axis| {
                        let mut delta = Vector3::zeros();
                        delta[axis % 3] = 1e-7;
                        if axis < 3 {
                            placed(UnitQuaternion::identity(), delta) * pose
                        } else {
                            placed(UnitQuaternion::from_scaled_axis(delta), Vector3::zeros()) * pose
                        }
                    });
                    std::iter::once(*pose).chain(nudges)
                })
                .collect();
            let runs = [
                ("walk", steps),
                ("walk with differences", differences),
                (
                    "independent",
                    (0..count)
                        .map(|_| random_pose(&mut random, 0.7 * reach))
                        .collect(),
                ),
            ];
            for (kind, poses) in runs {
                let near = poses
                    .iter()
                    .filter(|pose| piece_lowers(&pair, pose).iter().any(|&d| d < floor))
                    .count() as f64
                    / poses.len() as f64;
                let mut readings = vec![0.0; pair.fixed_pieces()];
                let mut cache = MarginCache::default();
                let start = Instant::now();
                for pose in &poses {
                    pair.piece_margins(
                        black_box(pose),
                        &fixed,
                        floor,
                        reuse,
                        &mut cache,
                        &mut readings,
                    )
                    .unwrap();
                    black_box(&readings);
                }
                let margins_ns = start.elapsed().as_secs_f64() * 1e9 / poses.len() as f64;
                let (screened, queried) = cache.counts();
                let start = Instant::now();
                for pose in &poses {
                    black_box(piece_lowers(&pair, black_box(pose)));
                }
                let full_ns = start.elapsed().as_secs_f64() * 1e9 / poses.len() as f64;
                println!(
                    "{name}, {kind}: {:.0}% of poses with a piece under 5 mm; \
                     {margins_ns:.0} ns per call, {:.1}% of piece pairs settled without a query; \
                     every piece queried: {full_ns:.0} ns per call",
                    100.0 * near,
                    100.0 * screened as f64 / (screened + queried) as f64,
                );
            }
        }
    }

    fn piece_lowers(pair: &PreparedPair, moving: &Matrix4<f64>) -> Vec<f64> {
        pair.fixed
            .pieces
            .iter()
            .map(|b| {
                pair.moving
                    .pieces
                    .iter()
                    .map(|a| {
                        placed_plane(
                            &a.collider,
                            &(moving * a.link_from_shape),
                            &b.collider,
                            &b.link_from_shape,
                        )
                        .margin
                    })
                    .fold(f64::INFINITY, f64::min)
            })
            .collect()
    }
}
