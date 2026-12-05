use std::f64::consts::PI;

use nalgebra::{Isometry3, Vector3};

use super::{Rod, Stewart};

impl Stewart {
    /// Lower bounds on rod and motor margins along a segment in a linear
    /// translation and rotation-vector chart. The centre is the segment's
    /// midpoint, and the radii bound its pose motion from that midpoint.
    /// Half the rotation-vector change also bounds the angular radius.
    pub(crate) fn sweep_lower_bounds(
        &self,
        centre: &Isometry3<f64>,
        translation_radius: f64,
        rotation_radius: f64,
        from: &Isometry3<f64>,
        to: &Isometry3<f64>,
    ) -> Option<Vec<f64>> {
        let mut margins = Vec::with_capacity(3 * self.rods.len());
        for rod in &self.rods {
            margins.extend(rod.sweep_margins(
                centre,
                translation_radius,
                rotation_radius,
                Some([from, to]),
            )?);
        }
        Some(margins)
    }
}

impl Rod {
    fn sweep_margins(
        &self,
        centre: &Isometry3<f64>,
        translation_radius: f64,
        rotation_radius: f64,
        segment: Option<[&Isometry3<f64>; 2]>,
    ) -> Option<[f64; 3]> {
        let q = self
            .frame
            .inverse_transform_point(&centre.transform_point(&self.anchor.into()))
            .coords;
        let along = self.axis.into_inner() * self.axis.dot(&self.horn);
        let across = self.horn - along;
        let a = q.dot(&across);
        let b = q.dot(&self.axis.cross(&across));
        let c = (self.horn.norm_squared() + q.norm_squared() - self.length * self.length) / 2.0
            - q.dot(&along);
        let radius = a.hypot(b);
        // Bound the anchor motion in the motor frame. The two coefficients
        // a and b are orthogonal projections scaled by the horn radius.
        let padding = 32.0 * f64::EPSILON;
        let anchor_motion =
            translation_radius + self.anchor.norm() * rotation_radius + padding * (1.0 + q.norm());
        let coefficient_motion = across.norm() * anchor_motion;
        let radius_lower = radius - coefficient_motion;
        if !radius_lower.is_finite() || radius_lower <= 0.0 {
            return None;
        }
        // c changes by (q - along)·dq + |dq|²/2.
        let c_motion = ((q - along).norm() + anchor_motion / 2.0) * anchor_motion;
        let ratio = c / radius;
        let ratio_motion = (c_motion + ratio.abs() * coefficient_motion) / radius_lower
            + padding * (1.0 + ratio.abs());
        let ratio_low = ratio - ratio_motion;
        let ratio_high = ratio + ratio_motion;
        let reach = 1.0 - ratio_low.abs().max(ratio_high.abs());

        // The coefficient disk bounds the change of atan2. acos decreases
        // across the ratio interval, so the selected branch gives both
        // endpoints of the motor angle interval before wrapping.
        let phase = b.atan2(a);
        let phase_motion = (coefficient_motion / radius).asin() + padding;
        let branch_low = self.branch * ratio_high.clamp(-1.0, 1.0).acos();
        let branch_high = self.branch * ratio_low.clamp(-1.0, 1.0).acos();
        let mut lower = phase - phase_motion + branch_low.min(branch_high);
        let mut upper = phase + phase_motion + branch_low.max(branch_high);
        if !lower.is_finite() || !upper.is_finite() {
            return None;
        }
        let turns = ((lower + PI) / (2.0 * PI)).floor();
        lower -= turns * 2.0 * PI;
        upper -= turns * 2.0 * PI;
        let wraps = upper >= PI;
        if wraps {
            (lower, upper) = (-PI, PI);
        }
        let lower = if self.motor.min == f64::NEG_INFINITY {
            1.0
        } else {
            lower - self.motor.min
        };
        let upper = if self.motor.max == f64::INFINITY {
            1.0
        } else {
            self.motor.max - upper
        };
        let mut bounds = [reach, lower, upper];
        if let Some([from, to]) = segment.filter(|_| bounds.iter().any(|&bound| bound < 0.0)) {
            let motor_anchor = |pose: &Isometry3<f64>| {
                self.frame
                    .inverse_transform_point(&pose.transform_point(&self.anchor.into()))
                    .coords
            };
            let from_anchor = motor_anchor(from);
            let chord = motor_anchor(to) - from_anchor;
            // Along a linear rotation-vector segment, the second derivative
            // of the rotation matrix exponential is bounded by the squared
            // rotation-vector change. The velocity differs from its mean
            // (the chord) by at most half that acceleration bound.
            let velocity_error =
                2.0 * self.anchor.norm() * rotation_radius.powi(2) + padding * (1.0 + q.norm());
            let moving_inward = |horn: Vector3<f64>, sign: f64| {
                let radial = q - horn;
                let rate_error =
                    anchor_motion * chord.norm() + (radial.norm() + anchor_motion) * velocity_error;
                sign * radial.dot(&chord) > rate_error
            };
            let (from_angle, from_ratio) = self.solution(from);
            let cross = self.axis.cross(&across);
            if reach < 0.0 {
                // Project the two coefficients onto their unit direction at
                // the start. This lower-bounds their norm and is exact at
                // the start. Each resulting inequality is a squared distance
                // from the anchor to a fixed point on the horn's circle.
                let a = from_anchor.dot(&across);
                let b = from_anchor.dot(&cross);
                let r = a.hypot(b);
                if r > 0.0 {
                    let projection = (a * across + b * cross) / r;
                    let lower_ok = ratio_low >= -1.0
                        || (from_ratio >= -1.0 && moving_inward(along - projection, 1.0));
                    let upper_ok = ratio_high <= 1.0
                        || (from_ratio <= 1.0 && moving_inward(along + projection, -1.0));
                    if lower_ok && upper_ok {
                        bounds[0] = 0.0;
                    }
                }
            }
            if !wraps {
                let phase = phase - turns * 2.0 * PI;
                let (branch_min, branch_max) = if self.branch > 0.0 {
                    (0.0, PI)
                } else {
                    (-PI, 0.0)
                };
                for (row, limit, direction) in [(1, self.motor.min, 1.0), (2, self.motor.max, -1.0)]
                {
                    let relative = limit - phase;
                    if bounds[row] < 0.0
                        && direction * (from_angle - limit) >= 0.0
                        && relative - phase_motion >= branch_min
                        && relative + phase_motion <= branch_max
                    {
                        // On this branch, the sign of the squared rod length
                        // error at the limiting motor angle determines which
                        // side of the limit contains the solution.
                        let horn = along + across * limit.cos() + cross * limit.sin();
                        if moving_inward(horn, -direction * self.branch) {
                            bounds[row] = 0.0;
                        }
                    }
                }
            }
        }
        Some(bounds)
    }
}

#[cfg(test)]
mod tests {
    use nalgebra::{Translation3, UnitQuaternion};

    use super::*;
    use crate::chain::Dof;

    fn test_rod(length: f64, anchor: Vector3<f64>) -> Rod {
        Rod {
            motor: Dof {
                id: "motor".into(),
                name: "Motor".into(),
                min: -2.0,
                max: 2.0,
                default: 0.0,
            },
            frame: Isometry3::identity(),
            axis: Vector3::z_axis(),
            horn: Vector3::x(),
            length,
            anchor,
            branch: 1.0,
        }
    }

    #[test]
    fn a_swept_rod_accounts_for_anchor_motion_from_rotation_alone() {
        let rod = test_rod(3.0_f64.sqrt(), Vector3::x());
        let centre = Isometry3::translation(0.0, 1.0, 0.0);
        let rotation = 0.02;
        let bounds = rod.sweep_margins(&centre, 0.0, rotation, None).unwrap();
        let endpoint = Isometry3::from_parts(
            centre.translation,
            UnitQuaternion::from_axis_angle(&Vector3::z_axis(), rotation),
        );
        let (_, ratio) = rod.solution(&endpoint);
        assert!(bounds[0] <= 1.0 - ratio.abs(), "{bounds:?}, ratio {ratio}");
    }

    #[test]
    fn a_swept_rod_accounts_for_change_in_the_rod_length_equation() {
        let rod = test_rod(2.0_f64.sqrt(), Vector3::zeros());
        let centre = Isometry3::translation(1.0, 0.0, 0.0);
        let translation = 0.01;
        let bounds = rod.sweep_margins(&centre, translation, 0.0, None).unwrap();
        let endpoint = Translation3::new(translation, 0.0, 0.0) * centre;
        let (_, ratio) = rod.solution(&endpoint);
        assert!(bounds[0] <= 1.0 - ratio.abs(), "{bounds:?}, ratio {ratio}");
    }

    #[test]
    fn sweep_can_retreat_from_exact_rod_reach() {
        let rod = test_rod(1.0, Vector3::zeros());
        let from = Isometry3::translation(2.0, 0.0, 0.0);
        let to = Isometry3::translation(1.96, 0.0, 0.0);
        let mid = Isometry3::translation(1.98, 0.0, 0.0);
        assert_eq!(rod.solution(&from).1, 1.0);

        let bounds = rod
            .sweep_margins(&mid, 0.02, 0.0, Some([&from, &to]))
            .unwrap();
        assert!(bounds.iter().all(|&bound| bound >= 0.0), "{bounds:?}");
    }

    #[test]
    fn a_swept_rod_resting_on_a_motor_limit_can_leave_inward_only() {
        let mut rod = test_rod(1.0, Vector3::zeros());
        let from = Isometry3::translation(0.8, 0.3, 0.0);
        let (angle, _) = rod.solution(&from);
        rod.motor.max = angle;
        let moved = |dy: f64| Isometry3::translation(0.8, 0.3 + dy, 0.0);
        let (outward, inward) = if rod.solution(&moved(0.01)).0 > angle {
            (moved(0.01), moved(-0.01))
        } else {
            (moved(-0.01), moved(0.01))
        };
        let bound = |to: &Isometry3<f64>| {
            let mid = Isometry3::from_parts(
                Translation3::from((from.translation.vector + to.translation.vector) / 2.0),
                from.rotation,
            );
            rod.sweep_margins(&mid, 0.005, 0.0, Some([&from, to]))
                .unwrap()[2]
        };
        assert!(rod.solution(&outward).0 > rod.motor.max);
        assert!(bound(&outward) < 0.0, "{}", bound(&outward));
        assert!(bound(&inward) >= 0.0, "{}", bound(&inward));
    }

    #[test]
    fn stewart_swept_bounds_enclose_translating_and_rotating_rod() {
        let mut rod = test_rod(1.0, Vector3::new(0.2, -0.3, 0.1));
        let centre = Isometry3::translation(0.8, 0.3, 0.0);
        let translation = Vector3::new(0.01, -0.01, 0.015);
        let rotation = Vector3::new(0.02, 0.005, -0.015);
        let bounds = rod
            .sweep_margins(&centre, translation.norm(), rotation.norm(), None)
            .unwrap();
        assert!(bounds.iter().all(|v| *v > 0.0));
        for sample in -20..=20 {
            let fraction = sample as f64 / 20.0;
            let pose = Isometry3::from_parts(
                Translation3::from(centre.translation.vector + fraction * translation),
                UnitQuaternion::from_scaled_axis(fraction * rotation),
            );
            let (angle, ratio) = rod.solution(&pose);
            let actual = [
                1.0 - ratio.abs(),
                angle - rod.motor.min,
                rod.motor.max - angle,
            ];
            assert!(actual
                .iter()
                .zip(bounds)
                .all(|(&actual, lower)| actual >= lower));
        }
        assert!(rod.sweep_margins(&centre, 2.0, 0.0, None).is_none());

        rod.length = 5.0_f64.sqrt();
        let seam = Isometry3::translation(0.8, 1.3, -0.1);
        let margins = rod.sweep_margins(&seam, 0.000_1, 0.0, None).unwrap();
        assert!(margins[1] < 0.0 && margins[2] < 0.0);
    }
}
