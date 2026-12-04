//! An independent GJK over the declared shapes' own support functions. The
//! parity test checks parry's results against it.

use nalgebra::{Matrix4, Vector3};

use super::{placed_support, PairClearance, Shape, GJK_TOLERANCE};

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

pub(super) fn separating_plane(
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
