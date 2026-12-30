//! Boundary conversion and module behavior beyond the animation library's own tests.
use arora_animation::{clip as core, clip1::ClipV1, Curve};
use arora_animation_module::*;
use arora_types::{value::Value, AroraType};
const SECOND: u64 = 1_000_000_000;

fn point(t: i64, value: Value) -> ClipKeypoint {
    ClipKeypoint {
        id: t.to_string(),
        time_ns: t,
        value,
        arrive: vec![ClipTransition {
            kind: "linear".into(),
            dt_ns: 0.0,
            dv: 0.0,
        }],
        leave: vec![ClipTransition {
            kind: "linear".into(),
            dt_ns: 0.0,
            dv: 0.0,
        }],
        pairing: "".into(),
    }
}
fn track(id: &str, values: Vec<ClipKeypoint>) -> ClipTrack {
    ClipTrack {
        id: id.into(),
        name: id.into(),
        target: format!("joint/{id}"),
        keypoints: values,
    }
}
fn clip() -> Clip {
    Clip {
        name: "ramp".into(),
        length_ns: Some(SECOND as i64),
        tracks: vec![track(
            "x",
            vec![
                point(0, Value::F64(0.0)),
                point(SECOND as i64, Value::F64(1.0)),
            ],
        )],
    }
}
fn setup(clip: Clip) -> (AnimationModule, u32, u32, u32) {
    let mut a = AnimationModule::new();
    let anim = a.load_clip(clip);
    assert_ne!(anim, u32::MAX);
    let p = a.create_player(Some("player".into()));
    let i = a.add_instance(p, anim);
    (a, anim, p, i)
}
fn array(v: Value) -> Vec<Value> {
    let Value::ArrayValue(v) = v else {
        panic!("expected dynamic array")
    };
    v
}
fn near(v: &Value, expected: f64) {
    let n = match v {
        Value::F64(v) => *v,
        Value::F32(v) => f64::from(*v),
        _ => panic!("expected number: {v:?}"),
    };
    assert!((n - expected).abs() < 1e-6, "{n} != {expected}");
}

#[test]
fn format_two_curve_values_and_boolean_text_step_rule() {
    let mut c = clip();
    c.tracks[0].keypoints[0].leave[0].kind = "sine".into();
    c.tracks.push(track(
        "bool",
        vec![
            point(0, false.into()),
            point(500_000_000, true.into()),
            point(SECOND as i64, false.into()),
        ],
    ));
    c.tracks.push(track(
        "text",
        vec![
            point(0, "a".into()),
            point(500_000_000, "b".into()),
            point(SECOND as i64, "c".into()),
        ],
    ));
    let core = core::Clip::try_from(c.clone()).unwrap();
    let curve = Curve::new(&core.tracks[0]);
    let (mut a, _, p, _) = setup(c);
    a.set_loop(p, "once".into());
    for t in [0, 250_000_000, 500_000_000, 500_000_001, SECOND] {
        let out = a.step(t, Some(t));
        let arora_animation::Value::Number(n) = curve.sample(t as f64).unwrap().value else {
            panic!()
        };
        near(&out[0].value, n);
        assert_eq!(
            (&out[0].track_id, &out[0].default_key),
            (&"x".into(), &"joint/x".into())
        );
        let interior_after = t > 500_000_000 && t < SECOND;
        assert_eq!(out[1].value, Value::Boolean(interior_after));
        assert_eq!(
            out[2].value,
            Value::String(
                if t == SECOND {
                    "c"
                } else if interior_after {
                    "b"
                } else {
                    "a"
                }
                .into()
            )
        );
    }
    let velocities = array(a.step_with_velocities(0, None).velocities);
    assert_eq!(velocities[1..], [Value::Unit, Value::Unit]);
}

#[test]
fn signed_keypoints_offsets_and_rate_scale_time_and_velocity() {
    let mut c = clip();
    c.tracks[0].keypoints = vec![
        point(-(SECOND as i64), Value::F64(-1.0)),
        point(SECOND as i64, Value::F64(1.0)),
    ];
    let (mut a, _, p, i) = setup(c);
    a.set_start_offset(p, i, -250_000_000);
    a.set_rate(p, i, 2.0);
    let samples = a.step_with_velocities(0, Some(0));
    near(&array(samples.values)[0], 0.5);
    near(&array(samples.velocities)[0], 2.0);
    // A positive timeline offset reaches a negative clip-local keypoint.
    a.set_start_offset(p, i, 500_000_000);
    near(&a.step(0, None)[0].value, -1.0);
    let state = &a.player_states()[0];
    assert_eq!(state.instances[0].rate, 2.0);
    assert_eq!(state.instances[0].time_scale, 0.5);
    for rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert_eq!(a.set_rate(p, i, rate), u32::MAX);
    }
    for ts in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        assert_eq!(a.set_time_scale(p, i, ts), u32::MAX);
    }
    let (mut a, _, p, i) = setup(clip());
    let (mut b, _, q, j) = setup(clip());
    a.set_time_scale(p, i, 2.0);
    b.set_rate(q, j, 0.5);
    assert_eq!(
        a.step_with_velocities(SECOND / 2, None),
        b.step_with_velocities(SECOND / 2, None)
    );
}

fn legacy() -> AnimationClip {
    AnimationClip {
        name: "old".into(),
        duration: 1000,
        tracks: vec![AnimTrack {
            id: "narrow".into(),
            name: "".into(),
            animatable_id: "narrow".into(),
            points: vec![
                Keypoint {
                    id: "a".into(),
                    stamp: 0.0,
                    value: Value::F32(0.0),
                    transitions_in: vec![],
                    transitions_out: vec![],
                },
                Keypoint {
                    id: "b".into(),
                    stamp: 1.0,
                    value: Value::F32(1.0),
                    transitions_in: vec![],
                    transitions_out: vec![],
                },
            ],
        }],
    }
}
#[test]
fn legacy_conversion_preserves_curve_and_number_width_and_refuses_composites() {
    let mut c = legacy();
    let mut wide = c.tracks[0].clone();
    wide.id = "wide".into();
    wide.animatable_id = "wide".into();
    wide.points[1].value = Value::F64(1.0);
    c.tracks.push(wide);
    let mut integer = c.tracks[1].clone();
    integer.id = "int".into();
    integer.animatable_id = "int".into();
    integer.points[1].value = Value::I64(1);
    c.tracks.push(integer);
    let (core, narrow) = ClipV1::try_from(c.clone()).unwrap().to_clip().unwrap();
    assert_eq!(narrow, [true, false, false]);
    let mut a = AnimationModule::new();
    let anim = a.load_animation(c.clone());
    let p = a.create_player(None);
    a.add_instance(p, anim);
    for t in [0, 125_000_000, 500_000_000, 875_000_000] {
        let values = array(a.step_values(t, Some(t)).values);
        assert!(
            matches!(values[0], Value::F32(_))
                && matches!(values[1], Value::F64(_))
                && matches!(values[2], Value::F64(_))
        );
        let arora_animation::Value::Number(n) =
            Curve::new(&core.tracks[0]).sample(t as f64).unwrap().value
        else {
            panic!()
        };
        near(&values[0], n);
        near(&values[1], n);
    }
    let bake = a
        .bake_with_derivatives(anim, Some(4.0), None, None)
        .unwrap();
    assert!(array(bake.tracks[0].values.clone())
        .iter()
        .all(|v| matches!(v, Value::F32(_))));
    assert!(array(bake.tracks[1].values.clone())
        .iter()
        .all(|v| matches!(v, Value::F64(_))));
    assert!(array(bake.tracks[0].derivatives.clone())
        .iter()
        .all(|v| matches!(v, Value::Option(Some(x)) if matches!(**x, Value::F64(_)))));
    c.tracks[0].points[0].value = Value::ArrayF64(vec![1.0]);
    assert_eq!(a.load_animation(c.clone()), u32::MAX);
    assert!(!a.reload_animation(anim, c));
}

#[test]
fn clip_records_round_trip_and_invalid_clips_leave_loaded_state_intact() {
    let mut c = clip();
    c.tracks[0].keypoints[0].pairing = "paired".into();
    c.tracks[0].keypoints[0].leave = vec![ClipTransition {
        kind: "handle".into(),
        dt_ns: 200_000_000.0,
        dv: 0.25,
    }];
    c.tracks[0].keypoints[1].arrive[0].kind = "inferred-auto-clamped".into();
    let core = core::Clip::try_from(c.clone()).unwrap();
    assert_eq!(Clip::from(core), c);
    assert_eq!(Clip::try_from(Value::from(c.clone())).unwrap(), c);
    let (mut a, anim, _, _) = setup(c.clone());
    for bad in [
        "pairing",
        "transition",
        "side",
        "value",
        "mixed",
        "infinite",
    ] {
        let mut bad_clip = c.clone();
        let k = &mut bad_clip.tracks[0].keypoints[0];
        match bad {
            "pairing" => k.pairing = "unknown".into(),
            "transition" => k.leave[0].kind = "unknown".into(),
            "side" => k.leave.push(k.leave[0].clone()),
            "value" => k.value = Value::Unit,
            "mixed" => k.value = Value::Boolean(true),
            "infinite" => k.value = Value::F64(f64::INFINITY),
            _ => unreachable!(),
        }
        assert_eq!(a.load_clip(bad_clip.clone()), u32::MAX, "{bad}");
        assert!(!a.reload_clip(anim, bad_clip), "{bad}");
    }
    assert_eq!(a.step(0, None)[0].value, Value::F64(0.0));
    for transition in [
        "linear",
        "sine",
        "quad",
        "cubic",
        "quart",
        "quint",
        "expo",
        "circ",
        "back",
        "explicit-handles",
        "inferred-auto-clamped",
    ] {
        let t = ClipTransition {
            kind: transition.into(),
            dt_ns: 0.0,
            dv: 0.0,
        };
        assert_eq!(
            ClipTransition::from(core::Transition::try_from(t.clone()).unwrap()),
            t
        );
    }
    assert_eq!(PlayerState::arora_type_version().to_string(), "1.3.0");
    assert_eq!(InstanceState::arora_type_version().to_string(), "1.2.0");
    assert_eq!(Clip::arora_type_version().to_string(), "2.0.0");
    let state = a.player_states().remove(0);
    assert_eq!(
        PlayerState::try_from(Value::from(state.clone())).unwrap(),
        state
    );
}

#[test]
fn transport_is_immediate_and_reports_windows_heading_end_and_instance_timing() {
    let (mut a, _, p, i) = setup(clip());
    a.step(0, Some(0));
    let state = &a.player_states()[0];
    assert_eq!(
        (
            &state.name,
            state.state.as_str(),
            state.speed,
            state.loop_mode.as_str()
        ),
        (&"player".into(), "playing", 1.0, "loop")
    );
    for mode in ["once", "loop", "bounce", "ping_pong"] {
        assert_eq!(a.set_loop(p, mode.into()), p);
        assert_eq!(a.player_states()[0].loop_mode, mode);
    }
    assert_eq!(a.set_loop(p, "pingpong".into()), u32::MAX);
    a.seek(p, 100_000_000);
    a.set_window(p, 250_000_000, Some(750_000_000));
    let state = &a.player_states()[0];
    assert_eq!(
        state.time_ns, 100_000_000,
        "setting the window does not move the playhead"
    );
    assert_eq!(
        (state.window_start_ns, state.window_end_ns),
        (250_000_000, Some(750_000_000))
    );
    a.set_loop(p, "bounce".into());
    a.play(p);
    a.step(800_000_000, Some(800_000_000));
    let state = &a.player_states()[0];
    assert_eq!(state.time_ns, 600_000_000);
    assert!(state.reversed);
    assert!(!state.ended);
    a.step(400_000_000, None);
    let state = &a.player_states()[0];
    assert_eq!(state.time_ns, 250_000_000);
    assert!(state.ended);
    assert!(state.reversed);
    // Given the heading of a player that turned, a bounce turns no more.
    let mut b = AnimationModule::new();
    b.step(0, Some(0));
    let q = b.create_player(Some("q".into()));
    b.set_length(q, Some(SECOND));
    b.set_loop(q, "bounce".into());
    b.seek(q, 600_000_000);
    b.play(q);
    assert_eq!(b.set_reversed(q, true), q);
    assert!(b.player_states()[0].reversed);
    b.step(SECOND, None);
    let late = &b.player_states()[0];
    assert_eq!(late.time_ns, 0);
    assert!(late.ended);
    assert_eq!(b.set_reversed(q + 1, true), u32::MAX);
    a.pause(p);
    assert_eq!(a.player_states()[0].state, "paused");
    a.stop(p);
    assert_eq!(a.player_states()[0].state, "stopped");
    a.seek(p, 600_000_000);
    a.set_speed(p, -1.0);
    a.set_loop(p, "once".into());
    a.play(p);
    a.step(100_000_000, None);
    assert_eq!(a.player_states()[0].time_ns, 500_000_000);
    assert!(!a.player_states()[0].reversed);
    a.pause(p);
    a.seek(p, 300_000_000);
    a.set_speed(p, 1.0);
    let now = 1_300_000_000;
    a.play_at(p, now + 200_000_000);
    a.step(100_000_000, None);
    assert_eq!(a.player_states()[0].time_ns, 300_000_000);
    assert_eq!(a.player_states()[0].state, "playing");
    assert!(a.player_states()[0].waiting, "held until its start");
    a.step(200_000_000, None);
    assert_eq!(a.player_states()[0].time_ns, 400_000_000);
    assert!(!a.player_states()[0].waiting);
    a.set_rate(p, i, 0.5);
    assert_eq!(a.player_states()[0].duration_ns, 2 * SECOND);
    assert_eq!(a.player_states()[0].instances[0].rate, 0.5);
    for speed in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(a.set_speed(p, speed), u32::MAX);
    }
    for weight in [f32::NAN, f32::INFINITY, -1.0] {
        assert_eq!(a.set_weight(p, i, weight), u32::MAX);
        assert_eq!(a.add_instance_with_weight(p, 0, weight), u32::MAX);
    }
    for reply in [
        a.play(u32::MAX),
        a.pause(u32::MAX),
        a.stop(u32::MAX),
        a.seek(u32::MAX, 0),
        a.play_at(u32::MAX, 0),
        a.set_speed(u32::MAX, 1.0),
        a.set_loop(u32::MAX, "once".into()),
        a.set_window(u32::MAX, 0, None),
        a.set_rate(p, u32::MAX, 1.0),
    ] {
        assert_eq!(reply, u32::MAX);
    }
}

#[test]
fn output_revisions_silence_reload_and_removal_follow_the_engine_table() {
    let (mut a, anim, p, i) = setup(clip());
    let keys = a.output_keys();
    assert_eq!(keys.keys, ["joint/x"]);
    a.set_weight(p, i, 0.0);
    let samples = a.step_with_velocities(0, None);
    assert_eq!(samples.revision, keys.revision);
    assert_eq!(array(samples.values), [Value::Unit]);
    assert_eq!(array(samples.velocities), [Value::Unit]);
    assert!(a.step(0, None).is_empty());
    a.set_weight(p, i, 1.0);
    a.pause(p);
    let samples = a.step_values(0, None);
    assert_eq!(samples.revision, keys.revision);
    let mut c = clip();
    c.tracks[0].id = "replacement".into();
    assert!(a.reload_clip(anim, c.clone()));
    assert_ne!(a.output_keys().revision, keys.revision);
    assert_eq!(a.step(0, None)[0].track_id, "replacement");
    c.tracks[0].target = "new".into();
    assert!(a.reload_clip(anim, c));
    assert_ne!(a.output_keys().revision, keys.revision);
    assert_eq!(a.output_keys().keys, ["new"]);
    let q = a.create_player(None);
    a.add_instance(q, anim);
    assert_eq!(a.output_keys().keys, ["new", "new"]);
    assert_eq!(a.remove_instance(p, i), 1);
    assert_eq!(a.remove_instance(p, i), 0);
    assert!(a.remove_player(p));
    assert!(!a.remove_player(p));
    assert!(a.unload_animation(anim));
    assert!(!a.unload_animation(anim));
    assert!(a.output_keys().keys.is_empty());
    assert!(a.player_states()[0].instances.is_empty());
    assert_eq!(a.add_instance(q, anim), u32::MAX);
}

#[test]
fn bakes_have_values_and_optional_f64_derivatives_in_clip_local_units() {
    let mut c = clip();
    c.tracks.push(track("text", vec![point(0, "hi".into())]));
    c.tracks.push(track("bool", vec![point(0, true.into())]));
    c.tracks.push(track("empty", vec![]));
    let (mut a, anim, _, _) = setup(c);
    let plain = a
        .bake(anim, Some(4.0), Some(250_000_000), Some(750_000_000))
        .unwrap();
    let baked = a
        .bake_with_derivatives(anim, Some(4.0), Some(250_000_000), Some(750_000_000))
        .unwrap();
    assert_eq!(
        (baked.frame_rate, baked.start_ns, baked.end_ns),
        (4.0, 250_000_000, 750_000_000)
    );
    assert_eq!(baked.tracks.len(), 4);
    assert_eq!(baked.tracks[0].animatable_id, "joint/x");
    for (sample, expected) in array(baked.tracks[0].values.clone())
        .iter()
        .zip([0.25, 0.5, 0.75])
    {
        near(sample, expected);
    }
    for (p, b) in plain.tracks.iter().zip(&baked.tracks) {
        assert_eq!(p.values, b.values);
        assert!(array(p.derivatives.clone()).is_empty());
    }
    for d in array(baked.tracks[0].derivatives.clone()) {
        let Value::Option(Some(d)) = d else { panic!() };
        near(&d, 1.0);
    }
    assert_eq!(
        array(baked.tracks[1].derivatives.clone()),
        vec![Value::Option(None); 3]
    );
    assert_eq!(
        array(baked.tracks[2].derivatives.clone()),
        vec![Value::Option(None); 3]
    );
    assert!(array(baked.tracks[3].values.clone()).is_empty());
    assert!(array(baked.tracks[3].derivatives.clone()).is_empty());
    assert_eq!(
        BakedAnimation::try_from(Value::from(baked.clone())).unwrap(),
        baked
    );
    assert_eq!(a.bake(anim, None, None, None).unwrap().frame_rate, 60.0);
    assert!(a.bake(u32::MAX, None, None, None).is_none());
    for rate in [0.0, f32::NAN, 1e9] {
        assert!(a.bake(anim, Some(rate), None, None).is_none());
    }
}

/// Ports weighted blending, speed retention and reload preservation from the old wrapper.
#[test]
fn weights_blend_widths_and_reload_keeps_transport_and_instance_settings() {
    let mut a = AnimationModule::new();
    let mut narrow = legacy();
    narrow.tracks[0].points.truncate(1);
    narrow.tracks[0].points[0].value = Value::F32(0.25);
    let first = a.load_animation(narrow.clone());
    let mut wide = narrow.clone();
    wide.tracks[0].points[0].value = Value::F64(0.75);
    let second = a.load_animation(wide);
    let p = a.create_player(None);
    let i = a.add_instance(p, first);
    let j = a.add_instance_with_weight(p, second, 3.0);
    let blended = &a.step(100_000_000, None)[0].value;
    assert!(matches!(blended, Value::F64(_)));
    near(blended, 0.625);
    a.set_weight(p, j, 0.0);
    assert_eq!(a.step(0, None)[0].value, Value::F32(0.25));
    a.set_speed(p, 0.5);
    a.pause(p);
    a.step(100_000_000, None);
    assert_eq!(a.player_states()[0].time_ns, 100_000_000);
    a.play(p);
    a.step(100_000_000, None);
    let before = a.player_states().remove(0);
    assert_eq!(before.time_ns, 150_000_000);
    assert_eq!(before.speed, 0.5);
    narrow.duration = 2000;
    narrow.tracks[0].points[0].value = Value::F32(0.5);
    assert!(a.reload_animation(first, narrow));
    let after = a.player_states().remove(0);
    assert_eq!(after.time_ns, before.time_ns);
    assert_eq!(after.speed, before.speed);
    assert_eq!(after.instances, before.instances);
    assert_eq!(after.duration_ns, 2 * SECOND);
    assert_eq!(a.step(0, None)[0].value, Value::F32(0.5));
    assert_eq!(a.remove_instance(p, i), 1);
    assert!(
        a.step(0, None).is_empty(),
        "remaining instance has weight zero"
    );
}

const MS: u64 = SECOND / 1000;
const TIMEOUT: u64 = SECOND;
const STOP: u64 = 500 * MS;

/// Beat `beat` of `driver` on player `p`, acknowledging `acknowledged`.
fn beat(a: &mut AnimationModule, driver: &str, beat: u64, acknowledged: u64, p: u32) -> u64 {
    a.heartbeat(driver.into(), beat, acknowledged, vec![p], TIMEOUT, STOP)
}

#[test]
fn a_driver_acknowledging_each_beat_keeps_contact_and_silence_loses_it() {
    let (mut a, _, p, _) = setup(clip());
    a.step(0, Some(0));
    assert_eq!(a.driver_contact(), None);
    let mut answered = 0;
    for n in 1..=100 {
        a.step(0, Some(n * 50 * MS));
        answered = beat(&mut a, "studio", n, answered, p);
        assert_eq!(answered, n);
        assert!(!a.driver_contact().unwrap().lost);
    }
    // No call arrives: the steps alone find the loss.
    let last = 5_000 * MS;
    a.step(0, Some(last));
    a.step(0, Some(last + TIMEOUT - 1));
    assert!(!a.driver_contact().unwrap().lost);
    a.step(0, Some(last + TIMEOUT));
    assert_eq!(
        a.driver_contact().unwrap(),
        DriverContact {
            driver: "studio".into(),
            beat: 100,
            acknowledged: 99,
            players: vec![p],
            silent_ns: TIMEOUT,
            timeout_ns: TIMEOUT,
            stop_ns: STOP,
            lost: true,
        }
    );
}

#[test]
fn old_ack_does_not_refresh_contact() {
    let (mut a, _, p, _) = setup(clip());
    a.step(0, Some(0));
    beat(&mut a, "studio", 1, 0, p);
    beat(&mut a, "studio", 2, 1, p);
    // The driver's beats arrive, but no answer reaches it any more; an
    // acknowledgement of a beat not sent yet proves nothing either.
    for n in 3..=33 {
        a.step(0, Some((n - 2) * 50 * MS));
        let acknowledged = if n % 2 == 0 { 1 } else { 1_000 };
        assert_eq!(beat(&mut a, "studio", n, acknowledged, p), n);
    }
    let contact = a.driver_contact().unwrap();
    assert_eq!((contact.beat, contact.acknowledged), (33, 1));
    assert!(contact.lost);
    // One answer that reaches it restores the contact.
    beat(&mut a, "studio", 34, 33, p);
    assert!(!a.driver_contact().unwrap().lost);
}

#[test]
fn a_new_driver_takes_over_and_the_former_ones_beats_are_ignored() {
    let (mut a, _, p, _) = setup(clip());
    a.step(0, Some(0));
    beat(&mut a, "first", 1, 0, p);
    // Only a first beat opens a contact.
    assert_eq!(beat(&mut a, "second", 7, 0, p), 0);
    assert!(a.driver_contact().unwrap().driver == "first");
    assert_eq!(beat(&mut a, "second", 1, 0, p), 1);
    assert_eq!(beat(&mut a, "first", 2, 1, p), 0);
    assert!(!a.release_driver("first".into()));
    assert_eq!(a.driver_contact().unwrap().driver, "second");
    // A late opening beat of the driver that was replaced takes nothing back,
    // and one of the current driver restarts nothing.
    assert_eq!(beat(&mut a, "first", 1, 0, p), 0);
    assert_eq!(beat(&mut a, "second", 2, 1, p), 2);
    assert_eq!(beat(&mut a, "second", 1, 0, p), 0);
    assert_eq!(a.driver_contact().unwrap().beat, 2);
    assert!(a.release_driver("second".into()));
    assert_eq!(a.driver_contact(), None);
    // Every driver that released stays refused, not the last one alone.
    assert_eq!(beat(&mut a, "third", 1, 0, p), 1);
    assert!(a.release_driver("third".into()));
    assert_eq!(beat(&mut a, "second", 1, 0, p), 0);
    assert_eq!(beat(&mut a, "second", 2, 1, p), 0);
    assert_eq!(a.driver_contact(), None);
}

#[test]
fn a_contact_states_the_latest_beats_players_that_exist() {
    let (mut a, _, p, _) = setup(clip());
    let q = a.create_player(None);
    // Opened before the first step, which dates the contact.
    let send = |a: &mut AnimationModule, n, players| {
        a.heartbeat("studio".into(), n, 0, players, TIMEOUT, STOP)
    };
    send(&mut a, 1, vec![p]);
    a.step(0, Some(3 * SECOND));
    assert_eq!(a.driver_contact().unwrap().silent_ns, 0);
    a.step(0, Some(4 * SECOND));
    assert_eq!(a.driver_contact().unwrap().silent_ns, SECOND);
    send(&mut a, 3, vec![p, q]);
    send(&mut a, 2, vec![]);
    assert_eq!(a.driver_contact().unwrap().players, [p, q]);
    a.remove_player(p);
    assert_eq!(a.driver_contact().unwrap().players, [q]);
    for refused in [
        a.heartbeat("".into(), 1, 0, vec![q], TIMEOUT, STOP),
        a.heartbeat("studio".into(), 0, 0, vec![q], TIMEOUT, STOP),
        a.heartbeat("studio".into(), 4, 0, vec![q], 0, STOP),
    ] {
        assert_eq!(refused, 0);
    }
}

#[test]
fn a_driver_whose_first_beat_was_lost_or_whose_module_restarted_opens_with_a_later_one() {
    let (mut a, _, p, _) = setup(clip());
    // The module never saw beats 1 to 6, nor answered the 5 acknowledged.
    assert_eq!(beat(&mut a, "studio", 7, 5, p), 7);
    assert_eq!(beat(&mut a, "studio", 8, 7, p), 8);
    let contact = a.driver_contact().unwrap();
    assert_eq!((contact.beat, contact.acknowledged), (8, 7));
}

/// The player may be a client's that sends no beats by then, whom the timeout
/// of a contact it knows nothing of would stop.
#[test]
fn a_late_beat_of_a_replaced_driver_opens_no_contact_once_the_other_released() {
    let (mut a, _, p, _) = setup(clip());
    a.step(0, Some(0));
    beat(&mut a, "first", 1, 0, p);
    beat(&mut a, "second", 1, 0, p);
    assert!(a.release_driver("second".into()));
    for late in [1, 2] {
        assert_eq!(beat(&mut a, "first", late, 1, p), 0);
        assert_eq!(a.driver_contact(), None);
    }
    a.set_loop(p, "loop".into());
    a.play(p);
    for t in 1..=40 {
        a.step(0, Some(t * TIMEOUT / 10));
        assert_eq!(a.driver_contact(), None);
        assert_eq!(a.player_states()[0].state, "playing");
    }
}

#[test]
fn what_a_driver_acknowledges_from_before_a_restart_counts_for_nothing() {
    // Beats sent before the module started again, some arriving late, and the
    // last answer that reached the driver before it: no other does.
    for late in [
        [(99, 38), (101, 40), (100, 39)],
        [(101, 40), (100, 39), (99, 38)],
        [(101, 1), (102, 1), (103, 2)],
        [(101, 98), (102, 99), (103, 100)],
    ] {
        let (mut a, _, p, _) = setup(clip());
        a.step(0, Some(0));
        for (n, acknowledged) in late {
            assert_ne!(beat(&mut a, "studio", n, acknowledged, p), 0);
        }
        let last = late.map(|(_, acknowledged)| acknowledged).into_iter().max();
        for n in 1..=200 {
            assert_eq!(beat(&mut a, "studio", 103 + n, last.unwrap(), p), 103 + n);
            a.step(0, Some(n * 50 * MS));
            let lost = a.driver_contact().unwrap().lost;
            assert_eq!(lost, (n - 1) * 50 * MS >= TIMEOUT, "{late:?} {n}");
        }
        assert_eq!(a.driver_contact().unwrap().acknowledged, 0);
        // The first answer that reaches it restores the contact.
        beat(&mut a, "studio", 304, 303, p);
        assert!(!a.driver_contact().unwrap().lost);
    }
}

#[test]
fn acknowledgements_while_the_module_is_not_stepped_are_no_silence() {
    let (mut a, _, p, _) = setup(clip());
    a.step(0, Some(10 * SECOND));
    for n in 1..=40 {
        beat(&mut a, "studio", n, n - 1, p);
    }
    a.step(0, Some(610 * SECOND));
    assert!(!a.driver_contact().unwrap().lost);
    a.step(0, Some(610 * SECOND + TIMEOUT));
    assert!(a.driver_contact().unwrap().lost);
}

/// A player that `studio` drives and that plays, its last beat, 2, having
/// acknowledged the first at 50 ms of the module's clock.
fn driven() -> (AnimationModule, u32) {
    let (mut a, _, p, _) = setup(clip());
    a.step(0, Some(0));
    beat(&mut a, "studio", 1, 0, p);
    a.set_loop(p, "loop".into());
    a.play(p);
    a.step(0, Some(50 * MS));
    beat(&mut a, "studio", 2, 1, p);
    a.step(0, Some(50 * MS));
    (a, p)
}

#[test]
fn expires_reload_identity() {
    let recover =
        |a: &mut AnimationModule, driver: &str| a.recover_driver(driver.into(), "reloaded".into());

    let (mut a, _) = driven();
    a.step(0, Some(50 * MS + 30 * SECOND - 1));
    assert!(recover(&mut a, "studio"));

    let (mut a, _) = driven();
    a.step(0, Some(50 * MS + 30 * SECOND));
    assert!(!recover(&mut a, "studio"));

    let (mut a, p) = driven();
    beat(&mut a, "other", 1, 0, p);
    a.step(0, Some(SECOND));
    assert!(!recover(&mut a, "studio"));
    assert_eq!(a.driver_contact().unwrap().driver, "other");

    let (mut a, _) = driven();
    a.step(0, Some(SECOND));
    assert!(a.release_driver("studio".into()));
    assert!(!recover(&mut a, "studio"));
    assert_eq!(a.driver_contact(), None);

    // Nor does a name that was never the driver's, nor one that may not open
    // a contact.
    let (mut a, _) = driven();
    a.step(0, Some(SECOND));
    assert!(!recover(&mut a, "stranger"));
    for successor in ["", "studio"] {
        assert!(!a.recover_driver("studio".into(), successor.into()));
    }
    assert_eq!(a.driver_contact().unwrap().driver, "studio");
    // Once handed over, neither name takes it back.
    assert!(recover(&mut a, "studio"));
    a.step(0, Some(2 * SECOND));
    assert!(!recover(&mut a, "studio"));
    assert!(!a.recover_driver("reloaded".into(), "studio".into()));
}

#[test]
fn active_driver_blocks_a_copied_identity() {
    let (mut a, p) = driven();
    let mut answered = 2;
    // It asks right before each beat, when the driver was silent the longest.
    for n in 3..=40 {
        a.step(0, Some((n - 1) * 50 * MS));
        assert!(!a.recover_driver("studio".into(), "copy".into()));
        answered = beat(&mut a, "studio", n, answered, p);
        assert_eq!(answered, n);
    }
    // The last beat arrived at 1.95 s, and is dated by the next step.
    a.step(0, Some(1_950 * MS));
    a.step(0, Some(2_250 * MS - 1));
    assert!(!a.recover_driver("studio".into(), "copy".into()));
    a.step(0, Some(2_250 * MS));
    assert!(a.recover_driver("studio".into(), "copy".into()));
    // A beat of the first one that arrives late changes nothing.
    assert_eq!(beat(&mut a, "studio", 41, 40, p), 0);
    assert_eq!(beat(&mut a, "copy", 1, 0, p), 1);
    assert_eq!(beat(&mut a, "copy", 1, 0, p), 0);
}

#[test]
fn a_contact_recovered_before_its_loss_plays_on_and_stays_monitored() {
    let (mut a, p) = driven();
    a.step(0, Some(SECOND));
    assert!(a.recover_driver("studio".into(), "reloaded".into()));
    let contact = a.driver_contact().unwrap();
    assert_eq!((contact.players, contact.lost), (vec![p], false));
    assert_eq!(contact.silent_ns, 950 * MS);
    assert_eq!(a.player_states()[0].state, "playing");
    // The call acknowledges nothing: a beat with no answer acknowledged does
    // not put the loss off either.
    assert_eq!(beat(&mut a, "reloaded", 1, 0, p), 1);
    a.step(0, Some(50 * MS + TIMEOUT - 1));
    assert!(!a.driver_contact().unwrap().lost);
    assert_eq!(beat(&mut a, "reloaded", 2, 1, p), 2);
    a.step(0, Some(50 * MS + TIMEOUT));
    a.step(0, Some(2 * SECOND));
    assert!(!a.driver_contact().unwrap().lost);
    assert_eq!(a.player_states()[0].state, "playing");
    a.step(0, Some(50 * MS + 2 * TIMEOUT));
    assert!(a.driver_contact().unwrap().lost);
}

#[test]
fn a_contact_recovered_after_its_loss_stays_at_rest_until_a_new_play() {
    let (mut a, p) = driven();
    // Its page is gone half way through the eased stop.
    a.step(0, Some(50 * MS + TIMEOUT - 1));
    a.step(0, Some(50 * MS + TIMEOUT + STOP / 2));
    assert!(a.driver_contact().unwrap().lost);
    assert!(a.recover_driver("studio".into(), "reloaded".into()));
    a.play(p);
    assert_eq!(beat(&mut a, "reloaded", 1, 0, p), 1);
    a.play(p);
    a.step(0, Some(4 * SECOND));
    let rests = a.player_states()[0].clone();
    assert_eq!(rests.state, "paused");
    assert!(a.driver_contact().unwrap().lost);
    assert_eq!(beat(&mut a, "reloaded", 2, 1, p), 2);
    a.step(0, Some(4_050 * MS));
    assert!(!a.driver_contact().unwrap().lost);
    let returned = a.player_states()[0].clone();
    assert_eq!(
        (&returned.state, returned.time_ns),
        (&rests.state, rests.time_ns)
    );
    a.play(p);
    a.step(0, Some(4_100 * MS));
    assert_eq!(a.player_states()[0].state, "playing");
}

#[test]
fn a_clock_set_back_does_not_hide_a_silence() {
    let (mut a, _, p, _) = setup(clip());
    a.step(0, Some(10 * SECOND));
    beat(&mut a, "studio", 1, 0, p);
    a.step(0, Some(10 * SECOND));
    a.step(0, Some(0));
    a.step(0, Some(TIMEOUT));
    assert!(a.driver_contact().unwrap().lost);
}

#[test]
fn an_eased_stop_slows_a_player_then_holds_it_and_pause_still_acts_at_once() {
    let ease = SECOND / 5;
    let (mut a, _, p, _) = setup(clip());
    a.play(p);
    a.step_values(0, Some(0));
    a.step_values(ease, Some(ease));
    assert_eq!(a.ease_to_rest(p, ease), p);
    // Slowing evenly over 200 ms from speed 1, it goes 75 ms in the first
    // half and 100 in all.
    for (now, stands, state) in [
        (300, 275, "playing"),
        (400, 300, "paused"),
        (900, 300, "paused"),
    ] {
        a.step_values(0, Some(now * SECOND / 1_000));
        let player = &a.player_states()[0];
        assert_eq!(
            (player.time_ns, player.state.as_str()),
            (stands * SECOND / 1_000, state)
        );
    }
    a.play(p);
    a.step_values(0, Some(SECOND));
    a.ease_to_rest(p, ease);
    a.pause(p);
    a.step_values(0, Some(2 * SECOND));
    let player = &a.player_states()[0];
    assert_eq!(
        (player.time_ns, player.state.as_str()),
        (2 * SECOND / 5, "paused")
    );
    assert_eq!(a.ease_to_rest(99, ease), u32::MAX);
}

/// Two looping players, the first of them driven, both playing from 0 with
/// contact held up to 1 s.
fn driven_and_autonomous() -> (AnimationModule, u32, u32) {
    let (mut a, anim, driven, _) = setup(clip());
    let autonomous = a.create_player(None);
    a.add_instance(autonomous, anim);
    a.step(0, Some(0));
    for p in [driven, autonomous] {
        a.set_loop(p, "loop".into());
        a.play(p);
    }
    let mut answered = 0;
    for n in 1..=20 {
        answered = beat(&mut a, "studio", n, answered, driven);
        a.step(0, Some(n * 50 * MS));
    }
    (a, driven, autonomous)
}

fn player(a: &mut AnimationModule, p: u32) -> PlayerState {
    let states = a.player_states();
    states.into_iter().find(|s| s.player == p).unwrap()
}

#[test]
fn loss_stops_only_driven_motion() {
    let (mut a, driven, autonomous) = driven_and_autonomous();
    assert!(a.stops_on_loss());
    // The last answer acknowledged was dated by the step at 1 s.
    let lost = SECOND + TIMEOUT;
    a.step(0, Some(lost - 10 * MS));
    assert_eq!(player(&mut a, driven).state, "playing");
    let mut before = player(&mut a, driven).time_ns;
    let mut travelled = 0;
    for t in 0..=60 {
        a.step(0, Some(lost + t * 10 * MS));
        let now = player(&mut a, driven);
        travelled += (now.time_ns + now.duration_ns - before) % now.duration_ns;
        before = now.time_ns;
    }
    // It slows evenly over the stop, half the way a steady pass would go.
    assert!(
        travelled.abs_diff(STOP / 2 + 5 * MS) <= 6 * MS,
        "{travelled}"
    );
    let held = player(&mut a, driven);
    assert_eq!(held.state, "paused");
    assert_eq!(player(&mut a, autonomous).state, "playing");
    // Contact that returns starts nothing.
    beat(&mut a, "studio", 21, 20, driven);
    beat(&mut a, "studio", 22, 21, driven);
    a.step(0, Some(lost + SECOND));
    assert!(!a.driver_contact().unwrap().lost);
    a.step(0, Some(lost + SECOND + 100 * MS));
    assert_eq!(player(&mut a, driven), held);
    a.play(driven);
    a.step(0, Some(lost + SECOND + 200 * MS));
    assert_eq!(player(&mut a, driven).state, "playing");
}

#[test]
fn a_play_that_arrives_after_the_loss_starts_nothing() {
    let (mut a, driven, _) = driven_and_autonomous();
    let lost = SECOND + TIMEOUT;
    a.step(0, Some(lost));
    a.step(0, Some(lost + SECOND));
    assert_eq!(player(&mut a, driven).state, "paused");
    assert_eq!(a.play(driven), u32::MAX);
    a.step(0, Some(lost + SECOND + 10 * MS));
    a.step(0, Some(lost + 2 * SECOND));
    assert_eq!(player(&mut a, driven).state, "paused");
    // Once the driver has released, the player is nobody's.
    assert!(a.release_driver("studio".into()));
    a.play(driven);
    a.step(0, Some(lost + 5 * SECOND));
    assert_eq!(player(&mut a, driven).state, "playing");
}

#[test]
fn a_play_kept_by_a_link_through_the_loss_starts_nothing_wherever_it_arrives() {
    // What a client sent while the link was down arrives in order once it is
    // back: the play before, among or after the beats, none of which can
    // acknowledge an answer given since.
    for play_after in 0..=3 {
        let (mut a, driven, _) = driven_and_autonomous();
        let DriverContact {
            beat: last,
            acknowledged,
            ..
        } = a.driver_contact().unwrap();
        let lost = SECOND + TIMEOUT;
        a.step(0, Some(lost));
        a.step(0, Some(lost + 600 * MS));
        let held = player(&mut a, driven);
        assert_eq!(held.state, "paused");
        let start = |a: &mut AnimationModule| {
            assert_eq!(a.play(driven), u32::MAX);
            assert_eq!(a.play_at(driven, lost + 700 * MS), u32::MAX);
            assert_eq!(a.seek(driven, 0), u32::MAX);
        };
        for kept in 0..3 {
            if kept == play_after {
                start(&mut a);
            }
            beat(&mut a, "studio", last + 1 + kept, acknowledged, driven);
        }
        if play_after == 3 {
            start(&mut a);
        }
        a.step(0, Some(lost + 610 * MS));
        assert!(a.driver_contact().unwrap().lost);
        // The first beat sent once an answer came back ends the loss, and
        // starts nothing by itself.
        beat(&mut a, "studio", last + 4, last + 3, driven);
        a.step(0, Some(lost + 620 * MS));
        a.step(0, Some(lost + SECOND));
        assert!(!a.driver_contact().unwrap().lost);
        assert_eq!(player(&mut a, driven), held, "{play_after}");
    }
}

#[test]
fn plays_repeated_during_the_loss_do_not_prolong_the_stop() {
    let (mut a, driven, _) = driven_and_autonomous();
    let lost = SECOND + TIMEOUT;
    a.step(0, Some(lost - 10 * MS));
    for t in 0..50 {
        a.play(driven);
        a.step(0, Some(lost + t * 10 * MS));
    }
    let held = player(&mut a, driven);
    assert_eq!(held.state, "paused");
    for t in 50..100 {
        a.play(driven);
        a.step(0, Some(lost + t * 10 * MS));
        assert_eq!(player(&mut a, driven), held);
    }
}

#[test]
fn a_module_not_stepped_through_the_loss_does_not_play_on_through_it() {
    let (mut a, driven, _) = driven_and_autonomous();
    let before = player(&mut a, driven).time_ns;
    a.step(0, Some(4 * SECOND));
    let now = player(&mut a, driven);
    assert_eq!(now.state, "paused");
    assert_eq!(now.time_ns, before);
}

#[test]
fn settings_that_arrive_during_the_stop_do_not_lead_it_elsewhere() {
    type Setting = fn(&mut AnimationModule, u32) -> u32;
    let settings: [Setting; 5] = [
        |a, p| a.set_loop(p, "loop".into()),
        |a, p| a.set_loop(p, "pingpong".into()),
        |a, p| a.set_window(p, 0, Some(950 * MS)),
        |a, p| a.set_window(p, SECOND / 10, Some(SECOND / 5)),
        |a, p| a.set_length(p, Some(950 * MS)),
    ];
    for setting in settings {
        let (mut a, _, p, _) = setup(clip());
        a.set_loop(p, "once".into());
        a.step(0, Some(0));
        beat(&mut a, "studio", 1, 0, p);
        a.play_at(p, TIMEOUT - 900 * MS);
        for t in (0..=TIMEOUT).step_by(50 * MS as usize) {
            a.step(0, Some(t));
        }
        // It is 900 ms into its second as the loss is found.
        assert_eq!(setting(&mut a, p), u32::MAX);
        let mut last = player(&mut a, p).time_ns;
        for t in 1..=60 {
            a.step(0, Some(TIMEOUT + t * 10 * MS));
            let now = player(&mut a, p).time_ns;
            assert!(now >= last);
            last = now;
        }
        let held = player(&mut a, p);
        assert_eq!((held.time_ns, held.state.as_str()), (SECOND, "paused"));
        // At rest, how it plays next moves nothing.
        assert_eq!(a.set_loop(p, "loop".into()), p);
        assert_eq!(a.set_window(p, 0, Some(950 * MS)), p);
        a.step(0, Some(TIMEOUT + SECOND));
        assert_eq!(player(&mut a, p).time_ns, SECOND);
    }
}

#[test]
fn a_module_not_stepped_during_the_stop_does_not_go_on_with_it() {
    let (mut a, driven, _) = driven_and_autonomous();
    let lost = SECOND + TIMEOUT;
    for t in (SECOND..=lost + STOP / 4).step_by(5 * MS as usize) {
        a.step(0, Some(t));
    }
    let before = player(&mut a, driven);
    assert_eq!(before.state, "playing");
    a.step(0, Some(lost + STOP / 4 + TIMEOUT));
    let now = player(&mut a, driven);
    assert_eq!(
        (now.state.as_str(), now.time_ns),
        ("paused", before.time_ns)
    );
}

/// A beat that a later one overtook names a player nobody stated since.
#[test]
fn a_loss_holds_the_players_of_a_beat_that_arrives_out_of_order() {
    let (mut a, driven, other) = driven_and_autonomous();
    a.pause(other);
    for t in (SECOND..=SECOND + TIMEOUT).step_by(50 * MS as usize) {
        a.step(0, Some(t));
    }
    beat(&mut a, "studio", 30, 19, driven);
    assert_eq!(a.play(other), other);
    a.pause(other);
    beat(&mut a, "studio", 21, 19, other);
    for player in [driven, other] {
        assert_eq!(a.play(player), u32::MAX);
        assert_eq!(a.seek(player, 0), u32::MAX);
    }
    assert_eq!(a.driver_contact().unwrap().players, vec![driven]);
    beat(&mut a, "studio", 31, 30, driven);
    assert_eq!(a.play(other), other);
}

/// Beats taken before the step that follows a gap acknowledge an answer the
/// module had not seen acknowledged, but do not tell when they were sent.
#[test]
fn what_reaches_a_module_that_was_not_stepped_plays_nothing() {
    type Command = fn(&mut AnimationModule, u32) -> u32;
    let plays: [Command; 2] = [|a, p| a.play(p), |a, p| a.play_at(p, SECOND / 2)];
    for play in plays {
        let (mut a, driven, _) = driven_and_autonomous();
        a.pause(driven);
        a.step(0, Some(SECOND + 10 * MS));
        let held = player(&mut a, driven);
        beat(&mut a, "studio", 21, 20, driven);
        play(&mut a, driven);
        for t in 0..20 {
            a.step(0, Some(8 * SECOND + t * 10 * MS));
        }
        assert!(a.driver_contact().unwrap().lost);
        assert_eq!(player(&mut a, driven), held);
        beat(&mut a, "studio", 22, 21, driven);
        beat(&mut a, "studio", 23, 22, driven);
        assert_eq!(a.play(driven), driven);
    }
}

/// The gap since a step that came before the contact is none of its own.
#[test]
fn a_contact_opened_after_a_pause_of_the_steps_is_held() {
    let (mut a, _, driven, _) = setup(clip());
    a.step(0, Some(0));
    beat(&mut a, "studio", 1, 0, driven);
    a.play(driven);
    a.step(0, Some(60 * SECOND));
    a.step(0, Some(60 * SECOND + 10 * MS));
    assert!(!a.driver_contact().unwrap().lost);
    assert_eq!(player(&mut a, driven).state, "playing");
}

/// A burst of what a silent link kept, all of it sent before the driver could
/// know of the loss: beats that acknowledge no more than it had received, and
/// commands between them.
#[test]
fn what_a_silent_link_kept_moves_nothing_once_it_is_delivered() {
    type Command = fn(&mut AnimationModule, u32, u32) -> u32;
    let commands: [(&str, Command); 10] = [
        ("play", |a, p, _| a.play(p)),
        ("play_at", |a, p, _| a.play_at(p, 0)),
        ("seek", |a, p, _| a.seek(p, SECOND / 4)),
        ("stop", |a, p, _| a.stop(p)),
        ("set_weight", |a, p, i| a.set_weight(p, i, 0.5)),
        ("add_instance", |a, p, _| a.add_instance(p, 0)),
        ("set_start_offset", |a, p, i| {
            a.set_start_offset(p, i, 100 * MS as i64)
        }),
        ("set_rate", |a, p, i| a.set_rate(p, i, 0.5)),
        ("set_length", |a, p, _| a.set_length(p, Some(SECOND / 4))),
        ("reload_clip", |a, p, _| {
            if a.reload_clip(0, clip()) {
                p
            } else {
                u32::MAX
            }
        }),
    ];
    for (name, command) in commands {
        let (mut a, driven, autonomous) = driven_and_autonomous();
        let returned = SECOND + TIMEOUT + 7 * SECOND;
        for t in (SECOND..returned).step_by(10 * MS as usize) {
            a.step(0, Some(t));
        }
        let instance = player(&mut a, driven).instances[0].instance;
        let held = player(&mut a, driven);
        assert_eq!(held.state, "paused");
        // The driver had received the last answer, and no beat had said so yet.
        for n in 21..30 {
            beat(&mut a, "studio", n, 20, driven);
        }
        assert_eq!(command(&mut a, driven, instance), u32::MAX, "{name}");
        // A late beat that states another player frees this one no more than
        // one that states it.
        beat(&mut a, "studio", 30, 20, autonomous);
        assert_eq!(command(&mut a, driven, instance), u32::MAX, "{name}");
        for t in 0..20 {
            a.step(0, Some(returned + t * 10 * MS));
        }
        assert!(a.driver_contact().unwrap().lost, "{name}");
        assert_eq!(player(&mut a, driven), held, "{name}");
        // An answer given since the loss is one the driver has just received.
        beat(&mut a, "studio", 31, 30, driven);
        assert!(!a.driver_contact().unwrap().lost, "{name}");
        assert_ne!(command(&mut a, driven, instance), u32::MAX, "{name}");
    }
}
