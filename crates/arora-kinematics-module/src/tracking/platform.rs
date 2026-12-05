use nalgebra::{
    DMatrix, DVector, Isometry3, Matrix3, Quaternion, Translation3, UnitQuaternion, Vector3,
};

use super::{differentiate_margins, goal_is_finite, valid_margins, MarginSource, Options, Problem};
use crate::kinematics::{pose_to_array, Goal};
use crate::stewart::{Stewart, MOTOR_SLACK};

/// A Stewart platform tracking a full pose in its root frame.
///
/// Variables are three translation offsets in metres and a rotation
/// vector in radians, in a chart centred on the call's start. Both are
/// expressed in the root frame. The motor angles follow from the pose
/// by closed form on the platform's assembly branch. Construct a new
/// problem around the pose returned by each step.
pub struct PlatformProblem<'a> {
    platform: &'a Stewart,
    goal: &'a Isometry3<f64>,
    origin: &'a Isometry3<f64>,
    projecting: bool,
    extra: Option<&'a dyn MarginSource<Isometry3<f64>>>,
    halt: Option<&'a dyn Fn() -> bool>,
}

impl<'a> PlatformProblem<'a> {
    pub fn new(platform: &'a Stewart, goal: &'a Isometry3<f64>, start: &'a Isometry3<f64>) -> Self {
        Self {
            platform,
            goal,
            origin: start,
            projecting: false,
            extra: None,
            halt: None,
        }
    }

    /// Add enforced margins. For reporting only, evaluate the source
    /// separately on the returned pose.
    pub fn with_margins(mut self, source: &'a dyn MarginSource<Isometry3<f64>>) -> Self {
        self.extra = Some(source);
        self
    }

    /// Boundary projection needs a near-exact pose, irrespective of the
    /// rig's playback tolerances.
    pub(crate) fn for_projection(mut self) -> Self {
        self.projecting = true;
        self
    }

    /// Stop the step between iterations once `halt` holds.
    pub(crate) fn with_halt(mut self, halt: &'a dyn Fn() -> bool) -> Self {
        self.halt = Some(halt);
        self
    }

    /// The chart's origin, as variables.
    pub fn start(&self) -> &[f64; 6] {
        &[0.0; 6]
    }

    /// The root-frame pose at six chart coordinates.
    pub fn pose(&self, variables: &[f64]) -> Isometry3<f64> {
        if variables == self.start() {
            return *self.origin;
        }
        let translation = Vector3::from_column_slice(&variables[..3]);
        let rotation = Vector3::from_column_slice(&variables[3..6]);
        Isometry3::from_parts(
            Translation3::from(self.origin.translation.vector + translation),
            UnitQuaternion::from_scaled_axis(rotation) * self.origin.rotation,
        )
    }

    /// The pose's coordinates in this call's chart. The orientation uses
    /// the shortest rotation from the chart's origin.
    pub fn coordinates(&self, pose: &Isometry3<f64>) -> [f64; 6] {
        let t = pose.translation.vector - self.origin.translation.vector;
        let r = (pose.rotation * self.origin.rotation.inverse()).scaled_axis();
        [t.x, t.y, t.z, r.x, r.y, r.z]
    }

    /// The motor angles for six chart coordinates that the mechanism can
    /// assemble on its configured branch.
    pub fn motors(&self, variables: &[f64]) -> Option<Vec<f64>> {
        if variables.len() != self.variables() {
            return None;
        }
        let pose = self.pose(variables);
        if !self.mechanism_accepts(&pose) {
            return None;
        }
        self.platform.valid(&pose)
    }

    fn rod_margins(&self, pose: &Isometry3<f64>) -> DVector<f64> {
        let mut margins = self.platform.margins(pose);
        for (row, margin) in margins.iter_mut().enumerate() {
            // An unbounded motor side contributes a constant satisfied row.
            if *margin == f64::INFINITY {
                *margin = 1.0;
            } else if row % 3 != 0 {
                // Each rod's reach row is followed by its two motor rows,
                // which allow what `Stewart::valid` allows.
                *margin += MOTOR_SLACK;
            }
        }
        DVector::from_vec(margins)
    }

    fn mechanism_accepts(&self, pose: &Isometry3<f64>) -> bool {
        goal_is_finite(&Goal::Pose(*pose)) && valid_margins(&self.rod_margins(pose))
    }

    /// A full-pose goal fixes all six variables. On the configured
    /// assembly branch, only that pose can reach the exact target.
    fn target_candidate(&self) -> Option<Vec<f64>> {
        let coordinates = self.coordinates(self.goal);
        (self.mechanism_accepts(self.goal) && self.mechanism_accepts(&self.pose(&coordinates)))
            .then(|| coordinates.to_vec())
    }

    fn errors(&self, pose: &Isometry3<f64>) -> (Vector3<f64>, Vector3<f64>) {
        let translation = pose.translation.vector - self.goal.translation.vector;
        let rotation = (pose.rotation * self.goal.rotation.inverse()).scaled_axis();
        (translation, rotation)
    }

    fn pack_residual(&self, translation: Vector3<f64>, rotation: Vector3<f64>) -> DVector<f64> {
        let w = self.platform.solver().rotation_weight;
        DVector::from_column_slice(&[
            translation.x,
            translation.y,
            translation.z,
            w * rotation.x,
            w * rotation.y,
            w * rotation.z,
        ])
    }
}

impl Problem for PlatformProblem<'_> {
    fn variables(&self) -> usize {
        6
    }

    fn bounds(&self, _: usize) -> (f64, f64) {
        (f64::NEG_INFINITY, f64::INFINITY)
    }

    fn cap(&self, i: usize, options: &Options) -> f64 {
        if i < 3 {
            options.max_slide
        } else {
            options.max_step
        }
    }

    fn coupled_step_fraction(
        &self,
        start: &[f64],
        from: &[f64],
        delta: &[f64],
        options: &Options,
    ) -> f64 {
        // Projection keeps the per-axis caps it was written and measured
        // with; no test depends on that choice. The public tracking
        // adapter caps translation and rotation by their norms.
        if self.projecting {
            return 1.0;
        }
        let reach = |range: std::ops::Range<usize>, cap| {
            let offset = Vector3::from_column_slice(&from[range.clone()])
                - Vector3::from_column_slice(&start[range.clone()]);
            ball_step_fraction(offset, Vector3::from_column_slice(&delta[range]), cap)
        };
        reach(0..3, options.max_slide).min(reach(3..6, options.max_step))
    }

    fn residual(&self, x: &[f64]) -> DVector<f64> {
        let (translation, rotation) = self.errors(&self.pose(x));
        self.pack_residual(translation, rotation)
    }

    fn linearize(&self, x: &[f64]) -> (DVector<f64>, DMatrix<f64>) {
        let (translation, rotation) = self.errors(&self.pose(x));
        let chart_rotation = Vector3::from_column_slice(&x[3..6]);
        let orientation = left_jacobian_inverse(rotation)
            * left_jacobian(chart_rotation)
            * self.platform.solver().rotation_weight;
        let mut jacobian = DMatrix::identity(6, 6);
        jacobian.view_mut((3, 3), (3, 3)).copy_from(&orientation);
        (self.pack_residual(translation, rotation), jacobian)
    }

    fn converged(&self, x: &[f64]) -> bool {
        let (translation, rotation) = self.errors(&self.pose(x));
        let solver = self.platform.solver();
        if self.projecting {
            return translation.norm_squared()
                + solver.rotation_weight.powi(2) * rotation.norm_squared()
                <= 1e-18;
        }
        // The same strict comparison as a serial chain's tolerance check.
        translation.norm() < solver.position_tolerance
            && rotation.norm() < solver.rotation_tolerance
    }

    fn target_is_valid(&self) -> bool {
        goal_is_finite(&Goal::Pose(*self.goal))
    }

    fn halted(&self) -> bool {
        self.halt.is_some_and(|halt| halt())
    }

    fn margins(&self, x: &[f64]) -> DVector<f64> {
        let pose = self.pose(x);
        let mechanism = self.rod_margins(&pose);
        let Some(extra) = self.extra else {
            return mechanism;
        };
        let declared = extra.values(&pose);
        DVector::from_iterator(
            mechanism.len() + declared.len(),
            mechanism.iter().chain(declared.iter()).copied(),
        )
    }

    fn mechanism_margins(&self, x: &[f64]) -> DVector<f64> {
        self.rod_margins(&self.pose(x))
    }

    fn mechanism_sweep_lower_bounds(&self, from: &[f64], to: &[f64]) -> Option<DVector<f64>> {
        let from: &[f64; 6] = from.try_into().ok()?;
        let to: &[f64; 6] = to.try_into().ok()?;
        let midpoint: [f64; 6] = std::array::from_fn(|i| (from[i] + to[i]) * 0.5);
        let translation =
            Vector3::from_column_slice(&to[..3]) - Vector3::from_column_slice(&from[..3]);
        let rotation =
            Vector3::from_column_slice(&to[3..]) - Vector3::from_column_slice(&from[3..]);
        // Exponentiation of a rotation vector cannot increase distances
        // in rotation angle, so this encloses the chart segment.
        self.platform
            .sweep_lower_bounds(
                &self.pose(&midpoint),
                translation.norm() * 0.5,
                rotation.norm() * 0.5,
                &self.pose(from),
                &self.pose(to),
            )
            .map(DVector::from_vec)
    }

    fn margin_gradients(&self, x: &[f64], rows: &[usize]) -> DMatrix<f64> {
        // The mechanism's rows precede the declared rows. Differentiate
        // each source independently so a rod-only restore does not query
        // the added constraints at any perturbed pose.
        let mechanism_count = self.platform.rods.len() * 3;
        let mechanism_rows: Vec<_> = rows
            .iter()
            .copied()
            .filter(|&row| row < mechanism_count)
            .collect();
        let declared_rows: Vec<_> = rows
            .iter()
            .copied()
            .filter_map(|row| row.checked_sub(mechanism_count))
            .collect();
        let mechanism = differentiate_margins(x, &mechanism_rows, 1e-7, |at| {
            self.rod_margins(&self.pose(at))
        });
        let declared = self
            .extra
            .filter(|_| !declared_rows.is_empty())
            .map(|extra| {
                extra
                    .gradients(&self.pose(x), &declared_rows)
                    .unwrap_or_else(|| {
                        differentiate_margins(x, &declared_rows, extra.difference_step(), |at| {
                            extra.values(&self.pose(at))
                        })
                    })
            });
        let (mut next_mechanism, mut next_declared) = (0, 0);
        let mut gradients = DMatrix::zeros(rows.len(), x.len());
        for (output, &row) in rows.iter().enumerate() {
            if row < mechanism_count {
                gradients
                    .row_mut(output)
                    .copy_from(&mechanism.row(next_mechanism));
                next_mechanism += 1;
            } else if let Some(declared) = &declared {
                gradients
                    .row_mut(output)
                    .copy_from(&declared.row(next_declared));
                next_declared += 1;
            }
        }
        gradients
    }

    fn search(&self, _stalled: &[f64]) -> Option<Vec<f64>> {
        self.target_candidate()
    }

    fn refresh_alternate(&self, _cached: Option<&[f64]>) -> Option<Vec<f64>> {
        self.target_candidate()
    }

    fn encode_state(&self, x: &[f64]) -> Vec<f64> {
        pose_to_array(&self.pose(x)).to_vec()
    }

    fn decode_state(&self, state: &[f64]) -> Option<Vec<f64>> {
        let &[x, y, z, qx, qy, qz, qw] = state else {
            return None;
        };
        let q = Quaternion::new(qw, qx, qy, qz);
        if !state.iter().all(|v| v.is_finite()) || (q.norm_squared() - 1.0).abs() > 1e-12 {
            return None;
        }
        let pose =
            Isometry3::from_parts(Translation3::new(x, y, z), UnitQuaternion::new_unchecked(q));
        self.mechanism_accepts(&pose)
            .then(|| self.coordinates(&pose).to_vec())
    }
}

/// The part of a step starting inside a ball that stays within its radius.
fn ball_step_fraction(offset: Vector3<f64>, delta: Vector3<f64>, cap: f64) -> f64 {
    let norm = |v: Vector3<f64>| v.x.hypot(v.y).hypot(v.z);
    if norm(offset + delta) <= cap {
        return 1.0;
    }
    let length = norm(delta);
    if length == 0.0 {
        return 1.0;
    }
    let offset = offset / cap;
    let along = offset.dot(&(delta / length));
    let slack = (1.0 - offset.norm_squared()).max(0.0);
    let root = (along * along + slack).sqrt();
    // The equivalent forms avoid cancelling nearly equal roots on the
    // side of the sphere where the step points out.
    let distance = if along > 0.0 {
        slack / (root + along)
    } else {
        root - along
    };
    (distance * (cap / length)).min(1.0)
}

/// The derivative of an increment to the chart's rotation vector,
/// expressed as an infinitesimal rotation on the left of its exponential.
fn left_jacobian(rotation: Vector3<f64>) -> Matrix3<f64> {
    let theta = rotation.norm();
    let cross = rotation.cross_matrix();
    let (linear, quadratic) = if theta < 1e-4 {
        (
            0.5 - theta * theta / 24.0,
            1.0 / 6.0 - theta * theta / 120.0,
        )
    } else {
        (
            (1.0 - theta.cos()) / theta.powi(2),
            (theta - theta.sin()) / theta.powi(3),
        )
    };
    Matrix3::identity() + linear * cross + quadratic * (cross * cross)
}

/// The derivative of the principal rotation vector with respect to an
/// infinitesimal rotation on the left.
fn left_jacobian_inverse(rotation: Vector3<f64>) -> Matrix3<f64> {
    let theta = rotation.norm();
    let cross = rotation.cross_matrix();
    let quadratic = if theta < 1e-4 {
        1.0 / 12.0 + theta * theta / 720.0
    } else {
        (1.0 - (theta / 2.0) / (theta / 2.0).tan()) / theta.powi(2)
    };
    Matrix3::identity() - 0.5 * cross + quadratic * (cross * cross)
}
