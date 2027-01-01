# Changelog

All notable changes to `arora-animation-module`. The format follows
[Keep a Changelog](https://keepachangelog.com/); versions follow
[Semantic Versioning](https://semver.org/).

## [2.1.0] - unreleased

### Added

- `follow_pose` and `follow_joint` let the device follow the newest paused
  pose on its own clock and brake on cancellation or loss of driver contact.

- `@arora/animation` 3.1.0: the contact between the module and the remote
  client that drives its players, on the module's clock. `heartbeat` takes
  the client's beat, the last answer it received, the players it drives, a
  timeout and an eased stop's duration, and answers the greatest beat it
  received; contact is lost once the timeout passes with no new answer
  acknowledged, so a link that fails in one direction is a loss.
  `release_driver` ends the contact, and `driver_contact` states it as a
  `DriverContact` 1.0.0. Without a first beat nothing is monitored.
- A module that loses its driver slows the driver's players to rest over the
  duration the driver asked for, and holds them, also once contact returns.
  From the loss until the driver acknowledges an answer given after it, what
  would move them is refused, so a command that a silent link kept and
  delivers late moves nothing.
  Players that no driver states play on. `stops_on_loss` states that it does,
  for a client to read before it relies on it.
- `recover_driver` hands a contact to another name of the same client, which
  started again, as a page that reloads does: nothing that plays or rests
  changes, and a lost contact stays lost until the new name acknowledges an
  answer. The module takes the current driver's name only, once its beats
  stopped for 300 ms and for 30 s after the last answer it acknowledged.
- `DriverContract`, the contract of these five functions. `exports`
  registers them beside `AnimationContract`'s, which is unchanged, as is
  every function and record of module 3.0.0.
- `@arora/animation` 3.1.0: `ease_to_rest` slows a player evenly to rest over
  a duration, along its animation, then holds it. `pause` and `stop` still act
  at once.
- `EaseContract`, the contract of this function. `exports` registers it beside
  `AnimationContract`'s, which is unchanged, as is every function and record of
  module 3.0.0.

## [2.0.0] - 2026-10-23

### Changed

- **Breaking:** the guest is a `wasm32-wasip2` component of the
  `arora:module` world (`arora_module::artifact!`), and the header
  `module_dir` writes names the `wasm-component` executor; a host loads it
  with arora-engine 5.5's component executors. The module, its functions and
  its records are unchanged. Requires arora-module 2.3.

## [1.0.0] - 2026-10-22

### Added

- The Arora module `@arora/animation` 3.0.0 (named `animation` in the
  `arora` scope, record path `arora.animation`, id
  `76697a69-6a00-0000-0d00-000000000000`) over `arora-animation`: a
  `wasm32-wasip1` guest (`animation`) and a contract a host registers with
  a state per registration (`AnimationContract`, `exports`).
- It continues the module `@vizij/animation` 2.0.0 with the same module,
  function, parameter and record ids, and adds `load_clip`, `reload_clip`,
  `set_rate`, `step_with_velocities`, `set_length` and `set_reversed`;
  `set_loop` takes `bounce`.
- Records, in the `arora` scope: the clip format 2.0 records `Clip`,
  `ClipTrack`, `ClipKeypoint` and `ClipTransition` at 2.0.0, and
  `StepSamples` 1.0.0. `PlayerState` 1.3.0 adds `reversed` and `waiting`,
  `InstanceState` 1.2.0 adds `rate`. Every other record
  `@vizij/animation` 2.0.0 publishes in the `vizij` scope is at the next
  minor, with the same fields: `AnimationClip`, `AnimTrack` and `Keypoint`
  1.2.0; `TransitionHandle`, `TrackOutput`, `StepValues`, `OutputKeys`,
  `BakedAnimation` and `BakedTrack` 1.1.0. A registry holds one record per
  id and version, so both modules' records load into one registry.
- The `module-dir` feature: `module_dir::write`, the module directory a
  device loads the guest from (`header.json`, the guest as
  `animation.wasm`, and `records/`), and the `module_dir` example.
