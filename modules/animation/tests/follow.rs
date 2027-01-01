//! Device-clock checks with the actual module contracts, without a transport.
use arora_animation_module::{AnimationContract, AnimationModule, DriverContract, FollowContract};
use arora_types::value::Value;

const DT: u64 = 10_000_000;
fn beat(m: &mut AnimationModule, n: u64) {
    assert_eq!(
        m.heartbeat("page".into(), n, n - 1, vec![], 1_000_000_000, 300_000_000),
        n
    );
}
fn begin() -> AnimationModule {
    let mut m = AnimationModule::new();
    beat(&mut m, 1);
    m.step_values(DT, None);
    m.follow_joint("pan".into(), 0., DT);
    m
}
fn send(m: &mut AnimationModule, ack: u64, n: u64, goal: Option<f64>) -> u32 {
    let (keys, spec) =
        goal.map_or_else(Default::default, |x| (vec!["pan".into()], vec![x, 1.5, 4.]));
    m.follow_pose("page".into(), ack, n, keys, spec)
}
fn step(m: &mut AnimationModule, at: f64) -> Option<f64> {
    m.step_values(DT, None);
    let Value::ArrayValue(values) = m.follow_joint("pan".into(), at, DT).values else {
        panic!()
    };
    match values[0] {
        Value::F64(x) => Some(x),
        Value::Unit => None,
        _ => panic!(),
    }
}

#[test]
fn replaces_a_destination_and_brakes_even_if_an_old_command_arrives() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(2.)), 1);
    let mut at = 0.;
    for _ in 0..22 {
        at = step(&mut m, at).unwrap();
    }
    assert_eq!(send(&mut m, 1, 2, Some(-1.)), 1);
    for _ in 0..40 {
        at = step(&mut m, at).unwrap();
    }
    let before = at;
    assert_eq!(send(&mut m, 1, 3, None), 1);
    assert_eq!(send(&mut m, 1, 2, Some(-1.)), 0);
    for _ in 0..30 {
        if let Some(next) = step(&mut m, at) {
            assert!(next <= at && at - next <= 0.015);
            at = next;
        }
    }
    assert!(at < before && at > -0.5);
    assert_eq!(step(&mut m, at), None);
    assert_eq!(send(&mut m, 1, 3, None), 2);
}

#[test]
fn held_joint_discards_its_target_on_expiry_and_requires_a_fresh_answer() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(0.8)), 1);
    let mut held = 0.;
    for _ in 0..120 {
        if let Some(pos) = step(&mut m, 0.) {
            held = pos;
        }
    }
    assert_eq!(held, 0.);
    assert_eq!(send(&mut m, 1, 2, Some(0.8)), 0);
    beat(&mut m, 2);
    beat(&mut m, 3);
    assert_eq!(send(&mut m, 1, 2, Some(0.8)), 0);
    assert_eq!(step(&mut m, 0.), None);
    assert_eq!(send(&mut m, 3, 3, Some(-0.8)), 1);
    assert!(step(&mut m, 0.).unwrap() < 0.);
}

#[test]
fn releasing_a_driver_cancels_a_held_target() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(1.)), 1);
    for _ in 0..15 {
        step(&mut m, 0.);
    }
    assert!(m.release_driver("page".into()));
    assert_eq!(step(&mut m, 0.), Some(0.));
    assert_eq!(step(&mut m, 0.), None);
}

#[test]
fn completes_at_the_goal_without_overshoot_or_exceeding_the_profile() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(0.8)), 1);
    let mut at = 0.;
    let mut speed: f64 = 0.;
    for tick in 1..200 {
        if tick % 25 == 0 {
            beat(&mut m, 1 + tick / 25);
        }
        if let Some(next) = step(&mut m, at) {
            let v = (next - at) / 0.01;
            assert!(
                (v - speed).abs() < 0.04001,
                "acceleration at {tick}: {speed} -> {v}"
            );
            assert!(
                (0.0..=1.50001).contains(&v) && next <= 0.8,
                "position {next} speed {v}"
            );
            at = next;
            speed = v;
        }
    }
    assert_eq!(at, 0.8);
    assert_eq!(send(&mut m, 8, 1, Some(0.8)), 2);
}

#[test]
fn refuses_a_pose_if_the_live_graph_does_not_sample_it() {
    let mut m = begin();
    m.step_values(DT, None);
    assert_eq!(send(&mut m, 1, 1, Some(0.8)), 0);
    assert_eq!(step(&mut m, 0.), None);
    assert_eq!(send(&mut m, 1, 2, Some(f64::NAN)), 0);
    assert_eq!(step(&mut m, 0.), None);
}

#[test]
fn a_moving_servo_that_trails_by_three_ticks_never_gets_a_reverse_command_on_stop() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(1.)), 1);
    let mut history = vec![0.; 4];
    for _ in 0..25 {
        history.push(step(&mut m, history[history.len() - 4]).unwrap());
    }
    assert_eq!(send(&mut m, 1, 2, None), 1);
    for _ in 0..40 {
        if let Some(next) = step(&mut m, history[history.len() - 4]) {
            assert!(next >= *history.last().unwrap());
            history.push(next);
        }
    }
    assert!(history.last().unwrap() < &0.4);
    assert_eq!(step(&mut m, *history.last().unwrap()), None);
}

#[test]
fn a_stalled_arm_requires_a_fresh_destination_even_with_live_heartbeats() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(1.)), 1);
    let mut last = None;
    for tick in 1..=50 {
        if tick % 10 == 0 {
            beat(&mut m, 1 + tick / 10);
        }
        if let Some(pos) = step(&mut m, 0.) {
            last = Some(pos);
        }
    }
    assert_eq!(last, Some(0.));
    assert_eq!(step(&mut m, 0.001), None);
    assert_eq!(send(&mut m, 6, 1, Some(1.)), 0);
    // A delivery which already left the page before the stall.
    assert_eq!(send(&mut m, 1, 2, Some(1.)), 0);
    assert_eq!(send(&mut m, 6, 3, Some(-1.)), 1);
    assert!(step(&mut m, 0.).unwrap() < 0.);
}

#[test]
fn a_graph_restart_or_clock_stall_never_extrapolates_old_velocity() {
    for (elapsed, dt) in [
        (3 * DT, DT),
        (5 * DT, 5 * DT),
        (1_200_000_000, 1_200_000_000),
    ] {
        let mut m = begin();
        assert_eq!(send(&mut m, 1, 1, Some(1.)), 1);
        let mut at = 0.;
        for _ in 0..20 {
            at = step(&mut m, at).unwrap();
        }
        m.step_values(dt, Some(21 * DT + elapsed));
        assert_eq!(
            m.follow_joint("pan".into(), at, dt).values,
            Value::ArrayValue(vec![Value::F64(at)])
        );
        assert_eq!(step(&mut m, at), None);
        assert_eq!(send(&mut m, 1, 2, Some(1.)), 0);
    }
}

#[test]
fn a_missing_joint_cannot_reappear_with_an_old_destination() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(0.5)), 1);
    let at = step(&mut m, 0.).unwrap();
    m.step_values(DT, None);
    assert_eq!(step(&mut m, at), None);
    assert_eq!(send(&mut m, 1, 1, Some(0.5)), 0);
    assert_eq!(send(&mut m, 1, 2, None), 2);
}

#[test]
fn another_driver_inherits_no_target_or_braking_write() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(0.5)), 1);
    let at = step(&mut m, 0.).unwrap();
    assert_eq!(
        m.heartbeat("second".into(), 1, 0, vec![], 1_000_000_000, 300_000_000),
        1
    );
    assert_eq!(step(&mut m, at), None);
    assert_eq!(send(&mut m, 1, 2, Some(0.5)), 0);
    assert_eq!(
        m.follow_pose("second".into(), 1, 1, vec!["pan".into()], vec![-1., 1., 3.]),
        1
    );
    assert!(step(&mut m, at).unwrap() < at);
}

#[test]
fn a_low_speed_cap_applies_even_inside_the_final_approach() {
    let mut m = begin();
    assert_eq!(
        m.follow_pose(
            "page".into(),
            1,
            1,
            vec!["pan".into()],
            vec![0.03, 0.1, 10.]
        ),
        1
    );
    let mut at = 0.;
    for _ in 0..100 {
        if let Some(next) = step(&mut m, at) {
            assert!((next - at).abs() <= 0.00100001);
            at = next;
        }
    }
    assert_eq!(at, 0.03);
}

#[test]
fn a_moving_joint_brakes_on_loss_and_stays_stopped_after_recovery() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(5.)), 1);
    let mut at = 0.;
    for _ in 0..99 {
        at = step(&mut m, at).unwrap();
    }
    let before = at;
    for _ in 0..32 {
        if let Some(next) = step(&mut m, at) {
            assert!(next >= at);
            at = next;
        }
    }
    assert!(at > before && at < before + 0.45);
    beat(&mut m, 2);
    beat(&mut m, 3);
    assert_eq!(send(&mut m, 3, 1, Some(5.)), 0);
    assert_eq!(send(&mut m, 1, 2, Some(5.)), 0);
    assert_eq!(step(&mut m, at), None);
    assert_eq!(send(&mut m, 3, 3, Some(-1.)), 1);
    assert!(step(&mut m, at).unwrap() < at);
}

#[test]
fn losing_one_measurement_cancels_the_whole_pose() {
    let mut m = begin();
    m.follow_joint("tilt".into(), 0., DT);
    assert_eq!(
        m.follow_pose(
            "page".into(),
            1,
            1,
            vec!["pan".into(), "tilt".into()],
            vec![1., 1.5, 4., 1., 1.5, 4.]
        ),
        1
    );
    m.step_values(DT, None);
    assert_eq!(
        m.follow_joint("pan".into(), f64::NAN, DT).values,
        Value::ArrayValue(vec![Value::Unit])
    );
    assert_eq!(
        m.follow_joint("tilt".into(), 0.2, DT).values,
        Value::ArrayValue(vec![Value::F64(0.2)])
    );
    assert_eq!(step(&mut m, 0.), None);
    assert_eq!(send(&mut m, 1, 1, Some(1.)), 0);
}

#[test]
fn the_final_step_respects_a_tiny_speed_limit_and_a_zero_duration() {
    let mut m = begin();
    assert_eq!(
        m.follow_pose(
            "page".into(),
            1,
            1,
            vec!["pan".into()],
            vec![0.000009, 0.0001, 1.]
        ),
        1
    );
    m.step_values(0, None);
    assert_eq!(
        m.follow_joint("pan".into(), 0., 0).values,
        Value::ArrayValue(vec![Value::F64(0.)])
    );
    let next = step(&mut m, 0.).unwrap();
    assert!(next > 0. && next <= 0.000001);
}

#[test]
fn feedback_leaving_a_frozen_command_never_leads_past_the_allowance_and_cancels_the_pose() {
    let mut m = begin();
    assert_eq!(
        m.follow_pose("page".into(), 1, 1, vec!["pan".into()], vec![5., 1., 4.]),
        1
    );
    let mut at = 0.;
    while at < 0.1 {
        at = step(&mut m, at).unwrap();
    }
    beat(&mut m, 2);
    let mut measured = at;
    for _ in 0..40 {
        measured -= 0.002;
        if let Some(command) = step(&mut m, measured) {
            assert!(command <= measured + 0.06 + 1e-9, "{command} at {measured}");
        }
    }
    assert_eq!(send(&mut m, 2, 1, Some(5.)), 0);
}

#[test]
fn braking_after_a_loss_finishes_within_the_contact_stop() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(5.)), 1);
    let mut at = 0.;
    for _ in 0..99 {
        at = step(&mut m, at).unwrap();
    }
    let before = at;
    for _ in 0..50 {
        if let Some(next) = step(&mut m, at) {
            assert!(next >= at);
            at = next;
        }
    }
    // Stopping from 1.5 in 0.3 s covers 0.225.
    assert!(at - before < 0.2265, "{}", at - before);
}

#[test]
fn a_short_low_acceleration_move_respects_both_edges_of_its_last_tick() {
    let mut m = begin();
    let goal = 0.000009;
    assert_eq!(
        m.follow_pose(
            "page".into(),
            1,
            1,
            vec!["pan".into()],
            vec![goal, 1., 0.01]
        ),
        1
    );
    let mut at = 0.;
    let mut speed = 0.;
    for _ in 0..90 {
        let next = step(&mut m, at).unwrap_or(at);
        let v = (next - at) / 0.01;
        assert!((v - speed).abs() <= 0.000100001, "speed {speed} -> {v}");
        at = next;
        speed = v;
    }
    assert_eq!(at, goal);
    assert_eq!(speed, 0.);
}

#[test]
fn a_parked_command_with_unresolved_feedback_is_unconfirmed() {
    let mut m = begin();
    let goal = 0.3;
    assert_eq!(send(&mut m, 1, 1, Some(goal)), 1);
    let mut measured = 0.;
    let mut commanded = 0.;
    for tick in 1..=150 {
        if tick % 20 == 0 {
            beat(&mut m, 1 + tick / 20);
        }
        if let Some(next) = step(&mut m, measured) {
            commanded = next;
            measured = next.min(goal - 0.001);
        }
    }
    assert_eq!(commanded, measured);
    assert_eq!(send(&mut m, 8, 1, Some(goal)), 0);
}

#[test]
fn a_late_tick_discards_the_old_velocity() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(5.)), 1);
    let mut at = 0.;
    for _ in 0..50 {
        at = step(&mut m, at).unwrap();
    }
    m.step_values(100_000_000, None);
    let Value::ArrayValue(values) = m.follow_joint("pan".into(), at, 100_000_000).values else {
        panic!()
    };
    assert_eq!(values[0], Value::F64(at));
    assert_eq!(send(&mut m, 1, 1, Some(5.)), 0);
}

#[test]
fn a_slow_sensor_never_reverses_a_joint_that_is_told_to_stop() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(5.)), 1);
    let mut command = 0.;
    let mut measured = 0.;
    for tick in 0..60 {
        if tick % 5 == 0 {
            measured = command;
        }
        command = step(&mut m, measured).unwrap();
    }
    assert_eq!(send(&mut m, 1, 2, None), 1);
    for tick in 0..60 {
        if tick % 5 == 0 {
            measured = command;
        }
        if let Some(next) = step(&mut m, measured) {
            assert!(next >= command - 1e-12, "{command} -> {next}");
            command = next;
        }
    }
}

#[test]
fn a_lagging_servo_slows_the_command_instead_of_stopping_it() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(5.)), 1);
    let mut history = std::collections::VecDeque::from([0.; 8]);
    let mut command = 0.;
    let mut flat = 0;
    let mut speed = 0.;
    for tick in 1..150 {
        if tick % 25 == 0 {
            beat(&mut m, 1 + tick / 25);
        }
        history.push_back(command);
        let measured = history.pop_front().unwrap();
        let next = step(&mut m, measured).unwrap();
        let v = (next - command) / 0.01;
        assert!((0.0..=1.50001).contains(&v), "tick {tick}: {v}");
        assert!((v - speed).abs() <= 0.04001, "tick {tick}: {speed} -> {v}");
        assert!(next - measured <= 0.09, "tick {tick}: {next} at {measured}");
        speed = v;
        flat = if next == command { flat + 1 } else { 0 };
        assert!(flat < 4, "stopped at tick {tick}");
        command = next;
    }
}

#[test]
fn lagged_sampled_feedback_cannot_reverse_a_stop_or_a_loss() {
    // The graph steps at 100 Hz and the sensor updates at 25 Hz.
    for (stop_ns, explicit) in [(300_000_000, false), (0, false), (300_000_000, true)] {
        let mut m = AnimationModule::new();
        m.heartbeat("page".into(), 1, 0, vec![], 1_000_000_000, stop_ns);
        step(&mut m, 0.);
        assert_eq!(send(&mut m, 1, 1, Some(5.)), 1);
        let mut history = vec![0.; 4];
        let mut measured = 0.;
        let braking = if explicit { 60 } else { 100 };
        for tick in 1..braking + 41 {
            if tick % 4 == 1 {
                measured = history[history.len() - 4];
            }
            if tick == braking && explicit {
                assert_eq!(send(&mut m, 1, 2, None), 1);
            }
            let at = *history.last().unwrap();
            let next = step(&mut m, measured).unwrap_or(at);
            assert!(next >= at, "reverse at {tick}: {at} -> {next}");
            if !explicit && tick >= braking + stop_ns / DT {
                assert_eq!(next, at, "moved after loss deadline");
            }
            history.push(next);
        }
        assert!(*history.last().unwrap() > 0.1);
        assert_eq!(step(&mut m, *history.last().unwrap()), None);
    }
}

#[test]
fn a_servo_ten_ticks_behind_gets_smooth_bounded_commands() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(3.)), 1);
    let mut history = vec![0.; 11];
    let mut speed = 0.;
    for tick in 1..=150 {
        if tick % 25 == 0 {
            beat(&mut m, 1 + tick / 25);
        }
        let measured = history[history.len() - 11];
        let next = step(&mut m, measured).unwrap();
        let v = (next - history.last().unwrap()) / 0.01;
        assert!(next - measured <= 1.5 * 0.06);
        assert!(
            (v - speed).abs() <= 0.04001,
            "tick {tick}: {v} from {speed}"
        );
        speed = v;
        history.push(next);
    }
    assert!(*history.last().unwrap() > 0.3);
}

#[test]
fn backward_feedback_beyond_the_allowed_lead_cancels_the_pose() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(1.)), 1);
    let at = step(&mut m, 0.).unwrap();
    let moved = at - 0.2;
    assert_eq!(step(&mut m, moved), Some(moved));
    assert_eq!(step(&mut m, moved), None);
    assert_eq!(send(&mut m, 1, 1, Some(1.)), 0);
    assert_eq!(send(&mut m, 1, 2, Some(1.)), 0);
}

#[test]
fn stop_before_the_stall_window_does_not_leave_a_target_on_a_blocked_arm() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(1.)), 1);
    for _ in 0..8 {
        assert!(step(&mut m, 0.).unwrap() > 0.);
    }
    assert_eq!(send(&mut m, 1, 2, None), 1);
    let mut last = None;
    for _ in 0..30 {
        last = step(&mut m, 0.).or(last);
    }
    assert_eq!(last, Some(0.));
    assert_eq!(step(&mut m, 0.), None);
    assert_eq!(send(&mut m, 1, 2, None), 0);
}

#[test]
fn a_replacement_after_recovery_brakes_without_the_old_loss_deadline() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(5.)), 1);
    let mut at = 0.;
    for _ in 0..112 {
        at = step(&mut m, at).unwrap();
    }
    beat(&mut m, 2);
    beat(&mut m, 3);
    assert_eq!(send(&mut m, 3, 2, Some(5.)), 1);
    let mut speed = 0.;
    for _ in 0..25 {
        let next = step(&mut m, at).unwrap();
        speed = (next - at) / 0.01;
        at = next;
    }
    assert!(speed > 0.5);
    assert_eq!(send(&mut m, 3, 3, None), 1);
    for _ in 0..40 {
        let next = step(&mut m, at).unwrap_or(at);
        let v = (next - at) / 0.01;
        assert!((speed - v).abs() <= 0.04001, "{speed} -> {v}");
        speed = v;
        at = next;
    }
    assert_eq!(send(&mut m, 3, 3, None), 2);
}

#[test]
fn arrival_stall_and_stop_are_independent_of_joint_units() {
    fn run(cap: f64, stop: bool, offset: f64, expected: u32) -> (u64, f64) {
        let mut m = begin();
        assert_eq!(
            m.follow_pose(
                "page".into(),
                1,
                1,
                vec!["pan".into()],
                vec![0.2 * cap, cap, 3. * cap]
            ),
            1
        );
        let mut at: f64 = 0.;
        let mut sequence = 1;
        for tick in 1..=200 {
            let ack = 1 + tick / 25;
            if tick % 25 == 0 {
                beat(&mut m, ack);
            }
            if stop && tick == 20 {
                sequence = 2;
                assert_eq!(send(&mut m, ack, sequence, None), 1);
            }
            let measured = (at - offset * cap).max(0.);
            at = step(&mut m, measured).unwrap_or(at);
            let status = send(&mut m, ack, sequence, None);
            if status != 1 {
                assert_eq!(status, expected);
                if stop {
                    assert!(tick > 20 && at > 0.);
                } else {
                    assert!((at - 0.2 * cap).abs() <= offset * cap + 1e-12);
                }
                return (tick, at);
            }
        }
        panic!("follower never terminated");
    }

    // A sensor offset is either within the settling band or beyond it.
    // Both the tick at which the pose ends and the physical position agree.
    for (limit, scale) in [(1.5, 180. / std::f64::consts::PI), (0.05, 1000.)] {
        for stop in [false, true] {
            for (offset, expected) in [(0.00005, 2), (0.0002, 0)] {
                let (tick, position) = run(limit, stop, offset, expected);
                let (converted_tick, converted) = run(limit * scale, stop, offset, expected);
                assert_eq!(tick, converted_tick);
                assert!((position - converted / scale).abs() < 1e-12);
            }
        }
    }
}

#[test]
fn a_parked_joint_brakes_its_moving_neighbor_without_reversing_it() {
    let mut m = begin();
    m.follow_joint("tilt".into(), 0., DT);
    assert_eq!(
        m.follow_pose(
            "page".into(),
            1,
            1,
            vec!["pan".into(), "tilt".into()],
            vec![3., 1.5, 4., 0.0005, 1.5, 4.]
        ),
        1
    );
    let mut history = vec![0.; 3];
    let mut speed = 0.;
    let mut held = false;
    for tick in 1..=70 {
        let at = *history.last().unwrap();
        let next = step(&mut m, history[history.len() - 3]).unwrap_or(at);
        let v = (next - at) / 0.01;
        assert!(
            v >= 0. && (v - speed).abs() <= 0.04001,
            "tick {tick}: {speed} -> {v}"
        );
        history.push(next);
        speed = v;
        let tilt = m.follow_joint("tilt".into(), 0., DT).values;
        if !held && send(&mut m, 1, 1, None) == 0 {
            assert_eq!(tilt, Value::ArrayValue(vec![Value::F64(0.)]));
            assert!(speed > 0.5);
            held = true;
        }
    }
    assert!(held);
    assert_eq!(speed, 0.);
    assert_eq!(send(&mut m, 1, 1, None), 0);
    assert_eq!(send(&mut m, 1, 2, Some(1.)), 0);
}

#[test]
fn a_lower_cap_allows_only_the_speed_carried_during_deceleration() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(3.)), 1);
    let mut history = vec![0.; 3];
    let mut speed = 0.;
    for tick in 1..=90 {
        if tick == 50 {
            assert!(speed > 0.5);
            assert_eq!(
                m.follow_pose("page".into(), 1, 2, vec!["pan".into()], vec![3., 0.2, 4.]),
                1
            );
        }
        let measured = history[history.len() - 3];
        let next = step(&mut m, measured).unwrap();
        let v = (next - history.last().unwrap()) / 0.01;
        assert!(
            v >= 0. && (v - speed).abs() <= 0.04001,
            "tick {tick}: {speed} -> {v}"
        );
        if tick >= 50 {
            assert!(next - measured <= 0.06 * speed.max(0.2));
        }
        if tick >= 65 {
            assert!(v <= 0.20001);
        }
        speed = v;
        history.push(next);
    }
    assert_eq!(send(&mut m, 1, 2, None), 1);
}

#[test]
fn even_perfect_tracking_reserves_room_for_a_feedback_freeze() {
    let mut m = begin();
    assert_eq!(send(&mut m, 1, 1, Some(3.)), 1);
    let mut at = 0.;
    let mut speed = 0.;
    for _ in 0..50 {
        let next = step(&mut m, at).unwrap();
        speed = (next - at) / 0.01;
        at = next;
    }
    assert!(speed > 0.7 && speed * speed / (2. * 4.) <= 0.09, "{speed}");
    let frozen = at;
    for _ in 0..25 {
        let next = step(&mut m, frozen).unwrap();
        let v = (next - at) / 0.01;
        assert!(next - frozen <= 0.09 && v >= 0.);
        assert!((v - speed).abs() <= 0.04001);
        speed = v;
        at = next;
    }
}
