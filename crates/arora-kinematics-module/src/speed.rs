//! Deterministic joint-space speed and acceleration limiting.

/// How the returned step relates to the current target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeedStatus {
    /// The displacement follows the straight line toward the target.
    Tracking,
    /// Existing velocity is being reduced before a straight step is possible.
    Braking,
}

/// Commanded state after one tick. Velocities are the displacement divided by
/// the tick length, using a semi-implicit Euler step.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeedStep {
    pub positions: Vec<f64>,
    pub velocities: Vec<f64>,
    pub status: SpeedStatus,
}

/// The input vectors, limits, or tick length do not describe a finite state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpeedError;

impl std::fmt::Display for SpeedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid speed limiter input")
    }
}

impl std::error::Error for SpeedError {}

/// Advance toward `target`, using the same displacement fraction for each
/// joint. Each missing acceleration limit defaults to reaching its velocity
/// limit in 0.2 seconds. All limits and `dt` must be finite and positive;
/// current velocities must already be within their velocity limits.
///
/// A target change can make a straight step incompatible with acceleration
/// limits. In that case the returned `Braking` step reduces each existing
/// velocity toward zero. It may move away from, or pass, the new target;
/// avoiding that is physically impossible for some retargets. The caller
/// should retain both returned vectors for the next tick.
pub fn limit_step(
    position: &[f64],
    velocity: &[f64],
    target: &[f64],
    velocity_limits: &[f64],
    acceleration_limits: &[Option<f64>],
    dt: f64,
) -> Result<SpeedStep, SpeedError> {
    let n = position.len();
    if velocity.len() != n
        || target.len() != n
        || velocity_limits.len() != n
        || acceleration_limits.len() != n
        || !dt.is_finite()
        || dt <= 0.0
    {
        return Err(SpeedError);
    }
    let mut acceleration = Vec::with_capacity(n);
    for i in 0..n {
        let v = velocity_limits[i];
        let a = acceleration_limits[i].unwrap_or(v / 0.2);
        if !position[i].is_finite()
            || !velocity[i].is_finite()
            || !target[i].is_finite()
            || !v.is_finite()
            || v <= 0.0
            || !a.is_finite()
            || a <= 0.0
            || velocity[i].abs() > v * (1.0 + 8.0 * f64::EPSILON)
            || !(target[i] - position[i]).is_finite()
            || !(a * dt).is_finite()
        {
            return Err(SpeedError);
        }
        acceleration.push(a);
    }

    let mut lower: f64 = 0.0;
    let mut upper: f64 = 1.0;
    for i in 0..n {
        let delta = target[i] - position[i];
        let change = acceleration[i] * dt;
        if delta == 0.0 {
            if velocity[i].abs() > change {
                lower = f64::INFINITY;
            }
            continue;
        }
        let signed_velocity = velocity[i] * delta.signum();
        let distance = delta.abs();
        let scale = dt / distance;
        lower = lower.max((signed_velocity - change) * scale);
        upper = upper.min((signed_velocity + change) * scale);
        upper = upper.min(velocity_limits[i] * scale);
        // This bound reserves a conservative discrete stopping distance after
        // the current step, including the next velocity decrement.
        let denominator = 1.5 * dt + (2.0 * distance / acceleration[i] + 2.25 * dt * dt).sqrt();
        let braking_velocity = 2.0 * distance / denominator;
        upper = upper.min(braking_velocity * scale);
    }

    upper *= 1.0 - 8.0 * f64::EPSILON;
    let tracking = lower <= upper && upper.is_finite() && upper >= 0.0;
    let brake_factor = (0..n)
        .filter(|&i| velocity[i] != 0.0)
        .fold(0.0_f64, |factor, i| {
            factor.max((1.0 - acceleration[i] * dt / velocity[i].abs()).max(0.0))
        });
    let mut positions = Vec::with_capacity(n);
    let mut velocities = Vec::with_capacity(n);
    for i in 0..n {
        let v = if tracking {
            (target[i] - position[i]) * upper / dt
        } else {
            velocity[i] * brake_factor
        };
        let p = position[i] + v * dt;
        if !v.is_finite() || !p.is_finite() {
            return Err(SpeedError);
        }
        positions.push(p);
        velocities.push(v);
    }
    Ok(SpeedStep {
        positions,
        velocities,
        status: if tracking {
            SpeedStatus::Tracking
        } else {
            SpeedStatus::Braking
        },
    })
}
