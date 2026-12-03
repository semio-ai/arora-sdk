use std::f64::consts::PI;

use nalgebra::Isometry3;

use super::{Rod, Stewart};

impl Stewart {
    /// Lower bounds on the rod and motor margins for every pose within the
    /// given translation and rotation distances of a centre pose.
    pub(crate) fn sweep_lower_bounds(
        &self,
        centre: &Isometry3<f64>,
        translation_radius: f64,
        rotation_radius: f64,
    ) -> Option<Vec<f64>> {
        let mut margins = Vec::with_capacity(3 * self.rods.len());
        for rod in &self.rods {
            margins.extend(rod.sweep_margins(centre, translation_radius, rotation_radius)?);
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
        if reach < 0.0 {
            return None;
        }

        // The coefficient disk bounds the change of atan2. acos decreases
        // across the ratio interval, so the selected branch gives both
        // endpoints of the motor angle interval before wrapping.
        let phase = b.atan2(a);
        let phase_motion = (coefficient_motion / radius).asin() + padding;
        let branch_low = self.branch * ratio_high.acos();
        let branch_high = self.branch * ratio_low.acos();
        let mut lower = phase - phase_motion + branch_low.min(branch_high);
        let mut upper = phase + phase_motion + branch_low.max(branch_high);
        if !lower.is_finite() || !upper.is_finite() {
            return None;
        }
        let turns = ((lower + PI) / (2.0 * PI)).floor();
        lower -= turns * 2.0 * PI;
        upper -= turns * 2.0 * PI;
        if upper >= PI {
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
        Some([reach, lower, upper])
    }
}

#[cfg(test)]
mod tests {
    use nalgebra::{Translation3, UnitQuaternion, Vector3};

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
        let bounds = rod.sweep_margins(&centre, 0.0, rotation).unwrap();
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
        let bounds = rod.sweep_margins(&centre, translation, 0.0).unwrap();
        let endpoint = Translation3::new(translation, 0.0, 0.0) * centre;
        let (_, ratio) = rod.solution(&endpoint);
        assert!(bounds[0] <= 1.0 - ratio.abs(), "{bounds:?}, ratio {ratio}");
    }

    #[test]
    fn stewart_swept_bounds_enclose_translating_and_rotating_rod() {
        let mut rod = test_rod(1.0, Vector3::new(0.2, -0.3, 0.1));
        let centre = Isometry3::translation(0.8, 0.3, 0.0);
        let translation = Vector3::new(0.01, -0.01, 0.015);
        let rotation = Vector3::new(0.02, 0.005, -0.015);
        let bounds = rod
            .sweep_margins(&centre, translation.norm(), rotation.norm())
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
        assert!(rod.sweep_margins(&centre, 2.0, 0.0).is_none());

        rod.length = 5.0_f64.sqrt();
        let seam = Isometry3::translation(0.8, 1.3, -0.1);
        let margins = rod.sweep_margins(&seam, 0.000_1, 0.0).unwrap();
        assert!(margins[1] < 0.0 && margins[2] < 0.0);
    }
}
