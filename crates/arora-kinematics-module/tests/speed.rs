use arora_kinematics_module::speed::{limit_step, SpeedStatus};

fn check_bounds(old: &[f64], new: &[f64], max_v: &[f64], max_a: &[f64], dt: f64) {
    for i in 0..old.len() {
        assert!(new[i].abs() <= max_v[i] + 1e-10);
        assert!((new[i] - old[i]).abs() <= max_a[i] * dt + 1e-10);
    }
}

#[test]
fn fixed_target_tracks_common_direction_and_brakes_without_overshoot() {
    let mut position = vec![0.0, 0.0];
    let mut velocity = vec![0.0, 0.0];
    let target = [1.0, -0.4];
    let vmax = [0.8, 0.5];
    let amax = [1.0, 0.6];
    let mut max_seen: f64 = 0.0;
    let mut saw_braking = false;
    for _ in 0..1000 {
        let step = limit_step(
            &position,
            &velocity,
            &target,
            &vmax,
            &[Some(1.0), Some(0.6)],
            0.02,
        )
        .unwrap_or_else(|_| panic!("position={position:?}, velocity={velocity:?}"));
        check_bounds(&velocity, &step.velocities, &vmax, &amax, 0.02);
        assert_eq!(step.status, SpeedStatus::Tracking);
        assert!((step.positions[0] - position[0]) >= -1e-12);
        assert!((step.positions[1] - position[1]) <= 1e-12);
        assert!(
            (step.positions[1] - position[1] + 0.4 * (step.positions[0] - position[0])).abs()
                < 1e-10
        );
        assert!(step.positions[0] <= target[0] + 1e-12 && step.positions[1] >= target[1] - 1e-12);
        max_seen = max_seen.max(step.velocities[0]);
        saw_braking |= max_seen > 0.1 && step.velocities[0] < max_seen * 0.5;
        position = step.positions;
        velocity = step.velocities;
    }
    assert!(saw_braking);
    assert!((position[0] - target[0]).abs() < 1e-6, "{position:?}");
}

#[test]
fn fallback_acceleration_and_deterministic_varying_ticks() {
    for dt in [0.01, 0.05, 0.2] {
        let args = || limit_step(&[0.0], &[0.0], &[10.0], &[2.0], &[None], dt).unwrap();
        let first = args();
        assert_eq!(first, args());
        assert!(first.velocities[0] <= 10.0 * dt + 1e-10);
        assert!(first.velocities[0] <= 2.0);
    }
}

#[test]
fn reversal_brakes_along_old_direction_then_tracks_new_target() {
    let mut p = vec![0.0, 0.0];
    let mut v = vec![1.0, 0.5];
    let limits = [2.0, 2.0];
    let acc = [1.0, 0.25];
    let target = [-2.0, -1.0];
    let mut tracked = false;
    for _ in 0..200 {
        let step =
            limit_step(&p, &v, &target, &limits, &[Some(acc[0]), Some(acc[1])], 0.1).unwrap();
        check_bounds(&v, &step.velocities, &limits, &acc, 0.1);
        if step.status == SpeedStatus::Braking {
            assert!((step.velocities[1] - 0.5 * step.velocities[0]).abs() < 1e-10);
        } else {
            tracked = true;
        }
        p = step.positions;
        v = step.velocities;
    }
    assert!(tracked);
    assert!((p[0] - target[0]).abs() < 1e-4, "{p:?}");
}

#[test]
fn retarget_inside_stopping_distance_reports_braking() {
    let step = limit_step(&[0.0], &[1.0], &[0.01], &[2.0], &[Some(1.0)], 0.1).unwrap();
    assert_eq!(step.status, SpeedStatus::Braking);
    assert!((step.positions[0] - 0.09).abs() < 1e-10);
    assert!((step.velocities[0] - 0.9).abs() < 1e-10);
}

#[test]
fn rejects_invalid_inputs() {
    assert!(limit_step(&[0.0], &[], &[1.0], &[1.0], &[None], 0.1).is_err());
    assert!(limit_step(&[0.0], &[0.0], &[1.0], &[1.0], &[None], 0.0).is_err());
    assert!(limit_step(&[f64::NAN], &[0.0], &[1.0], &[1.0], &[None], 0.1).is_err());
    assert!(limit_step(&[0.0], &[1.1], &[1.0], &[1.0], &[None], 0.1).is_err());
    assert!(limit_step(&[0.0], &[0.0], &[1.0], &[1.0], &[Some(-1.0)], 0.1).is_err());
}

#[test]
fn changing_tick_lengths_keep_bounds() {
    let mut p = vec![0.0, 0.0];
    let mut v = vec![0.0, 0.0];
    let max_v = [1.0, 0.7];
    let max_a = [1.5, 0.8];
    for tick in 0..500 {
        let dt = [0.01, 0.02, 0.03][tick % 3];
        let target = if tick < 100 { [2.0, 0.5] } else { [0.4, -0.8] };
        let step = limit_step(
            &p,
            &v,
            &target,
            &max_v,
            &[Some(max_a[0]), Some(max_a[1])],
            dt,
        )
        .unwrap();
        check_bounds(&v, &step.velocities, &max_v, &max_a, dt);
        if step.status == SpeedStatus::Tracking {
            let d0 = step.positions[0] - p[0];
            let d1 = step.positions[1] - p[1];
            assert!((d0 * (target[1] - p[1]) - d1 * (target[0] - p[0])).abs() < 1e-10);
        }
        p = step.positions;
        v = step.velocities;
    }
    assert!(
        (p[0] - 0.4).abs() < 1e-3 && (p[1] + 0.8).abs() < 1e-3,
        "{p:?}"
    );
}
