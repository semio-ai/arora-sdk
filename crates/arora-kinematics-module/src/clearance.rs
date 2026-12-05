//! Clearance margins for declared pairs of links with convex geometry.
//!
//! Prepare the declaration once at the rig's rest state. At each pose,
//! evaluate it with the current link transforms. An enforcing solver uses
//! the resulting margins as constraints. A reporting caller evaluates them
//! separately on the solved state.
//!
//! For one moving link against one fixed link, queried in bursts at slowly
//! changing poses, [`PreparedPair`] answers whether they are at least a
//! floor apart, or how far apart they are, reusing each piece pair's last
//! separating direction.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{ensure, Context, Result};
use nalgebra::{DMatrix, DVector, Matrix4, Point3, Vector3};
use parry3d_f64::math::{Matrix as ParryMatrix, Pose, Rotation, Vector as ParryVector};
use parry3d_f64::query::{
    details::{closest_points_support_map_support_map, contact_support_map_support_map},
    ClosestPoints, DefaultQueryDispatcher, QueryDispatcher,
};
use parry3d_f64::shape::{
    Ball, Capsule, ConvexPolyhedron, Cuboid, Cylinder, Segment, Shape as ParryShape, SupportMap,
};
use parry3d_f64::utils::point_cloud_support_point;
use serde::{Deserialize, Serialize};

mod stepper;
pub use stepper::ClearanceStepper;

mod pair;
pub use pair::{LinkGeometry, MarginCache, PairCache, PreparedPair};

/// Default required separation of two links, in metres.
pub const DEFAULT_GAP: f64 = 0.005;
/// The amount, in metres, by which a reported lower bound on the separation
/// of two shapes may fall below the true separation. Nothing enforces it per
/// query; the parity tests hold the distance routine to it. A query that does
/// not converge reports zero, no clearance.
pub const GJK_TOLERANCE: f64 = 1e-5;
/// Central difference perturbation in the caller's coordinate units.
pub const DIFFERENCE_STEP: f64 = 1e-4;

/// Rigid transforms from each named link into a common evaluation frame.
pub type LinkTransforms = BTreeMap<String, Matrix4<f64>>;

/// Upper bounds on a link's displacement from a reference pose, for every
/// state of a swept interval.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LinkMotion {
    /// Greatest distance its origin can move, in metres.
    pub translation: f64,
    /// Greatest angle its orientation can turn through, in radians.
    pub rotation: f64,
}

/// A convex shape in its own frame. Distances and dimensions are in metres.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Shape {
    /// A centred box with a half extent along each local axis.
    Box { half_extents: [f64; 3] },
    /// A centred cylinder with its axis along local Z.
    Cylinder { radius: f64, half_length: f64 },
    /// A sphere centred at the local origin.
    Sphere { radius: f64 },
    /// A sphere swept along the local Z segment `[-half_length, half_length]`.
    Capsule { radius: f64, half_length: f64 },
    /// The convex hull of a nonempty set of local points.
    ConvexHull { points: Vec<[f64; 3]> },
}

impl Shape {
    /// The farthest point of the shape along `d`, in its own frame.
    fn support(&self, d: Vector3<f64>) -> Vector3<f64> {
        let sign = |value: f64| if value >= 0.0 { 1.0 } else { -1.0 };
        match self {
            Self::Cylinder {
                radius,
                half_length,
            } => {
                // Any radial component, however small against the axial one,
                // makes a rim point strictly farther than the cap centre. The
                // cap centre is a support point only for an exactly axial `d`,
                // and choosing it otherwise overstates the separating-plane
                // lower bound.
                let radial = d.x.hypot(d.y);
                let (x, y) = if radial > 0.0 {
                    (radius * d.x / radial, radius * d.y / radial)
                } else {
                    (0.0, 0.0)
                };
                Vector3::new(x, y, sign(d.z) * half_length)
            }
            Self::Box { half_extents: e } => {
                Vector3::new(sign(d.x) * e[0], sign(d.y) * e[1], sign(d.z) * e[2])
            }
            Self::Sphere { radius } => d.try_normalize(0.0).unwrap_or_default() * *radius,
            Self::Capsule {
                radius,
                half_length,
            } => {
                d.try_normalize(0.0).unwrap_or_default() * *radius
                    + Vector3::new(0.0, 0.0, sign(d.z) * half_length)
            }
            Self::ConvexHull { points } => {
                let mut farthest = Vector3::from(points[0]);
                let mut farthest_dot = d.dot(&farthest);
                for &point in &points[1..] {
                    let point = Vector3::from(point);
                    let dot = d.dot(&point);
                    if dot > farthest_dot {
                        farthest = point;
                        farthest_dot = dot;
                    }
                }
                farthest
            }
        }
    }

    fn center(&self) -> Vector3<f64> {
        match self {
            Self::ConvexHull { points } => {
                points
                    .iter()
                    .map(|&point| Vector3::from(point))
                    .sum::<Vector3<f64>>()
                    / points.len() as f64
            }
            _ => Vector3::zeros(),
        }
    }

    fn is_valid(&self) -> bool {
        let dimension = |value: f64| value.is_finite() && value >= 0.0;
        match self {
            Self::Box { half_extents } => half_extents.iter().copied().all(dimension),
            Self::Cylinder {
                radius,
                half_length,
            }
            | Self::Capsule {
                radius,
                half_length,
            } => dimension(*radius) && dimension(*half_length),
            Self::Sphere { radius } => dimension(*radius),
            Self::ConvexHull { points } => {
                !points.is_empty() && points.iter().flatten().all(|x| x.is_finite())
            }
        }
    }

    /// Whether the shape has interior volume. Rounding perturbs a hull's
    /// covariance eigenvalues by about machine epsilon times the largest, so a
    /// hull whose smallest is under 1e-12 of the largest, a margin of four
    /// orders above that noise, is treated as flat.
    fn is_solid(&self) -> bool {
        match self {
            Self::Box { half_extents } => half_extents.iter().all(|&e| e > 0.0),
            Self::Cylinder {
                radius,
                half_length,
            } => *radius > 0.0 && *half_length > 0.0,
            Self::Sphere { radius } | Self::Capsule { radius, .. } => *radius > 0.0,
            Self::ConvexHull { points } => {
                let center = self.center();
                let covariance = points
                    .iter()
                    .map(|&point| {
                        let offset = Vector3::from(point) - center;
                        offset * offset.transpose()
                    })
                    .sum::<nalgebra::Matrix3<f64>>();
                let eigenvalues = covariance.symmetric_eigenvalues();
                eigenvalues.min() > 1e-12 * eigenvalues.max()
            }
        }
    }

    /// A lower bound on the distance from [`Self::center`] to the boundary in
    /// every direction, so the ball of this radius about the centre lies in
    /// the shape. Zero for a shape that is not [`Self::is_solid`].
    fn inner_radius(&self) -> f64 {
        if !self.is_solid() {
            return 0.0;
        }
        match self {
            Self::Box { half_extents } => {
                half_extents.iter().copied().fold(f64::INFINITY, f64::min)
            }
            Self::Cylinder {
                radius,
                half_length,
            } => radius.min(*half_length),
            Self::Sphere { radius } | Self::Capsule { radius, .. } => *radius,
            // Along a unit direction n, the offsets n·(p - c) of the N points
            // sum to zero, have squares summing to at least the smallest
            // covariance eigenvalue, and are each at most R in magnitude. Their
            // largest, the support distance, is therefore at least λ / (2NR).
            Self::ConvexHull { points } => {
                let center = self.center();
                let mut covariance = nalgebra::Matrix3::zeros();
                let mut reach: f64 = 0.0;
                for &point in points {
                    let offset = Vector3::from(point) - center;
                    covariance += offset * offset.transpose();
                    reach = reach.max(offset.norm());
                }
                covariance.symmetric_eigenvalues().min() / (2.0 * points.len() as f64 * reach)
            }
        }
    }

    fn radius(&self) -> f64 {
        match self {
            Self::Box { half_extents } => Vector3::from(*half_extents).norm(),
            Self::Cylinder {
                radius,
                half_length,
            } => radius.hypot(*half_length),
            Self::Sphere { radius } => *radius,
            Self::Capsule {
                radius,
                half_length,
            } => radius + half_length,
            Self::ConvexHull { points } => points
                .iter()
                .map(|&point| Vector3::from(point).norm())
                .fold(0.0, f64::max),
        }
    }
}

/// Convex geometry attached to a named link.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkShape {
    /// Model link ID.
    pub link: String,
    /// Geometry in its own frame.
    pub shape: Shape,
    /// Shape-to-link rigid transform in row-major order. Defaults to identity.
    #[serde(default = "identity_rows")]
    pub link_from_shape: [[f64; 4]; 4],
}

fn identity_rows() -> [[f64; 4]; 4] {
    [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 1.0],
    ]
}

/// Required clearance between the shapes on two named links.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LinkPair {
    /// Model link IDs in distance operand order.
    pub links: [String; 2],
    /// Required separation in metres. Defaults to [`DEFAULT_GAP`].
    #[serde(default = "default_gap")]
    pub gap: f64,
}

fn default_gap() -> f64 {
    DEFAULT_GAP
}

/// Link geometry and the pairs to evaluate. The order of pairs defines margin
/// row order after preparation.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct ClearanceSpec {
    /// Geometry declarations in shape evaluation order.
    #[serde(default)]
    pub shapes: Vec<LinkShape>,
    /// Link-pair declarations in margin row order.
    #[serde(default)]
    pub pairs: Vec<LinkPair>,
}

/// Why a declared pair was omitted when preparing a rig.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ExclusionReason {
    /// The links are mechanically adjacent or are the same link.
    Adjacent,
    /// At the supplied rest pose, a point of one link's shapes lies closer to
    /// the other link's shapes than the required separation.
    InsideRestGap {
        /// The negative clearance margin at rest, in metres, as
        /// [`Clearance::evaluate`] reports it.
        margin: f64,
    },
}

/// A declaration omitted from runtime margin evaluation.
#[derive(Clone, Debug, PartialEq)]
pub struct ExcludedPair {
    /// Link pair as declared.
    pub pair: LinkPair,
    /// Reason this pair has no runtime margin row.
    pub reason: ExclusionReason,
}

#[derive(Clone, Debug)]
struct LocalShape {
    collider: Collider,
    link_from_shape: Matrix4<f64>,
    radius_from_link: f64,
}

/// Support points and separating normal at a retained pair's tightest shapes.
#[derive(Clone, Copy, Debug)]
pub struct PairClearance {
    /// Lower bound on shape separation less the required gap, in metres.
    pub margin: f64,
    /// Upper bound on the shape separation, in metres.
    distance_upper: f64,
    /// Unit vector from the second shape toward the first. Zero in overlap.
    pub normal: Vector3<f64>,
    /// The world-space support points for that separating direction.
    pub points: [Vector3<f64>; 2],
}

/// Prepared clearance geometry and eligible link pairs for a rig.
#[derive(Clone, Debug, Default)]
pub struct Clearance {
    shapes: BTreeMap<String, Vec<LocalShape>>,
    pairs: Vec<LinkPair>,
    excluded: Vec<ExcludedPair>,
}

impl Clearance {
    /// Prepare the declaration against the rig's rest transforms.
    ///
    /// Adjacency lists direct mechanical connections, irrespective of transform
    /// parenting or pair orientation. Self-pairs, adjacent pairs, and pairs
    /// with points proven closer than their gap at rest are listed in
    /// [`Self::excluded`]. A pair whose rest margin is negative only because
    /// its lower bound is conservative keeps its row, since excluding it would
    /// stop checking a pair that is in fact clear. Empty geometry
    /// produces no rows. Invalid geometry, missing or non-rigid transforms, duplicate
    /// non-adjacent pairs, and invalid gaps return errors.
    pub fn prepare(
        spec: &ClearanceSpec,
        adjacent: &[[String; 2]],
        rest: &LinkTransforms,
    ) -> Result<Self> {
        let mut clearance = Self::default();
        if spec.shapes.is_empty() || spec.pairs.is_empty() {
            return Ok(clearance);
        }

        for shape in &spec.shapes {
            let local = Matrix4::from_row_slice(shape.link_from_shape.as_flattened());
            ensure!(
                !mirrored(&local),
                "mirrored clearance shape on link {:?}: orientation-reversing transforms are not supported",
                shape.link,
            );
            ensure!(
                !shape.link.is_empty() && shape.shape.is_valid() && rigid_transform(&local),
                "invalid clearance shape on link {:?}",
                shape.link,
            );
            let stretch = (1.0 + rotation_defect(&local)).sqrt();
            let radius_from_link =
                local.fixed_view::<3, 1>(0, 3).norm() + stretch * shape.shape.radius();
            ensure!(
                radius_from_link.is_finite(),
                "clearance shape radius overflow on link {:?}",
                shape.link
            );
            clearance
                .shapes
                .entry(shape.link.clone())
                .or_default()
                .push(LocalShape {
                    collider: Collider::new(&shape.shape),
                    link_from_shape: local,
                    radius_from_link,
                });
        }

        let mut seen = BTreeSet::new();
        for pair in &spec.pairs {
            let [a, b] = pair.links.each_ref();
            ensure!(
                pair.gap.is_finite() && pair.gap >= 0.0,
                "invalid gap for clearance pair {a:?}, {b:?}"
            );
            let reason = if a == b
                || adjacent.iter().any(|[first, second]| {
                    (first == a && second == b) || (first == b && second == a)
                }) {
                Some(ExclusionReason::Adjacent)
            } else {
                let key = if a < b { (a, b) } else { (b, a) };
                ensure!(seen.insert(key), "duplicate clearance pair {a:?}, {b:?}");
                rest_exclusion(
                    clearance.margin(pair, rest)?,
                    clearance.smallest_upper(pair, rest)?,
                    pair.gap,
                )
            };

            if let Some(reason) = reason {
                clearance.excluded.push(ExcludedPair {
                    pair: pair.clone(),
                    reason,
                });
            } else {
                clearance.pairs.push(pair.clone());
            }
        }

        Ok(clearance)
    }

    /// The link pair corresponding to each runtime margin row.
    pub fn pairs(&self) -> &[LinkPair] {
        &self.pairs
    }

    /// The omitted declarations, in declaration order, and their reasons.
    pub fn excluded(&self) -> &[ExcludedPair] {
        &self.excluded
    }

    /// Whether the declaration supplies any runtime margin rows.
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Evaluate a conservative lower bound on the minimum shape distance less
    /// the required gap for each retained pair. A non-negative row proves the
    /// pair clears its gap. A negative row does not prove a breach, because the
    /// bound can sit up to [`GJK_TOLERANCE`] below the true separation; report
    /// breaches with [`Self::pair_breach`]. Returns an error for missing or
    /// non-rigid transforms or non-finite distance calculations.
    pub fn evaluate(&self, transforms: &LinkTransforms) -> Result<DVector<f64>> {
        Ok(DVector::from_vec(
            self.pairs
                .iter()
                .map(|pair| self.margin(pair, transforms))
                .collect::<Result<_>>()?,
        ))
    }

    /// [`Self::evaluate`], except that an overlapping pair reports how deep
    /// it overlaps instead of a clamped zero: the margin is minus the
    /// penetration depth of its deepest overlapping shapes, less the gap,
    /// so it decreases as the overlap deepens. Separated pairs give the
    /// same rows as [`Self::evaluate`]. Depth comes from the collision
    /// library's contact query and is an estimate, not a bound.
    pub fn signed_margins(&self, transforms: &LinkTransforms) -> Result<DVector<f64>> {
        let rows = self
            .pairs
            .iter()
            .map(|pair| {
                let mut least = f64::INFINITY;
                for (a, frame_from_a, b, frame_from_b) in self.placed_pairs(pair, transforms)? {
                    let closest = placed_plane(a, &frame_from_a, b, &frame_from_b);
                    ensure!(
                        closest.margin.is_finite(),
                        "non-finite clearance for pair {:?}",
                        pair.links
                    );
                    let value = if closest.normal != Vector3::zeros() {
                        closest.margin
                    } else {
                        penetration(a, &frame_from_a, b, &frame_from_b).unwrap_or(0.0)
                    };
                    least = least.min(value);
                }
                Ok(least - pair.gap)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(DVector::from_vec(rows))
    }

    /// Bound the geometric margin for every retained pair throughout an
    /// interval. Supply transforms at a reference pose and per-link bounds
    /// on motion relative to that pose, including zeros for fixed links. The
    /// transforms must be rigid throughout the interval.
    ///
    /// The lower bound at the reference pose minus maximum point travel on both links
    /// bounds the true separation throughout the interval. A later numerical
    /// evaluation can report a lower value. Callers that enforce a
    /// numerical validity check still apply that check where required.
    pub fn swept_lower_bounds(
        &self,
        reference: &LinkTransforms,
        motion: &BTreeMap<String, LinkMotion>,
    ) -> Result<DVector<f64>> {
        let mut margins = self.evaluate(reference)?;
        let point_travel = |link: &str| -> Result<f64> {
            let travel = motion
                .get(link)
                .with_context(|| format!("missing clearance motion bound for link {link:?}"))?;
            ensure!(
                travel.translation.is_finite()
                    && travel.translation >= 0.0
                    && travel.rotation.is_finite()
                    && travel.rotation >= 0.0,
                "invalid clearance motion bound for link {link:?}",
            );
            let radius = self.shapes[link]
                .iter()
                .map(|shape| shape.radius_from_link)
                .fold(0.0, f64::max);
            let defect = rotation_defect(&reference[link]);
            ensure!(
                defect <= RIGIDITY_TOLERANCE,
                "non-rigid clearance reference transform for link {link:?}"
            );
            let radius = radius * (1.0 + defect).sqrt();
            // A point's longest rotation chord is limited by the radius and a half-turn.
            let chord = 2.0 * (0.5 * travel.rotation.min(std::f64::consts::PI)).sin();
            let displacement = travel.translation + chord * radius;
            ensure!(
                displacement.is_finite(),
                "clearance motion bound overflow for link {link:?}"
            );
            Ok(displacement)
        };
        for (margin, pair) in margins.iter_mut().zip(&self.pairs) {
            *margin -= point_travel(&pair.links[0])? + point_travel(&pair.links[1])?;
        }
        Ok(margins)
    }

    /// Differentiate selected margin rows in the supplied order, with columns
    /// in the coordinates of `x`. Transforms are evaluated once per positive or
    /// negative perturbation, using [`DIFFERENCE_STEP`] in those coordinates,
    /// and once more at `x` when a row needs a one-sided difference: where
    /// the pair is apart at `x` but one perturbation overlaps, whose margin
    /// is clamped, the difference uses `x` and the other perturbation. A pair
    /// that overlaps on both sides has zero gradient. Empty row selection does
    /// not evaluate the transform function.
    pub fn gradients(
        &self,
        x: &[f64],
        rows: &[usize],
        mut transforms: impl FnMut(&[f64]) -> LinkTransforms,
    ) -> Result<DMatrix<f64>> {
        let mut gradients = DMatrix::zeros(rows.len(), x.len());
        if rows.is_empty() {
            return Ok(gradients);
        }
        let pairs = rows
            .iter()
            .map(|&row| {
                self.pairs
                    .get(row)
                    .with_context(|| format!("invalid clearance row {row}"))
            })
            .collect::<Result<Vec<_>>>()?;
        // The margin, and whether the pair is apart (an overlapping pair
        // reports a clamped margin and no separating direction).
        let probe = |pair: &LinkPair, transforms: &LinkTransforms| -> Result<(f64, bool)> {
            let witness = self.witness(pair, transforms)?;
            Ok((witness.margin, witness.normal != Vector3::zeros()))
        };
        let mut centre: Option<Vec<(f64, bool)>> = None;
        let mut perturbed = x.to_vec();
        for (column, &value) in x.iter().enumerate() {
            let plus = value + DIFFERENCE_STEP;
            let minus = value - DIFFERENCE_STEP;
            ensure!(
                plus.is_finite() && minus.is_finite() && plus > minus,
                "invalid clearance coordinate {column}"
            );
            perturbed[column] = plus;
            let forward = transforms(&perturbed);
            perturbed[column] = minus;
            let backward = transforms(&perturbed);
            perturbed[column] = value;
            for (row, pair) in pairs.iter().enumerate() {
                let (ahead, ahead_apart) = probe(pair, &forward)?;
                let (behind, behind_apart) = probe(pair, &backward)?;
                gradients[(row, column)] = if ahead_apart == behind_apart {
                    (ahead - behind) / (plus - minus)
                } else {
                    if centre.is_none() {
                        let here = transforms(x);
                        centre = Some(
                            pairs
                                .iter()
                                .map(|pair| probe(pair, &here))
                                .collect::<Result<_>>()?,
                        );
                    }
                    let (middle, apart) = centre.as_ref().expect("evaluated above")[row];
                    match (apart, ahead_apart) {
                        (false, _) => (ahead - behind) / (plus - minus),
                        (true, true) => (ahead - middle) / (plus - value),
                        (true, false) => (middle - behind) / (value - minus),
                    }
                };
            }
        }
        Ok(gradients)
    }

    /// Evaluate one retained row and return the support points for its best
    /// separating plane. For a given normal, the plane's margin derivative
    /// is the relative velocity of the two support points along that normal.
    pub fn pair_clearance(&self, row: usize, transforms: &LinkTransforms) -> Result<PairClearance> {
        let pair = self.pairs.get(row).context("unknown clearance row")?;
        self.witness(pair, transforms)
    }

    /// A reported breach requires a witness inside the prescribed gap.
    /// `Some(true)` reports overlap with depth: the shapes still nearly touch
    /// after each solid one is inset by [`DEPTH_CERTIFICATE`] times the pair's
    /// coordinate magnitude, so some point lies at least half that deep inside
    /// it. That depth scales with the coordinates because the distance
    /// query's contact error does.
    /// Contact that cannot establish depth, including exact tangency, overlap
    /// shallower than the certified depth, and contact between degenerate
    /// shapes such as points, segments and flat hulls, reports a clearance
    /// breach without depth.
    pub fn pair_breach(&self, row: usize, transforms: &LinkTransforms) -> Result<Option<bool>> {
        let pair = self.pairs.get(row).context("unknown clearance row")?;
        let [a, b] = pair.links.each_ref();
        let mut breach = false;
        for (a_shape, frame_from_a, b_shape, frame_from_b) in self.placed_pairs(pair, transforms)? {
            let closest = placed_plane(a_shape, &frame_from_a, b_shape, &frame_from_b);
            ensure!(
                closest.margin.is_finite(),
                "non-finite clearance for pair {a:?}, {b:?}"
            );
            // A positive lower bound proves the shapes apart. Otherwise the
            // depth test certifies overlap on its own terms, whether or not
            // this search happened to land exactly on contact.
            if closest.margin <= 0.0
                && certified_depth(a_shape, &frame_from_a, b_shape, &frame_from_b)
            {
                return Ok(Some(true));
            }
            breach |= closest.distance_upper < pair.gap;
        }
        Ok(breach.then_some(false))
    }

    /// Radius of the ball about a link's origin enclosing its declared shapes.
    pub fn link_radius(&self, link: &str) -> Option<f64> {
        Some(
            self.shapes
                .get(link)?
                .iter()
                .map(|shape| shape.radius_from_link)
                .fold(0.0, f64::max),
        )
    }

    /// The smallest distance between a point of each link's shapes that the
    /// queries found. Every such point is placed through the caller's
    /// transforms, so this bounds the pair's separation from above and a
    /// value below the gap proves a breach that a lower bound can only fail
    /// to rule out.
    fn smallest_upper(&self, pair: &LinkPair, transforms: &LinkTransforms) -> Result<f64> {
        let mut smallest = f64::INFINITY;
        for (a, frame_from_a, b, frame_from_b) in self.placed_pairs(pair, transforms)? {
            let closest = placed_plane(a, &frame_from_a, b, &frame_from_b);
            ensure!(
                closest.margin.is_finite(),
                "non-finite clearance for pair {:?}",
                pair.links
            );
            smallest = smallest.min(closest.distance_upper);
        }
        Ok(smallest)
    }

    fn margin(&self, pair: &LinkPair, transforms: &LinkTransforms) -> Result<f64> {
        Ok(self.witness(pair, transforms)?.margin)
    }

    fn placed_pairs<'a>(
        &'a self,
        pair: &LinkPair,
        transforms: &'a LinkTransforms,
    ) -> Result<impl Iterator<Item = (&'a Collider, Matrix4<f64>, &'a Collider, Matrix4<f64>)> + 'a>
    {
        let [a, b] = pair.links.each_ref();
        let link = |id: &String| -> Result<_> {
            let shapes = self
                .shapes
                .get(id)
                .with_context(|| format!("no clearance shapes on link {id:?}"))?;
            let transform = transforms
                .get(id)
                .with_context(|| format!("missing clearance transform for link {id:?}"))?;
            ensure!(
                !mirrored(transform),
                "mirrored clearance transform for link {id:?}: orientation-reversing transforms are not supported"
            );
            ensure!(
                rigid_transform(transform),
                "invalid or non-rigid clearance transform for link {id:?}"
            );
            Ok((shapes, transform))
        };
        let (a_shapes, a_transform) = link(a)?;
        let (b_shapes, b_transform) = link(b)?;
        Ok(a_shapes.iter().flat_map(move |a_shape| {
            let frame_from_a = a_transform * a_shape.link_from_shape;
            b_shapes.iter().map(move |b_shape| {
                let frame_from_b = b_transform * b_shape.link_from_shape;
                (
                    &a_shape.collider,
                    frame_from_a,
                    &b_shape.collider,
                    frame_from_b,
                )
            })
        }))
    }

    fn witness(&self, pair: &LinkPair, transforms: &LinkTransforms) -> Result<PairClearance> {
        let mut smallest = PairClearance {
            margin: f64::INFINITY,
            distance_upper: f64::INFINITY,
            normal: Vector3::zeros(),
            points: [Vector3::zeros(); 2],
        };
        for (a, frame_from_a, b, frame_from_b) in self.placed_pairs(pair, transforms)? {
            let closest = placed_plane(a, &frame_from_a, b, &frame_from_b);
            ensure!(
                closest.margin.is_finite(),
                "non-finite clearance for pair {:?}",
                pair.links
            );
            if closest.margin < smallest.margin {
                smallest = closest;
            }
        }
        smallest.margin -= pair.gap;
        Ok(smallest)
    }
}

/// Whether a pair is excluded at rest. Only an upper bound below the gap,
/// the distance between a point of each link's shapes, proves the links
/// closer than the gap. A negative `margin` alone may come from a lower bound
/// that sits below a separation outside the gap, and excluding the pair then
/// would stop checking links that are in fact clear. `margin` is reported.
fn rest_exclusion(margin: f64, distance_upper: f64, gap: f64) -> Option<ExclusionReason> {
    (distance_upper < gap).then_some(ExclusionReason::InsideRestGap { margin })
}

/// Depth that [`Clearance::pair_breach`] certifies, relative to the largest
/// coordinate magnitude of a shape pair. The test needs points of the two
/// inset shapes within half this depth of each other, measured through the
/// caller's transforms, so its only error is that of placing those points:
/// coordinate roundoff near 1e-16 relative, and for penetrating shapes the
/// error of the contact point the query reports in both. This sits far above
/// roundoff and still resolves overlap far shallower than [`GJK_TOLERANCE`].
const DEPTH_CERTIFICATE: f64 = 1e-9;

/// Shrink a solid shape about its centre so every point of the result is at
/// least `depth` inside the original. The ball of [`Shape::inner_radius`]
/// about the centre lies in the shape, so by convexity scaling by `1 - α`
/// leaves a ball of `α` times that radius about every scaled point. Returns
/// `None` when the shape is not solid or too small to hold that depth.
fn inset(shape: &Shape, depth: f64) -> Option<Shape> {
    let amount = depth / shape.inner_radius();
    if !(0.0..1.0).contains(&amount) {
        return None;
    }
    let scale = 1.0 - amount;
    Some(match shape {
        Shape::Box { half_extents } => Shape::Box {
            half_extents: half_extents.map(|e| e * scale),
        },
        Shape::Cylinder {
            radius,
            half_length,
        } => Shape::Cylinder {
            radius: radius * scale,
            half_length: half_length * scale,
        },
        Shape::Sphere { radius } => Shape::Sphere {
            radius: radius * scale,
        },
        Shape::Capsule {
            radius,
            half_length,
        } => Shape::Capsule {
            radius: radius * scale,
            half_length: half_length * scale,
        },
        Shape::ConvexHull { points } => {
            let center = shape.center();
            Shape::ConvexHull {
                points: points
                    .iter()
                    .map(|&point| (center + (Vector3::from(point) - center) * scale).into())
                    .collect(),
            }
        }
    })
}

/// Whether two placed shapes overlap with certified depth. Each solid shape
/// is shrunk by a depth well above the contact error, so shapes that only
/// touch end up at least that depth apart. If the query then finds points of
/// the shrunk shapes within half that depth of each other, a point of one
/// shape lies at least half the depth inside every solid shape of the pair.
fn certified_depth(
    a: &Collider,
    frame_from_a: &Matrix4<f64>,
    b: &Collider,
    frame_from_b: &Matrix4<f64>,
) -> bool {
    let magnitude = frame_from_a.fixed_view::<3, 1>(0, 3).norm()
        + frame_from_b.fixed_view::<3, 1>(0, 3).norm()
        + a.shape.radius()
        + b.shape.radius();
    let depth = DEPTH_CERTIFICATE * magnitude;
    match (inset(&a.shape, depth), inset(&b.shape, depth)) {
        (None, None) => false,
        (inset_a, inset_b) => {
            let inset_a = inset_a.map(|shape| Collider::new(&shape));
            let inset_b = inset_b.map(|shape| Collider::new(&shape));
            placed_plane(
                inset_a.as_ref().unwrap_or(a),
                frame_from_a,
                inset_b.as_ref().unwrap_or(b),
                frame_from_b,
            )
            .distance_upper
                <= 0.5 * depth
        }
    }
}

/// Largest [`rotation_defect`] accepted as rigid, allowing for roundoff in
/// composed rotations.
const RIGIDITY_TOLERANCE: f64 = 1e-6;

/// Distances are only preserved by a rigid placement. A scaling or collapsing
/// linear part would shrink shapes toward points, so the query would measure
/// different geometry from the one declared and could report false contact.
/// A mirrored placement also preserves distances, but is not supported.
fn rigid_transform(transform: &Matrix4<f64>) -> bool {
    transform.iter().all(|x| x.is_finite())
        && transform.row(3).iter().copied().eq([0.0, 0.0, 0.0, 1.0])
        && rotation_defect(transform) <= RIGIDITY_TOLERANCE
        && !mirrored(transform)
}

/// Whether the linear part reverses orientation.
fn mirrored(transform: &Matrix4<f64>) -> bool {
    transform.fixed_view::<3, 3>(0, 0).determinant() < 0.0
}

/// The Frobenius norm of RᵀR − I bounds its operator norm. This gives an
/// upper bound on point stretch even with roundoff in the rotation matrix.
fn rotation_defect(transform: &Matrix4<f64>) -> f64 {
    let rotation = transform.fixed_view::<3, 3>(0, 0);
    (rotation.transpose() * rotation - nalgebra::Matrix3::identity()).norm()
}

// Inlined into the cached-direction screen, which calls it twice per pair.
#[inline]
fn placed_support(shape: &Shape, transform: &Matrix4<f64>, d: Vector3<f64>) -> Vector3<f64> {
    let rotation = transform.fixed_view::<3, 3>(0, 0).into_owned();
    // A search direction can be tiny near contact. Rescaling it keeps the
    // squares that shape supports take from underflowing, which would
    // otherwise turn a nonzero direction into a zero one.
    let largest = d.amax();
    let d = if largest > 0.0 { d / largest } else { d };
    let local = shape.support(rotation.transpose() * d);
    rotation * local + transform.fixed_view::<3, 1>(0, 3)
}

/// A declared shape with the parry geometry that represents it, built once so
/// repeated queries reuse it.
#[derive(Clone, Debug)]
struct Collider {
    shape: Shape,
    geometry: Geometry,
    /// Places parry's geometry in the declared shape's frame. Parry's
    /// cylinder lies along its local Y axis, a declared one along Z.
    shape_from_geometry: Pose,
}

#[derive(Clone, Debug)]
enum Geometry {
    Ball(Ball),
    Cuboid(Cuboid),
    Cylinder(Cylinder),
    Capsule(Capsule),
    Polyhedron(ConvexPolyhedron),
    Points(PointCloud),
}

/// The hull of points that span no volume, such as a segment or a flat
/// polygon. Parry's polyhedron needs volume, but GJK needs only support
/// points.
#[derive(Clone, Debug)]
struct PointCloud(Vec<ParryVector>);

impl SupportMap for PointCloud {
    fn local_support_point(&self, dir: ParryVector) -> ParryVector {
        point_cloud_support_point(dir, &self.0)
    }
}

impl Collider {
    fn new(shape: &Shape) -> Self {
        let vector = |[x, y, z]: [f64; 3]| ParryVector::new(x, y, z);
        let mut shape_from_geometry = Pose::IDENTITY;
        let geometry = match shape {
            Shape::Box { half_extents } => Geometry::Cuboid(Cuboid::new(vector(*half_extents))),
            Shape::Cylinder {
                radius,
                half_length,
            } => {
                // A quarter turn about X carries parry's Y axis onto Z.
                shape_from_geometry =
                    Pose::from_rotation(Rotation::from_rotation_x(std::f64::consts::FRAC_PI_2));
                Geometry::Cylinder(Cylinder::new(*half_length, *radius))
            }
            Shape::Sphere { radius } => Geometry::Ball(Ball::new(*radius)),
            Shape::Capsule {
                radius,
                half_length,
            } => Geometry::Capsule(Capsule::new_z(*half_length, *radius)),
            Shape::ConvexHull { points } => {
                let points: Vec<_> = points.iter().copied().map(vector).collect();
                match shape
                    .is_solid()
                    .then(|| ConvexPolyhedron::from_convex_hull(&points))
                    .flatten()
                {
                    Some(polyhedron) => Geometry::Polyhedron(polyhedron),
                    None => Geometry::Points(PointCloud(points)),
                }
            }
        };
        Self {
            shape: shape.clone(),
            geometry,
            shape_from_geometry,
        }
    }

    /// The centre point or segment of a sphere or capsule, and its radius.
    fn core(&self) -> Option<(Segment, f64)> {
        match &self.geometry {
            Geometry::Ball(ball) => Some((
                Segment::new(ParryVector::ZERO, ParryVector::ZERO),
                ball.radius,
            )),
            Geometry::Capsule(capsule) => Some((capsule.segment, capsule.radius)),
            _ => None,
        }
    }

    fn as_shape(&self) -> Option<&dyn ParryShape> {
        match &self.geometry {
            Geometry::Ball(ball) => Some(ball),
            Geometry::Cuboid(cuboid) => Some(cuboid),
            Geometry::Cylinder(cylinder) => Some(cylinder),
            Geometry::Capsule(capsule) => Some(capsule),
            Geometry::Polyhedron(polyhedron) => Some(polyhedron),
            Geometry::Points(_) => None,
        }
    }

    fn as_support_map(&self) -> &dyn SupportMap {
        match &self.geometry {
            Geometry::Ball(ball) => ball,
            Geometry::Cuboid(cuboid) => cuboid,
            Geometry::Cylinder(cylinder) => cylinder,
            Geometry::Capsule(capsule) => capsule,
            Geometry::Polyhedron(polyhedron) => polyhedron,
            Geometry::Points(points) => points,
        }
    }
}

/// The rigid placement parry takes for a shape-to-frame transform. The
/// rotation is the nearest unit quaternion, so a transform at the
/// [`RIGIDITY_TOLERANCE`] limit moves parry's geometry by about that fraction
/// of a shape's reach. The lower bound uses the transform itself.
fn pose(frame: &Matrix4<f64>) -> Pose {
    let column = |j| ParryVector::new(frame[(0, j)], frame[(1, j)], frame[(2, j)]);
    let rotation = Rotation::from_mat3(&ParryMatrix::from_cols(column(0), column(1), column(2)));
    Pose::from_parts(column(3), rotation.normalize())
}

/// What parry finds for two placed shapes. Points are in each declared
/// shape's own frame.
enum Witness {
    /// The closest points of shapes apart.
    Apart(ParryVector, ParryVector),
    /// Shapes in contact, with a point of each no farther apart than the
    /// contact's error. `None` when parry gives no contact.
    Contact(Option<(ParryVector, ParryVector)>),
    /// A search that did not converge, since no distance limit applies.
    NotConverged,
}

fn witness(
    a: &Collider,
    frame_from_a: &Matrix4<f64>,
    b: &Collider,
    frame_from_b: &Matrix4<f64>,
) -> Option<Witness> {
    let pose_ab = (pose(frame_from_a) * a.shape_from_geometry)
        .inv_mul(&(pose(frame_from_b) * b.shape_from_geometry));
    let declared = |point_a: ParryVector, point_b: ParryVector| {
        (
            a.shape_from_geometry * point_a,
            b.shape_from_geometry * point_b,
        )
    };
    let closest = match (a.as_shape(), b.as_shape()) {
        (Some(shape_a), Some(shape_b)) => DefaultQueryDispatcher
            .closest_points(&pose_ab, shape_a, shape_b, f64::MAX)
            .ok()?,
        _ => {
            // GJK converges slowly on curved supports, so a sphere or capsule
            // is queried as its centre point or segment and its radius added.
            let (core_a, core_b) = (a.core(), b.core());
            fn support<'a>(
                collider: &'a Collider,
                core: &'a Option<(Segment, f64)>,
            ) -> &'a dyn SupportMap {
                match core {
                    Some((segment, _)) => segment,
                    None => collider.as_support_map(),
                }
            }
            let radius = |core: &Option<(Segment, f64)>| core.map_or(0.0, |(_, radius)| radius);
            let (radius_a, radius_b) = (radius(&core_a), radius(&core_b));
            match closest_points_support_map_support_map(
                &pose_ab,
                support(a, &core_a),
                support(b, &core_b),
                f64::MAX,
            ) {
                ClosestPoints::WithinMargin(point_a, point_b) => {
                    let point_b = pose_ab * point_b;
                    let (normal, length) = (point_b - point_a).normalize_and_length();
                    if length <= radius_a + radius_b {
                        ClosestPoints::Intersecting
                    } else {
                        ClosestPoints::WithinMargin(
                            point_a + normal * radius_a,
                            pose_ab.inverse_transform_point(point_b - normal * radius_b),
                        )
                    }
                }
                other => other,
            }
        }
    };
    Some(match closest {
        ClosestPoints::WithinMargin(point_a, point_b) => {
            let (point_a, point_b) = declared(point_a, point_b);
            Witness::Apart(point_a, point_b)
        }
        ClosestPoints::Disjoint => Witness::NotConverged,
        ClosestPoints::Intersecting => {
            // Penetrating, each contact point lies on one shape and in the
            // other, so their midpoint lies in both. Otherwise each lies on
            // its own shape.
            let contact = match (a.as_shape(), b.as_shape()) {
                (Some(shape_a), Some(shape_b)) => DefaultQueryDispatcher
                    .contact(&pose_ab, shape_a, shape_b, f64::MAX)
                    .ok()
                    .flatten(),
                _ => contact_support_map_support_map(
                    &pose_ab,
                    a.as_support_map(),
                    b.as_support_map(),
                    f64::MAX,
                ),
            };
            Witness::Contact(contact.map(|contact| {
                if contact.dist <= 0.0 {
                    let middle = 0.5 * (contact.point1 + pose_ab * contact.point2);
                    declared(middle, pose_ab.inverse_transform_point(middle))
                } else {
                    declared(contact.point1, contact.point2)
                }
            }))
        }
    })
}

/// The signed distance of two shapes in contact, zero or negative: minus
/// the depth the contact query reports. `None` when it reports none.
fn penetration(
    a: &Collider,
    frame_from_a: &Matrix4<f64>,
    b: &Collider,
    frame_from_b: &Matrix4<f64>,
) -> Option<f64> {
    let contact = placed_contact(a, frame_from_a, b, frame_from_b)?;
    contact.dist.is_finite().then_some(contact.dist.min(0.0))
}

fn placed_contact(
    a: &Collider,
    frame_from_a: &Matrix4<f64>,
    b: &Collider,
    frame_from_b: &Matrix4<f64>,
) -> Option<parry3d_f64::query::Contact> {
    let pose_ab = (pose(frame_from_a) * a.shape_from_geometry)
        .inv_mul(&(pose(frame_from_b) * b.shape_from_geometry));
    match (a.as_shape(), b.as_shape()) {
        (Some(shape_a), Some(shape_b)) => DefaultQueryDispatcher
            .contact(&pose_ab, shape_a, shape_b, f64::MAX)
            .ok()
            .flatten(),
        _ => contact_support_map_support_map(
            &pose_ab,
            a.as_support_map(),
            b.as_support_map(),
            f64::MAX,
        ),
    }
}

/// A lower bound on the separation of two convex shapes in metres, at most
/// [`GJK_TOLERANCE`] below it. Overlap returns zero. Supply finite shape
/// dimensions and shape-to-frame rigid transforms with both shapes in the
/// same frame. The order of the operands is significant for floating-point
/// rounding.
pub fn distance(
    a: &Shape,
    frame_from_a: &Matrix4<f64>,
    b: &Shape,
    frame_from_b: &Matrix4<f64>,
) -> f64 {
    separating_plane(a, frame_from_a, b, frame_from_b).margin
}

fn separating_plane(
    a: &Shape,
    frame_from_a: &Matrix4<f64>,
    b: &Shape,
    frame_from_b: &Matrix4<f64>,
) -> PairClearance {
    placed_plane(
        &Collider::new(a),
        frame_from_a,
        &Collider::new(b),
        frame_from_b,
    )
}

/// Parry finds closest points in each shape's own frame; placed through the
/// caller's transforms they are points of the declared shapes, so their
/// distance is an upper bound. The gap between the declared shapes'
/// supporting planes normal to the line joining them is a lower bound
/// whatever that line's error, because every point of each shape lies behind
/// its plane. In contact, a point parry finds in both shapes, placed through
/// each shape's transform, gives the upper bound.
fn placed_plane(
    a: &Collider,
    frame_from_a: &Matrix4<f64>,
    b: &Collider,
    frame_from_b: &Matrix4<f64>,
) -> PairClearance {
    let overlap = PairClearance {
        margin: 0.0,
        distance_upper: 0.0,
        normal: Vector3::zeros(),
        points: [Vector3::zeros(); 2],
    };
    let invalid = PairClearance {
        margin: f64::NAN,
        ..overlap
    };
    // Beyond this the squares a distance takes overflow.
    let apart = frame_from_a.fixed_view::<3, 1>(0, 3) - frame_from_b.fixed_view::<3, 1>(0, 3);
    if !apart.norm_squared().is_finite() {
        return invalid;
    }
    let placed = |frame: &Matrix4<f64>, point: ParryVector| {
        frame.transform_point(&Point3::new(point.x, point.y, point.z))
    };
    let upper =
        |point_a, point_b| (placed(frame_from_a, point_a) - placed(frame_from_b, point_b)).norm();
    let (point_a, point_b) = match witness(a, frame_from_a, b, frame_from_b) {
        Some(Witness::Apart(point_a, point_b)) => (point_a, point_b),
        Some(Witness::Contact(points)) => {
            let distance_upper = points.map_or(f64::INFINITY, |(a, b)| upper(a, b));
            if distance_upper.is_nan() {
                return invalid;
            }
            return PairClearance {
                distance_upper,
                ..overlap
            };
        }
        // Zero stays a lower bound, but no pair of points bounds it above.
        Some(Witness::NotConverged) => {
            return PairClearance {
                distance_upper: f64::INFINITY,
                ..overlap
            }
        }
        None => return invalid,
    };
    // The direction comes from parry's own placement, consistent with the
    // points it found; the upper bound from the caller's transforms.
    let distance_upper = upper(point_a, point_b);
    let direction = pose(frame_from_a) * point_a - pose(frame_from_b) * point_b;
    let length = direction.length();
    if !(distance_upper.is_finite() && length.is_finite()) {
        return invalid;
    }
    if length == 0.0 {
        return PairClearance {
            distance_upper,
            ..overlap
        };
    }
    let normal = Vector3::new(direction.x, direction.y, direction.z) / length;
    let points = [
        placed_support(&a.shape, frame_from_a, -normal),
        placed_support(&b.shape, frame_from_b, normal),
    ];
    let lower = normal.dot(&(points[0] - points[1]));
    if !lower.is_finite() {
        return invalid;
    }
    if lower > 0.0 {
        PairClearance {
            margin: lower,
            distance_upper,
            normal,
            points,
        }
    } else {
        PairClearance {
            distance_upper,
            ..overlap
        }
    }
}

#[cfg(test)]
mod parity;
#[cfg(test)]
mod reference;

#[cfg(test)]
mod tests {
    use nalgebra::{Isometry3, Translation3, UnitQuaternion};

    use super::*;

    fn x_transform(x: f64) -> Matrix4<f64> {
        Translation3::new(x, 0.0, 0.0).to_homogeneous()
    }

    fn link_transforms(links: &[(&str, f64)]) -> LinkTransforms {
        links
            .iter()
            .map(|(link, x)| ((*link).to_owned(), x_transform(*x)))
            .collect()
    }

    fn near(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-9, "{actual} != {expected}");
    }

    #[test]
    fn separating_plane_support_points_reproduce_the_distance() {
        let shape = Shape::Sphere { radius: 0.05 };
        let a = x_transform(0.0);
        let b = x_transform(0.25);
        let witness = separating_plane(&shape, &a, &shape, &b);
        near(witness.margin, 0.15);
        near(
            witness.normal.dot(&(witness.points[0] - witness.points[1])),
            witness.margin,
        );
        near(witness.normal.x, -1.0);
        near(witness.points[0].x, 0.05);
        near(witness.points[1].x, 0.20);
    }

    #[test]
    fn clearance_uses_closest_shape_and_lists_excluded_pairs() {
        let spec: ClearanceSpec = serde_json::from_str(
            r#"{
                "shapes": [
                    {"link":"a","shape":{"kind":"box","half_extents":[0.05,0.05,0.05]}},
                    {"link":"a","shape":{"kind":"box","half_extents":[0.05,0.05,0.05]},
                     "linkFromShape":[[1,0,0,0.1],[0,1,0,0],[0,0,1,0],[0,0,0,1]]},
                    {"link":"b","shape":{"kind":"box","half_extents":[0.05,0.05,0.05]}},
                    {"link":"c","shape":{"kind":"box","half_extents":[0.05,0.05,0.05]}}
                ],
                "pairs": [
                    {"links":["a","b"]},
                    {"links":["b","c"],"gap":0.02},
                    {"links":["a","c"]},
                    {"links":["a","a"]}
                ]
            }"#,
        )
        .unwrap();
        let rest = link_transforms(&[("a", 0.0), ("b", 0.25), ("c", 0.355)]);
        let prepared = Clearance::prepare(&spec, &[["c".into(), "a".into()]], &rest).unwrap();
        assert_eq!(prepared.pairs(), &spec.pairs[..1]);
        assert_eq!(prepared.excluded().len(), 3);
        match prepared.excluded()[0].reason {
            ExclusionReason::InsideRestGap { margin } => near(margin, -0.015),
            reason => panic!("unexpected exclusion {reason:?}"),
        }
        assert_eq!(prepared.excluded()[1].reason, ExclusionReason::Adjacent);
        assert_eq!(prepared.excluded()[2].reason, ExclusionReason::Adjacent);
        near(prepared.evaluate(&rest).unwrap()[0], 0.045);
        // The pair was retained at rest and reports a violation only at this pose.
        let violating = link_transforms(&[("a", 0.0), ("b", 0.19)]);
        near(prepared.evaluate(&violating).unwrap()[0], -DEFAULT_GAP);
        assert!(prepared.evaluate(&LinkTransforms::new()).is_err());
        let serialized = serde_json::to_string(&spec).unwrap();
        assert_eq!(
            serde_json::from_str::<ClearanceSpec>(&serialized).unwrap(),
            spec
        );
    }

    #[test]
    fn clearance_gradients_select_rows_and_share_transform_evaluations() {
        let sphere = |link: &str| LinkShape {
            link: link.into(),
            shape: Shape::Sphere { radius: 0.05 },
            link_from_shape: identity_rows(),
        };
        let spec = ClearanceSpec {
            shapes: vec![sphere("fixed"), sphere("moving"), sphere("opposite")],
            pairs: vec![
                LinkPair {
                    links: ["fixed".into(), "moving".into()],
                    gap: DEFAULT_GAP,
                },
                LinkPair {
                    links: ["opposite".into(), "moving".into()],
                    gap: DEFAULT_GAP,
                },
            ],
        };
        let transforms =
            |x: f64| link_transforms(&[("fixed", 0.0), ("moving", x), ("opposite", 0.6)]);
        let clearance = Clearance::prepare(&spec, &[], &transforms(0.25)).unwrap();
        let mut visited = Vec::new();
        let gradients = clearance
            .gradients(&[0.25], &[1, 0], |x| {
                visited.push(x[0]);
                transforms(x[0])
            })
            .unwrap();
        assert_eq!(visited, [0.25 + DIFFERENCE_STEP, 0.25 - DIFFERENCE_STEP]);
        near(gradients[(0, 0)], -1.0);
        near(gradients[(1, 0)], 1.0);
    }

    #[test]
    fn clearance_without_shapes_has_no_rows_or_transform_work() {
        let empty =
            Clearance::prepare(&ClearanceSpec::default(), &[], &LinkTransforms::new()).unwrap();
        assert!(empty.is_empty());
        assert!(empty.evaluate(&LinkTransforms::new()).unwrap().is_empty());
        assert!(empty
            .gradients(&[0.0], &[], |_| unreachable!())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn clearance_distances_use_local_cylinder_capsule_and_hull_support() {
        let sphere = Shape::Sphere { radius: 0.1 };
        let cylinder = Shape::Cylinder {
            radius: 0.1,
            half_length: 0.2,
        };
        let capsule = Shape::Capsule {
            radius: 0.1,
            half_length: 0.2,
        };
        let hull = Shape::ConvexHull {
            points: vec![[0.04, 0.0, 0.0], [-0.04, 0.0, 0.0]],
        };
        let fixed = Matrix4::identity();
        let raised = Translation3::new(0.0, 0.0, 0.5).to_homogeneous();
        for (shape, exact) in [(&cylinder, 0.2), (&capsule, 0.1)] {
            let lower = distance(shape, &fixed, &sphere, &raised);
            assert!((exact - GJK_TOLERANCE..=exact + f64::EPSILON).contains(&lower));
        }
        near(distance(&hull, &fixed, &sphere, &x_transform(0.25)), 0.11);
        near(distance(&cylinder, &fixed, &sphere, &fixed), 0.0);
    }

    fn sphere_pair(radius: f64, gap: f64) -> ClearanceSpec {
        ClearanceSpec {
            shapes: ["a", "b"]
                .into_iter()
                .map(|link| LinkShape {
                    link: link.into(),
                    shape: Shape::Sphere { radius },
                    link_from_shape: identity_rows(),
                })
                .collect(),
            pairs: vec![LinkPair {
                links: ["a".into(), "b".into()],
                gap,
            }],
        }
    }

    fn placed(b: Vector3<f64>) -> LinkTransforms {
        LinkTransforms::from([
            ("a".into(), Matrix4::identity()),
            ("b".into(), Translation3::from(b).to_homogeneous()),
        ])
    }

    #[test]
    fn clearance_retains_a_rest_pair_whose_lower_bound_alone_falls_inside_the_gap() {
        // The spheres are 0.005001 m apart, outside the 0.0050008 m gap. A
        // lower bound may sit up to GJK_TOLERANCE below the separation; the
        // reference GJK's bound for this direction stops inside the gap.
        // Parry's sphere distance is exact, so the pair is retained either way.
        let spec = sphere_pair(0.05, 0.0050008);
        let rest = placed(Vector3::new(0.0630006, 0.0840008, 0.0));
        let lower = reference::separating_plane(
            &spec.shapes[0].shape,
            &rest["a"],
            &spec.shapes[1].shape,
            &rest["b"],
        )
        .margin;
        assert!(lower < spec.pairs[0].gap, "lower bound {lower}");
        let clearance = Clearance::prepare(&spec, &[], &rest).unwrap();
        assert_eq!(clearance.pairs(), &spec.pairs[..]);
        assert!(clearance.excluded().is_empty());
        // A pair proven inside the gap at rest is still excluded.
        let inside =
            Clearance::prepare(&spec, &[], &placed(Vector3::new(0.104, 0.0, 0.0))).unwrap();
        assert!(inside.pairs().is_empty());
        assert!(matches!(
            inside.excluded()[0].reason,
            ExclusionReason::InsideRestGap { margin } if margin < 0.0
        ));
    }

    #[test]
    fn clearance_reports_overlap_shallower_than_the_distance_tolerance() {
        let depth = 5e-6;
        assert!(depth < GJK_TOLERANCE);
        let on_axis = Vector3::x();
        let off_axis = Vector3::new(0.3, -0.5, 0.7).normalize();
        for gap in [0.0, DEFAULT_GAP] {
            let spec = sphere_pair(0.05, gap);
            let clearance = Clearance::prepare(&spec, &[], &placed(Vector3::x() * 0.5)).unwrap();
            for direction in [on_axis, off_axis] {
                let pose = placed(direction * (0.1 - depth));
                assert_eq!(
                    clearance.pair_breach(0, &pose).unwrap(),
                    Some(true),
                    "gap {gap}, direction {direction:?}"
                );
                near(clearance.evaluate(&pose).unwrap()[0], -gap);
            }
        }
    }

    #[test]
    fn cylinder_lower_bound_holds_for_a_point_just_beyond_its_rim() {
        let cylinder = Shape::Cylinder {
            radius: 0.1,
            half_length: 0.1,
        };
        let point = Shape::Sphere { radius: 0.0 };
        // Beyond the rim both radially and axially, so the separation is the
        // offset's length. GJK's search direction there is tiny and nearly
        // axial, which is where the rim must still be chosen.
        let offset = Vector3::new(5e-13, 0.0, 2e-12);
        let placement = Translation3::from(Vector3::new(0.1, 0.0, 0.1) + offset).to_homogeneous();
        let lower = distance(&cylinder, &Matrix4::identity(), &point, &placement);
        assert!(
            lower <= offset.norm() + 1e-15,
            "lower bound {lower} above separation {}",
            offset.norm()
        );
    }

    #[test]
    fn clearance_reports_depth_scaled_to_the_coordinates() {
        let spec = sphere_pair(0.05, 0.0);
        let clearance = Clearance::prepare(&spec, &[], &placed(Vector3::x())).unwrap();
        // Overlap of 1e-7 m, far below the distance tolerance.
        let overlapping = placed(Vector3::x() * 0.0999999);
        assert_eq!(clearance.pair_breach(0, &overlapping).unwrap(), Some(true));
        // Exact tangency is not a breach of a zero gap.
        let tangent = placed(Vector3::x() * 0.1);
        assert_eq!(clearance.pair_breach(0, &tangent).unwrap(), None);
    }

    #[test]
    fn clearance_reports_no_depth_for_tangent_spheres_smaller_than_roundoff_cutoffs() {
        let radius = 1e-8;
        let tangent = placed(Vector3::x() * 2.0 * radius);
        for (gap, expected) in [(0.0, None), (DEFAULT_GAP, Some(false))] {
            let spec = sphere_pair(radius, gap);
            let clearance = Clearance::prepare(&spec, &[], &placed(Vector3::x())).unwrap();
            assert_eq!(
                clearance.pair_breach(0, &tangent).unwrap(),
                expected,
                "gap {gap}"
            );
        }
    }

    #[test]
    fn clearance_reports_no_depth_for_contact_between_degenerate_shapes() {
        let point = |link: &str| LinkShape {
            link: link.into(),
            shape: Shape::Sphere { radius: 0.0 },
            link_from_shape: identity_rows(),
        };
        let plate = |link: &str| LinkShape {
            link: link.into(),
            shape: Shape::ConvexHull {
                points: vec![[0.0, 0.0, 0.0], [0.1, 0.0, 0.0], [0.0, 0.1, 0.0]],
            },
            link_from_shape: identity_rows(),
        };
        // Rotating a flat hull's points leaves them coplanar only to rounding.
        let rotation = UnitQuaternion::from_euler_angles(0.3, -0.7, 1.1);
        let tilted_plate = |link: &str| LinkShape {
            link: link.into(),
            shape: Shape::ConvexHull {
                points: [
                    [0.0, 0.0, 0.0],
                    [0.1, 0.0, 0.0],
                    [0.0, 0.1, 0.0],
                    [0.07, 0.07, 0.0],
                ]
                .map(|point| (rotation * Vector3::from(point)).into())
                .to_vec(),
            },
            link_from_shape: identity_rows(),
        };
        let solid = |link: &str| LinkShape {
            link: link.into(),
            shape: Shape::Sphere { radius: 0.05 },
            link_from_shape: identity_rows(),
        };
        let pair = |gap| LinkPair {
            links: ["a".into(), "b".into()],
            gap,
        };
        let far = placed(Vector3::x());
        let touching = placed(Vector3::zeros());
        let cases = [
            (point("a"), point("b"), Some(false)),
            (plate("a"), plate("b"), Some(false)),
            (point("a"), plate("b"), Some(false)),
            (tilted_plate("a"), tilted_plate("b"), Some(false)),
            // A degenerate shape inside a solid one does penetrate it.
            (point("a"), solid("b"), Some(true)),
            (plate("a"), solid("b"), Some(true)),
        ];
        for (a, b, expected) in cases {
            let spec = ClearanceSpec {
                shapes: vec![a, b],
                pairs: vec![pair(DEFAULT_GAP)],
            };
            let clearance = Clearance::prepare(&spec, &[], &far).unwrap();
            assert_eq!(
                clearance.pair_breach(0, &touching).unwrap(),
                expected,
                "{:?} against {:?}",
                spec.shapes[0].shape,
                spec.shapes[1].shape
            );
        }
    }

    #[test]
    fn clearance_rejects_non_rigid_shape_and_link_transforms() {
        let collapse = Matrix4::from_diagonal(&nalgebra::Vector4::new(0.0, 0.0, 0.0, 1.0));
        let mut spec = sphere_pair(0.05, DEFAULT_GAP);
        let far = placed(Vector3::x());
        let clearance = Clearance::prepare(&spec, &[], &far).unwrap();
        // Collapsed placements would turn both spheres into coincident points.
        let collapsed = LinkTransforms::from([("a".into(), collapse), ("b".into(), collapse)]);
        assert!(clearance.pair_breach(0, &collapsed).is_err());
        assert!(clearance.evaluate(&collapsed).is_err());
        assert!(clearance.pair_clearance(0, &collapsed).is_err());
        let scaled = Matrix4::new_scaling(1.1);
        let mut stretched = far.clone();
        stretched.insert("b".into(), scaled);
        assert!(clearance.evaluate(&stretched).is_err());
        for shape in &mut spec.shapes {
            shape.link_from_shape = [[0.0; 4], [0.0; 4], [0.0; 4], [0.0, 0.0, 0.0, 1.0]];
        }
        assert!(Clearance::prepare(&spec, &[], &far).is_err());
    }

    #[test]
    fn clearance_swept_bound_uses_shape_offset_and_link_motion() {
        let mut offset = identity_rows();
        offset[0][3] = 0.15;
        let spec = ClearanceSpec {
            shapes: vec![
                LinkShape {
                    link: "arm".into(),
                    shape: Shape::Sphere { radius: 0.05 },
                    link_from_shape: offset,
                },
                LinkShape {
                    link: "base".into(),
                    shape: Shape::Sphere { radius: 0.05 },
                    link_from_shape: identity_rows(),
                },
            ],
            pairs: vec![LinkPair {
                links: ["arm".into(), "base".into()],
                gap: DEFAULT_GAP,
            }],
        };
        let rest = link_transforms(&[("arm", 0.0), ("base", 0.5)]);
        let clearance = Clearance::prepare(&spec, &[], &rest).unwrap();
        let motion = BTreeMap::from([
            (
                "arm".into(),
                LinkMotion {
                    translation: 0.02,
                    rotation: 0.3,
                },
            ),
            ("base".into(), LinkMotion::default()),
        ]);
        let lower = clearance.swept_lower_bounds(&rest, &motion).unwrap()[0];
        near(lower, 0.245 - 0.02 - 2.0 * 0.15_f64.sin() * 0.20);
        for t in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let mut pose = rest.clone();
            pose.insert(
                "arm".into(),
                Isometry3::from_parts(
                    Translation3::new(0.02 * t, 0.0, 0.0),
                    UnitQuaternion::from_axis_angle(&Vector3::z_axis(), 0.3 * t),
                )
                .to_homogeneous(),
            );
            assert!(clearance.evaluate(&pose).unwrap()[0] >= lower);
        }
        assert!(clearance
            .swept_lower_bounds(&rest, &BTreeMap::new())
            .is_err());
        let mut scaled = rest;
        scaled.get_mut("arm").unwrap()[(0, 0)] = 1.1;
        assert!(clearance.swept_lower_bounds(&scaled, &motion).is_err());
    }

    fn rows(matrix: &Matrix4<f64>) -> [[f64; 4]; 4] {
        std::array::from_fn(|i| std::array::from_fn(|j| matrix[(i, j)]))
    }

    #[test]
    fn clearance_rejects_mirrored_shape_and_link_transforms() {
        let mirror = UnitQuaternion::from_euler_angles(0.4, -1.2, 2.1).to_homogeneous()
            * Matrix4::from_diagonal(&nalgebra::Vector4::new(-1.0, 1.0, 1.0, 1.0));
        let spec = ClearanceSpec {
            shapes: vec![
                LinkShape {
                    link: "a".into(),
                    shape: Shape::Box {
                        half_extents: [0.1267, 0.0966, 0.1115],
                    },
                    link_from_shape: rows(&mirror),
                },
                LinkShape {
                    link: "b".into(),
                    shape: Shape::Box {
                        half_extents: [0.0509, 0.1488, 0.0568],
                    },
                    link_from_shape: identity_rows(),
                },
            ],
            pairs: vec![LinkPair {
                links: ["a".into(), "b".into()],
                gap: 0.04984,
            }],
        };
        let far = placed(Vector3::new(0.5, 0.0, 0.0));
        let error = Clearance::prepare(&spec, &[], &far).unwrap_err();
        assert!(error.to_string().contains("mirrored"), "{error}");
        let mut unmirrored = spec.clone();
        unmirrored.shapes[0].link_from_shape = identity_rows();
        let clearance = Clearance::prepare(&unmirrored, &[], &far).unwrap();
        let mut mirrored_link = far.clone();
        mirrored_link.insert("b".into(), far["b"] * mirror);
        assert!(clearance.evaluate(&mirrored_link).is_err());
        assert!(clearance.pair_breach(0, &mirrored_link).is_err());
    }

    #[test]
    fn rest_exclusion_needs_an_upper_bound_inside_the_gap() {
        // A loose lower bound inside the gap, points found outside it.
        assert_eq!(rest_exclusion(-0.001, 0.0051, 0.005), None);
        assert_eq!(
            rest_exclusion(-0.001, 0.0049, 0.005),
            Some(ExclusionReason::InsideRestGap { margin: -0.001 })
        );
    }

    #[test]
    fn clearance_reports_distances_too_large_to_square_as_errors() {
        let t = 1e160;
        let spec = ClearanceSpec {
            shapes: ["a", "b"]
                .into_iter()
                .map(|link| LinkShape {
                    link: link.into(),
                    shape: Shape::Box {
                        half_extents: [0.1; 3],
                    },
                    link_from_shape: identity_rows(),
                })
                .collect(),
            pairs: vec![LinkPair {
                links: ["a".into(), "b".into()],
                gap: DEFAULT_GAP,
            }],
        };
        let clearance = Clearance::prepare(&spec, &[], &placed(Vector3::x())).unwrap();
        let huge = placed(Vector3::new(t, t, 0.0));
        assert!(clearance.evaluate(&huge).is_err());
        assert!(clearance.pair_breach(0, &huge).is_err());
        assert!(Clearance::prepare(&spec, &[], &huge).is_err());
        let shape = &spec.shapes[0].shape;
        assert!(distance(shape, &Matrix4::identity(), shape, &huge["b"]).is_nan());
    }

    #[test]
    fn clearance_reports_depth_for_a_solid_hull_far_from_its_origin() {
        // A cube hull centred 5 m along X, and a sphere overlapping its +X
        // face by 1e-7 m: deeper than the certified depth, shallower than
        // insetting about the hull's origin instead of its centre would move
        // that face.
        let cube = (0..8)
            .map(|corner| {
                let sign = |bit: u32| {
                    if corner & (1 << bit) == 0 {
                        -0.05
                    } else {
                        0.05
                    }
                };
                [5.0 + sign(0), sign(1), sign(2)]
            })
            .collect();
        let spec = ClearanceSpec {
            shapes: vec![
                LinkShape {
                    link: "a".into(),
                    shape: Shape::ConvexHull { points: cube },
                    link_from_shape: identity_rows(),
                },
                LinkShape {
                    link: "b".into(),
                    shape: Shape::Sphere { radius: 0.05 },
                    link_from_shape: identity_rows(),
                },
            ],
            pairs: vec![LinkPair {
                links: ["a".into(), "b".into()],
                gap: 0.0,
            }],
        };
        let clearance = Clearance::prepare(&spec, &[], &placed(Vector3::x() * 7.0)).unwrap();
        let overlapping = placed(Vector3::x() * (5.1 - 1e-7));
        assert_eq!(clearance.pair_breach(0, &overlapping).unwrap(), Some(true));
    }

    #[test]
    fn clearance_reports_zero_never_a_negative_margin_for_touching_shapes() {
        let shapes = [
            Shape::Sphere { radius: 0.05 },
            Shape::Box {
                half_extents: [0.05, 0.03, 0.04],
            },
            Shape::Cylinder {
                radius: 0.05,
                half_length: 0.03,
            },
        ];
        for a in &shapes {
            for b in &shapes {
                for step in 0..200 {
                    let angle = step as f64 * 0.0314;
                    let direction = Vector3::new(angle.cos(), angle.sin(), 0.3 * angle.sin());
                    // Push b toward a until they touch, then just past it.
                    let (mut near, mut far) = (0.0, 1.0);
                    for _ in 0..60 {
                        let middle = 0.5 * (near + far);
                        let frame = Translation3::from(direction * middle).to_homogeneous();
                        if distance(a, &Matrix4::identity(), b, &frame) > 0.0 {
                            far = middle;
                        } else {
                            near = middle;
                        }
                    }
                    for t in [near, far] {
                        let frame = Translation3::from(direction * t).to_homogeneous();
                        let witness = separating_plane(a, &Matrix4::identity(), b, &frame);
                        assert!(witness.margin >= 0.0, "{a:?}, {b:?}: {}", witness.margin);
                    }
                }
            }
        }
    }
}
