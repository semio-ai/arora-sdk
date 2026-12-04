//! Clearance margins for declared pairs of links with convex geometry.
//!
//! Prepare the declaration once at the rig's rest state. At each pose,
//! evaluate it with the current link transforms. An enforcing solver uses
//! the resulting margins as constraints. A reporting caller evaluates them
//! separately on the solved state.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{ensure, Context, Result};
use nalgebra::{DMatrix, DVector, Matrix4, Translation3, Vector3};
use serde::{Deserialize, Serialize};

/// Default required separation of two links, in metres.
pub const DEFAULT_GAP: f64 = 0.005;
/// GJK stops when its upper and lower distance bounds differ by this many metres.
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
                // and choosing it otherwise overstates GJK's lower bound.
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
    shape: Shape,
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
                    shape: shape.shape.clone(),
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
                let margin = clearance.margin(pair, rest)?;
                clearance
                    .proven_inside_gap(pair, rest)?
                    .then_some(ExclusionReason::InsideRestGap { margin })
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

    /// Bound the geometric margin for every retained pair throughout an
    /// interval. Supply transforms at a reference pose and per-link bounds
    /// on motion relative to that pose, including zeros for fixed links. The
    /// transforms must be rigid throughout the interval.
    ///
    /// The reference GJK lower bound minus maximum point travel on both links
    /// bounds the true separation throughout the interval. A later numerical
    /// GJK evaluation can report a lower value. Callers that enforce a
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
    /// negative perturbation, using [`DIFFERENCE_STEP`] in those coordinates.
    /// Empty row selection does not evaluate the transform function.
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
                gradients[(row, column)] =
                    (self.margin(pair, &forward)? - self.margin(pair, &backward)?) / (plus - minus);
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
    /// it. That depth scales with the coordinates because GJK's contact error
    /// does.
    /// Contact that cannot establish depth, including exact tangency, overlap
    /// shallower than the certified depth, and contact between degenerate
    /// shapes such as points, segments and flat hulls, reports a clearance
    /// breach without depth.
    pub fn pair_breach(&self, row: usize, transforms: &LinkTransforms) -> Result<Option<bool>> {
        let pair = self.pairs.get(row).context("unknown clearance row")?;
        let [a, b] = pair.links.each_ref();
        let mut breach = false;
        for (a_shape, frame_from_a, b_shape, frame_from_b) in self.placed_pairs(pair, transforms)? {
            let closest = separating_plane(a_shape, &frame_from_a, b_shape, &frame_from_b);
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

    /// Whether some shape pair has points closer than the gap. Each GJK upper
    /// bound is the distance between a point of each shape, so it proves a
    /// breach that a lower bound can only fail to rule out.
    fn proven_inside_gap(&self, pair: &LinkPair, transforms: &LinkTransforms) -> Result<bool> {
        for (a, frame_from_a, b, frame_from_b) in self.placed_pairs(pair, transforms)? {
            let closest = separating_plane(a, &frame_from_a, b, &frame_from_b);
            ensure!(
                closest.margin.is_finite(),
                "non-finite clearance for pair {:?}",
                pair.links
            );
            if closest.distance_upper < pair.gap {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn margin(&self, pair: &LinkPair, transforms: &LinkTransforms) -> Result<f64> {
        Ok(self.witness(pair, transforms)?.margin)
    }

    fn placed_pairs<'a>(
        &'a self,
        pair: &LinkPair,
        transforms: &'a LinkTransforms,
    ) -> Result<impl Iterator<Item = (&'a Shape, Matrix4<f64>, &'a Shape, Matrix4<f64>)> + 'a> {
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
                (&a_shape.shape, frame_from_a, &b_shape.shape, frame_from_b)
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
            let closest = separating_plane(a, &frame_from_a, b, &frame_from_b);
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

/// Depth that [`Clearance::pair_breach`] certifies, relative to the largest
/// coordinate magnitude GJK handles for a shape pair. GJK's contact report
/// can be wrong by its coordinate roundoff, near 1e-16 relative, and by the
/// 1e-12 barycentric tolerance of its enclosure test over a simplex no wider
/// than twice that magnitude. This sits two orders above both, and still
/// resolves overlap far shallower than [`GJK_TOLERANCE`] at robot scale.
const DEPTH_CERTIFICATE: f64 = 1e-9;

/// Shrink a solid shape about its centre so every point of the result is at
/// least `depth` inside the original. The ball of [`Shape::inner_radius`]
/// about the centre lies in the shape, so by convexity scaling by `1 - α`
/// leaves a ball of `α` times that radius about every scaled point. Returns
/// `None` when the shape is not solid or too small to hold that depth.
fn inset(shape: &Shape, frame: &Matrix4<f64>, depth: f64) -> Option<Matrix4<f64>> {
    let amount = depth / shape.inner_radius();
    if !(0.0..1.0).contains(&amount) {
        return None;
    }
    let center = shape.center();
    let local = Translation3::from(center * amount).to_homogeneous()
        * Matrix4::new_nonuniform_scaling(&Vector3::repeat(1.0 - amount));
    Some(frame * local)
}

/// Whether two placed shapes overlap with certified depth. Each solid shape
/// is shrunk by a depth well above GJK's contact error, so shapes that only
/// touch end up at least that depth apart. If GJK then finds points of the
/// shrunk shapes within half that depth of each other, a point of one shape
/// lies at least half the depth inside every solid shape of the pair. The
/// test does not need GJK to enclose the origin, which it can fail to do when
/// its simplex passes through the origin only to within roundoff.
fn certified_depth(
    a: &Shape,
    frame_from_a: &Matrix4<f64>,
    b: &Shape,
    frame_from_b: &Matrix4<f64>,
) -> bool {
    let magnitude = frame_from_a.fixed_view::<3, 1>(0, 3).norm()
        + frame_from_b.fixed_view::<3, 1>(0, 3).norm()
        + a.radius()
        + b.radius();
    let depth = DEPTH_CERTIFICATE * magnitude;
    match (inset(a, frame_from_a, depth), inset(b, frame_from_b, depth)) {
        (None, None) => false,
        (inset_a, inset_b) => {
            let inset_a = inset_a.unwrap_or(*frame_from_a);
            let inset_b = inset_b.unwrap_or(*frame_from_b);
            separating_plane(a, &inset_a, b, &inset_b).distance_upper <= 0.5 * depth
        }
    }
}

/// Largest [`rotation_defect`] accepted as rigid, allowing for roundoff in
/// composed rotations.
const RIGIDITY_TOLERANCE: f64 = 1e-6;

/// Distances are only preserved by a rigid placement. A scaling or collapsing
/// linear part would shrink shapes toward points, so GJK would measure
/// different geometry from the one declared and could report false contact.
fn rigid_transform(transform: &Matrix4<f64>) -> bool {
    transform.iter().all(|x| x.is_finite())
        && transform.row(3).iter().copied().eq([0.0, 0.0, 0.0, 1.0])
        && rotation_defect(transform) <= RIGIDITY_TOLERANCE
}

/// The Frobenius norm of RᵀR − I bounds its operator norm. This gives an
/// upper bound on point stretch even with roundoff in the rotation matrix.
fn rotation_defect(transform: &Matrix4<f64>) -> f64 {
    let rotation = transform.fixed_view::<3, 3>(0, 0);
    (rotation.transpose() * rotation - nalgebra::Matrix3::identity()).norm()
}

fn placed_support(shape: &Shape, transform: &Matrix4<f64>, d: Vector3<f64>) -> Vector3<f64> {
    let rotation = transform.fixed_view::<3, 3>(0, 0).into_owned();
    // GJK's search direction shrinks toward zero near contact. Rescaling it
    // keeps the squares that shape supports take from underflowing, which
    // would otherwise turn a nonzero direction into a zero one.
    let largest = d.amax();
    let d = if largest > 0.0 { d / largest } else { d };
    let local = shape.support(rotation.transpose() * d);
    rotation * local + transform.fixed_view::<3, 1>(0, 3)
}

/// The point of the convex hull of `points` closest to the origin, and the
/// points that span it (at most four, or fewer when it lies on a face).
/// Every subset is tried; the closest whose projection lies inside it wins.
fn closest_on_simplex(points: &[Vector3<f64>]) -> (Vector3<f64>, Vec<Vector3<f64>>) {
    let n = points.len();
    let mut best: Option<(f64, Vector3<f64>, Vec<Vector3<f64>>)> = None;
    for mask in 1u32..(1 << n) {
        let subset: Vec<Vector3<f64>> = (0..n)
            .filter(|index| mask & (1 << index) != 0)
            .map(|index| points[index])
            .collect();
        // Closest point of the affine hull: origin minus the projection,
        // solving for weights on the edges from the first point.
        let first = subset[0];
        let edges: Vec<Vector3<f64>> = subset[1..].iter().map(|p| p - first).collect();
        let k = edges.len();
        let mut weights = vec![0.0; k];
        if k > 0 {
            let mut gram = nalgebra::DMatrix::<f64>::zeros(k, k);
            let mut rhs = nalgebra::DVector::<f64>::zeros(k);
            for i in 0..k {
                for j in 0..k {
                    gram[(i, j)] = edges[i].dot(&edges[j]);
                }
                rhs[i] = -edges[i].dot(&first);
            }
            match gram.lu().solve(&rhs) {
                Some(solution) => weights.copy_from_slice(solution.as_slice()),
                None => continue,
            }
        }
        let leading = 1.0 - weights.iter().sum::<f64>();
        if leading < -1e-12 || weights.iter().any(|w| *w < -1e-12) {
            continue;
        }
        let point = first
            + edges
                .iter()
                .zip(&weights)
                .map(|(e, w)| e * *w)
                .sum::<Vector3<f64>>();
        let distance = point.norm();
        if best.as_ref().is_none_or(|(d, ..)| distance < *d - 1e-15) {
            best = Some((distance, point, subset));
        }
    }
    let (_, point, subset) = best.expect("a single point is always a valid subset");
    (point, subset)
}

/// A GJK lower bound on the separation of two convex shapes in metres.
/// Overlap returns zero. The search stops when the upper bound is within
/// [`GJK_TOLERANCE`] of a positive lower bound, when it encloses the origin
/// or reaches it exactly, or when it reaches its iteration cap.
/// Supply finite shape dimensions and shape-to-frame rigid transforms with
/// both shapes in the same frame. The order of the operands is significant
/// for floating-point rounding.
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
    let support = |d| {
        [
            placed_support(a, frame_from_a, d),
            placed_support(b, frame_from_b, -d),
        ]
    };
    let [a, b] = support(Vector3::x());
    let mut v = a - b;
    let mut simplex = vec![v];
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
    let mut lower = overlap;
    for _ in 0..64 {
        let norm = v.norm();
        if !norm.is_finite() {
            return invalid;
        }
        // Only a support difference exactly at the origin is a contact point.
        // A small nonzero one is still an upper bound on a distance that may
        // be positive, and reporting zero for it would claim contact between
        // shapes that only nearly touch.
        if norm == 0.0 {
            return overlap;
        }
        let points = support(-v);
        let w = points[0] - points[1];
        if !w.iter().all(|x| x.is_finite()) {
            return invalid;
        }
        // Every point of the difference has v·p ≥ v·w: a lower bound.
        let projection = v.dot(&w) / norm;
        if projection > lower.margin {
            lower = PairClearance {
                margin: projection,
                distance_upper: norm,
                normal: v / norm,
                points,
            };
        }
        // Until some direction separates the shapes, a small upper bound may
        // still belong to an overlap, so only a positive lower bound ends the
        // search early.
        if lower.margin > 0.0 && norm - lower.margin <= GJK_TOLERANCE {
            return PairClearance {
                distance_upper: norm,
                ..lower
            };
        }
        simplex.push(w);
        let (closest, kept) = closest_on_simplex(&simplex);
        if kept.len() == 4 {
            return overlap;
        }
        v = closest;
        simplex = kept;
    }
    PairClearance {
        distance_upper: v.norm(),
        ..lower
    }
}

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
        // The spheres are 0.005001 m apart, outside the 0.0050008 m gap, but
        // GJK's lower bound for this direction stops inside it.
        let spec = sphere_pair(0.05, 0.0050008);
        let rest = placed(Vector3::new(0.0630006, 0.0840008, 0.0));
        let lower = distance(
            &spec.shapes[0].shape,
            &rest["a"],
            &spec.shapes[1].shape,
            &rest["b"],
        );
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
}
