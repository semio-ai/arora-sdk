//! One module state behind several contracts.
use crate::*;
use std::{cell::RefCell, rc::Rc};

/// One registration's state, shared by the contracts its functions are
/// declared in: `exports` takes an implementation by value for each contract,
/// and every contract of one registration acts on the same state.
#[derive(Clone)]
pub(crate) struct Shared(Rc<RefCell<AnimationModule>>);

impl Shared {
    pub(crate) fn new(state: AnimationModule) -> Self {
        Shared(Rc::new(RefCell::new(state)))
    }
}

macro_rules! forward {
    ($contract:ident { $($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)* }) => {
        impl $contract for Shared {
            $(fn $name(&mut self, $($arg: $ty),*) -> $ret {
                $contract::$name(&mut *self.0.borrow_mut(), $($arg),*)
            })*
        }
    };
}

forward!(AnimationContract {
    load_animation(clip: AnimationClip) -> u32;
    create_player(name: Option<String>) -> u32;
    add_instance(player: u32, anim: u32) -> u32;
    step(dt_ns: u64, time_ns: Option<u64>) -> Vec<TrackOutput>;
    play(player: u32) -> u32;
    pause(player: u32) -> u32;
    stop(player: u32) -> u32;
    seek(player: u32, time_ns: u64) -> u32;
    set_speed(player: u32, speed: f32) -> u32;
    set_loop(player: u32, mode: String) -> u32;
    set_weight(player: u32, instance: u32, weight: f32) -> u32;
    remove_instance(player: u32, instance: u32) -> u32;
    player_states() -> Vec<PlayerState>;
    bake(anim: u32, frame_rate: Option<f32>, start_ns: Option<u64>, end_ns: Option<u64>) -> Option<BakedAnimation>;
    bake_with_derivatives(anim: u32, frame_rate: Option<f32>, start_ns: Option<u64>, end_ns: Option<u64>) -> Option<BakedAnimation>;
    unload_animation(anim: u32) -> bool;
    remove_player(player: u32) -> bool;
    add_instance_with_weight(player: u32, anim: u32, weight: f32) -> u32;
    reload_animation(anim: u32, clip: AnimationClip) -> bool;
    set_window(player: u32, start_ns: u64, end_ns: Option<u64>) -> u32;
    play_at(player: u32, time_ns: u64) -> u32;
    set_start_offset(player: u32, instance: u32, offset_ns: i64) -> u32;
    set_time_scale(player: u32, instance: u32, time_scale: f32) -> u32;
    step_values(dt_ns: u64, time_ns: Option<u64>) -> StepValues;
    output_keys() -> OutputKeys;
    load_clip(clip: Clip) -> u32;
    reload_clip(anim: u32, clip: Clip) -> bool;
    set_rate(player: u32, instance: u32, rate: f64) -> u32;
    step_with_velocities(dt_ns: u64, time_ns: Option<u64>) -> StepSamples;
    set_length(player: u32, length_ns: Option<u64>) -> u32;
    set_reversed(player: u32, reversed: bool) -> u32;
});

forward!(DriverContract {
    heartbeat(driver: String, beat: u64, acknowledged: u64, players: Vec<u32>, timeout_ns: u64, stop_ns: u64) -> u64;
    release_driver(driver: String) -> bool;
    driver_contact() -> Option<DriverContact>;
    stops_on_loss() -> bool;
    recover_driver(driver: String, successor: String) -> bool;
});

forward!(EaseContract {
    ease_to_rest(player: u32, duration_ns: u64) -> u32;
});

forward!(FollowContract {
    follow_pose(driver: String, acknowledged: u64, sequence: u64, inputs: Vec<String>, profile: Vec<f64>) -> u32;
    follow_joint(input: String, measured: f64, dt_ns: u64) -> StepValues;
});
