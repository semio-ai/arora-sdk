# arora-robot-suite

The robot suite: fixtures of real robots, the cases recorded on them, and the
harness that checks Arora against those records. A change leaves a robot
unbroken when every case still gives what was recorded, within tolerance.

This crate holds the harness, the fixture format and a few synthetic
fixtures written by hand. The fixtures of Studio staging's robots live in the
private repository `semio-ai/arora-robot-fixtures`, because their data comes
from staging and arora-sdk is public. The crate is unpublished.

## Running

```bash
cargo test -p arora-robot-suite        # the unit tests, and the synthetic fixtures
ARORA_ROBOT_FIXTURES=<fixtures root> cargo test -p arora-robot-suite --test suite -- --ignored --nocapture
```

The second line runs a checkout of the fixtures repository, and `--nocapture`
shows its report (passed, pending, problems), which cargo hides for a passing
test. That repository's CI runs it against arora-sdk.

The crate is outside the workspace's default members while how QA runs the
suite is settled, so `cargo test` without `-p` skips its unit tests and
synthetic fixtures. arora-sdk's CI runs the staging robots through its
`robot-suite` job, which asks the fixtures repository for a run and reports
only its verdict, since arora-sdk's logs are public and a failing case prints
the robot's data
([docs/testing.md](../../docs/testing.md#the-robot-suite-on-the-staging-robots)).

A run only compares: nothing in this crate writes a record.

## A fixtures root

```text
pending.json
robots/
  <robot>/
    robot.json
    model.min.gltf
    cases.json
    bundle/          when the robot's family has a device bundle
```

A robot's folder name is its id; hidden entries of `robots/`, such as a
`.gitkeep`, are skipped. `pending.json`, `robot.json` and `cases.json` state
the format they are written in, `"format": 1`, and the harness refuses any
other.

### `robot.json`

| Field | Holds |
|---|---|
| `name` | The robot's name, as people call it |
| `family` | The family of robots it belongs to (`reachy-mini`), which a device bundle is keyed by |
| `source` | Where the fixture was taken from: `asset`, `release` (absent for a file no release holds), `contentHash`, `synced` (`YYYY-MM-DD`). Absent for a fixture written by hand |
| `layers` | What the robot has besides its inputs and HAL inputs: `rig`, `post-hal`, `physics` |
| `tolerances` | By value kind, the largest difference at which a number still matches its record: `closed-form` (default 1e-9) and `solve` (default 1e-6), in the values' own units |
| `bundle` | The family's device bundle, its guests pinned (see [`bundle/`](#bundle)). Absent for a robot whose model is all it has |

### `model.min.gltf`

The robot's glTF JSON without its mesh data: node frames, `RobotData`, the
rig, limits and physical attributes stay. No buffer and no image points to
data, a file or a `data:` URI; buffer declarations, their data dropped, may
stay. The harness refuses anything else, so no third-party geometry enters a
fixtures repository. It is text, so a change to a robot reads as a diff.

### `bundle/`

The device bundle of the robot's family: the guest modules its devices run,
with their records, the rig file, the behaviors and the data files they read
(calibration, envelopes, bindings), all named in the bundle's `bundle.json`;
and `emulation.json`, which says what an emulated device of the family
senses. `robot.json` pins each guest to the artifact its source published:

```json
"bundle": {
  "guests": [
    {
      "path": "arm_controller.wasm",
      "source": "semio-ai/arm-controller@0f3c9a1e",
      "version": "1.2.0",
      "sha256": "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
    }
  ]
}
```

A guest's `path` is under `bundle/`, its `source` is
`<owner>/<repository>@<commit>`, and `sha256` is its artifact's, in lowercase
hex. The harness refuses a folder holding `bundle/` without a `bundle` in
`robot.json`, or the reverse, and a guest whose artifact differs from its pin:
a robot's cases always run the code that recorded them. Arora has no loader
for device bundles, so the harness reads nothing else in `bundle/`.

### `cases.json`

```json
{
  "format": 1,
  "recordedBy": "hand",
  "cases": [
    {
      "level": "static",
      "name": "chains",
      "outputs": {
        "exact": { "chains": ["arm"], "chains/arm/joints": ["arm-shoulder", "arm-elbow"] },
        "closed-form": { "chains/arm/joints/arm-elbow/max": 2.5 }
      }
    }
  ]
}
```

`recordedBy` names what recorded the cases: a tool and the commit it ran, or
`hand`. Each case has:

- a `level`: what it checks;

  | Level | Checks |
  |---|---|
  | `static` | What loading the robot gives. A static case has no inputs and one step |
  | `rig` | The robot's inputs to its HAL inputs, over one tick or several |
  | `limits` | Limit verdicts on short trajectories, and how a refused pose resolves |
  | `post-hal` | The robot's HAL inputs to what the device sends its motors |

- a `name`, unique within its level and without `/`. A static case is named
  for what it checks, `chains`, `model` or `keys`, and any other static name
  fails the load; a case of another level names its scenario. A case's id is
  `<robot>/<level>/<name>`;
- `inputs`, in the shape its level and name define;
- `outputs`, by value kind, then by output key. A key is recorded under one
  kind.

  | Kind | Matches when |
  |---|---|
  | `exact` | it equals the record: ids, names, counts, verdicts |
  | `closed-form` | each number is within `tolerances.closed-form`: forward kinematics, mimic joints, limits read from the model |
  | `solve` | each number is within `tolerances.solve`: inverse kinematics, a platform's forward kinematics |

A case is a sequence of steps, and the case above is a sequence of one: it
writes its `inputs`, runs one tick and records its `outputs`. A case whose
outputs depend on what came before (a target reached over several ticks, a
blend between two levels, a trajectory a limit judges) lists `steps` in
place of `inputs` and `outputs`, and gives the `period` of its ticks:

```json
{
  "level": "rig",
  "name": "reach",
  "period": 0.016,
  "steps": [
    { "inputs": { "arm/target.x": 0.4 } },
    { "ticks": 30, "name": "settled", "outputs": { "solve": { "joints/arm-shoulder": 0.31 } } }
  ]
}
```

| Field | Holds |
|---|---|
| `period` | How long one tick lasts, in seconds. A case of one step may give it too |
| `steps[].inputs` | What the step writes before its first tick. A key keeps its value until a later step writes it |
| `steps[].ticks` | How many ticks the step runs; 1 when left out |
| `steps[].name` | The name the step's outputs are reported under, unique within the case and without `/` or `@`; given exactly when the step records outputs |
| `steps[].outputs` | What the robot gave after the step's last tick, as a case's `outputs`; at least one step records some |

A case passes when every recorded output of every step matches, arrays item
by item and objects field by field. Outputs the record does not hold are not
compared, and a failure names the step it happened at.

### `pending.json`

```json
{
  "format": 1,
  "pending": [
    { "cases": "reachy-mini/static/chains", "reason": "Arora reads no Stewart chain's joints" }
  ]
}
```

The cases Arora does not pass yet. An entry lists a robot's cases (`<robot>`),
a level's (`<robot>/<level>`) or one (`<robot>/<level>/<case>`), and says
what Arora lacks. Entries do not overlap. A failing case that an entry lists
is pending, and the run holds. The run fails on:

- a fixture that does not load;
- a failing case that no entry lists;
- a passing case that an entry lists: the entry goes, or narrows to the cases
  that still fail, so the list only shrinks as Arora gains what it lacks;
- an entry that names no case.

## What Arora runs

`run(root, implementation)` runs each case through `implementation`, a
function of the fixture and the case that matches on the case's `Kind` and
gives each step's outputs. It may keep what it needs between cases, such as
a device it drives. `arora` is Arora's: it runs one case and refuses every
other, naming what Arora lacks.

`static/chains` is the chains of the model's rig (the `rig` of the one node
whose `RobotData` carries one), and each serial chain's joints, as
`arora-kinematics-module` reads them:

| Output | Kind | Value |
|---|---|---|
| `chains` | exact | the rig's chain ids, in its order; empty without a rig |
| `chains/<chain>/kind` | exact | the chain's kind (`serial`) |
| `chains/<chain>/joints` | exact | its degrees of freedom, by joint id, as its path from root to tip first meets them; a mimic joint adds none |
| `chains/<chain>/joints/<joint>/min`, `max` | closed-form | the joint's limits; `null` where it states none, as for a continuous joint |
| `chains/<chain>/joints/<joint>/default` | closed-form | its default, clamped to its limits |

A rig with a chain of any other kind refuses the case.

## Cases recorded ahead of Arora

Studio records cases that Arora does not run yet; a fixtures root lists them
in `pending.json` until Arora does.

`static/model` is the robot as a simulation reads it, links and joints in the
links' tree order. A file with no joints, such as a face's, records no link
and no joint.

| Output | Kind | Value |
|---|---|---|
| `base` | exact | `fixed` or `floating` |
| `simulable` | exact | whether the model can be simulated |
| `links`, `joints` | exact | their ids, in the links' tree order |
| `links/<link>/parent` | exact | the parent link's id; `null` for a topmost link |
| `links/<link>/pose` | closed-form | `position`, and `rotation` as `[w, x, y, z]`, in the parent link's frame with every joint at 0 |
| `links/<link>/drive` | closed-form | the moving joint that carries the link: its `name`, and its `anchor` and `axis` in the link's frame; `null` for none |
| `links/<link>/physics` | closed-form | `mass`, `centerOfMass`, `diagonalInertia`, `principalAxes` (`[w, x, y, z]`), `payloadMass`, `payloadCenterOfMass`; `null` where the model states none |
| `joints/<joint>/type` | exact | `revolute`, `continuous`, `prismatic`, `fixed`, `floating` or `planar` |
| `joints/<joint>/parent`, `child` | exact | the ids of the bodies it sits in and carries |
| `joints/<joint>/animatable` | exact | the id of the animatable its value is |
| `joints/<joint>/mimic` | exact | whether it follows another joint |
| `joints/<joint>/origin` | closed-form | `translation`, and `rotation` as roll, pitch and yaw, in the parent body's frame |
| `joints/<joint>/axis` | closed-form | the axis it moves along or about |
| `joints/<joint>/limits` | closed-form | `min`, `max`, `velocity`, `acceleration`, `jerk`; `null` where the model states none |
| `joints/<joint>/physics` | closed-form | `armature`, `friction`, `damping`, `maxForce`, `stiffness`, `driveDamping`; `null` where the model states none; and `accelerationDrive` |

`static/keys` is the device keys of the robot's joints: for each animatable
a joint's value is, once, the key a device bound to the robot gets for it,
and the key meta its input and feedback carry. The key is the animatable's
published output when no other animatable of the robot publishes the same
one, and its id otherwise. A file with no joints records no key.

| Output | Kind | Value |
|---|---|---|
| `refused` | exact | whether the joints' animatables are refused, as two resolving to one key are; with `true`, no other output |
| `keys` | exact | the animatables' ids, in the joints' order |
| `keys/<animatable>/key` | exact | its key |
| `keys/<animatable>/input`, `feedback` | exact | its input key (`<key>.target_position`, or `target_value` for a string or a boolean) and its feedback key (`<key>.position` or `value`) |
| `keys/<animatable>/type`, `unit`, `description`, `editable` | exact | its meta's type (`f64`, `str`, `bool`), unit, description and whether a remote writer may set its input; `null` where none |
| `keys/<animatable>/range` | closed-form | `[min, max]`; `null` for an open end |
| `keys/<animatable>/default` | closed-form | its input's default |

`post-hal/minimum`, `post-hal/middle` and `post-hal/maximum` are a robot's
joints that follow others (mimic joints), for a robot that has some. Each
input a mimic joint follows is set to its minimum, the middle of its range
or its maximum. Every joint on that input then takes the input's value if it
leads, and `multiplier × value + offset` if it follows. An input with an
open range is left out.

| Input | Value |
|---|---|
| `<key>` | the input's value, under its key as `static/keys` records it |

| Output | Kind | Value |
|---|---|---|
| `joints/<joint>` | closed-form | the joint's value, by joint id |

`rig/rest`, `rig/joints`, `rig/minimum`, `rig/maximum`, `rig/target`,
`rig/unreachable`, `rig/blend` and `rig/base` are what a robot's
rig writes to its HAL inputs, for a robot whose file carries a rig. Each
case starts from the robot at rest, writes its inputs before its first tick,
and runs 60 ticks of 16 ms (`period` 0.016), recording every rig joint's HAL
input after tick 1 (step `tick-1`) and after tick 60 (`tick-60`): what the
rig does at once, and where its tracking and its clearance take it. The
rig runs under its default playback limits: collision on, speed off
([`limits/`](#limits-cases) applies the others).

A pose gives each joint its own fraction of its range: joint `i` of the
robot's `n`, in the chains' order, sits at `0.3 + 0.4 (i + ½) / n` of its
range from its minimum in the rising pose, and at `0.7 − 0.4 (i + ½) / n` in
the falling one, or that fraction / 2 rad past its default where its range is
open. No two joints of one range share a value, so a rig that swapped two
joints records differently.

A bound is an input's minimum or maximum, or 1 past its rest where that end
of its range is open.

| Case | Inputs |
|---|---|
| `rest` | none: the rig at rest |
| `joints` | each joint at the rising pose, every chain on its joints level, where it starts |
| `minimum`, `maximum` | each joint at its bound |
| `target` | every chain on its target level, its target where the rising pose puts its tip |
| `unreachable` | as `target`, each target moved 1 m along x past it, out of the chain's reach |
| `blend` | the joints at the rising pose, each target where the falling pose puts it, and each chain's lead halfway between its levels |
| `base` | for a rig with a floating base: every chain on its target level at rest, and the base moved 2 cm along x |

A case writes only the inputs the rig opens to writers: a coupled chain,
such as a Stewart platform, always follows its target, so its joints and its
lead are no inputs. A case other than `rest` left with none, or a `blend` with
no lead, is not recorded.

| Input | Value |
|---|---|
| `joints/<joint>` | a joint's value on its chain's joints level, by its animatable's id |
| `<address>.<field>` | a field of a chain's target or of the base, as the rig's file names its `address` (`arm/tip/target.pose.translation.x`) |
| `<chain>/lead/before`, `after`, `phase` | the chain's lead between its joints level (0) and its target level (1) |

| Output | Kind | Value |
|---|---|---|
| `<joint>/target` | solve | the HAL input the rig writes for the joint, by its animatable's id |

`rig/bundle-defaults` and `rig/bundle-inputs` are what a family's rig
behavior writes to the robot's HAL inputs, for a robot whose rig its
family's device bundle carries ([`bundle/`](#bundle)): the device runs the
bundle's behavior and guests, as its real device does. Each case runs 60
ticks of 16 ms, as the rig cases above do, and records after tick 1 and after
tick 60. A rig behavior writes no target before its inputs are written, so
its rest is no case.

| Case | Inputs |
|---|---|
| `bundle-defaults` | every input of the rig file at its default |
| `bundle-inputs` | every input of the rig file at its own rising fraction of its range, in the rig file's order |
| `bundle-minimum`, `bundle-maximum` | every input of the rig file at its bound, where a coupled rig's inputs together leave its reach |

| Input | Value |
|---|---|
| `<input>` | an input of the bundle's rig file, under its key (`reachy/head/root_target/x`) |

| Output | Kind | Value |
|---|---|---|
| `<target>` | solve | the joint target the rig behavior writes, under the key the rig file names (`stewart_1/target.position`) |

`rig/face-rest` and `rig/face-inputs` are what a face's graph writes for each
of the face's animatables, for a face whose file carries Vizij's graphs (its
`VIZIJ_bundle`): the inputs of the `vizij-face` profile, through the face's
adaptation and rig, to its shape-key weights, transforms and colours. Each
case runs 60 ticks of 16 ms, as the rig cases above do, and records after
tick 1 and after tick 60.

| Case | Inputs |
|---|---|
| `face-rest` | none: the face at its rest, which its neutral pose and its inputs' rests give |
| `face-inputs` | every input at its own rising fraction of its range, in the profile's order, or that fraction / 2 past its rest where its range is open |
| `face-minimum`, `face-maximum` | every input at its bound |

| Input | Value |
|---|---|
| `<input>` | a `vizij-face` profile input, under the face's rig prefix (`rig/<face>/standard/vizij/expression/happy`) |

| Output | Kind | Value |
|---|---|---|
| `<animatable>` | closed-form | what the graph writes for the animatable, by its RobotData id: a number, or a structured value's components in order (`x`, `y`, `z`, `w`, or `r`, `g`, `b`, `a`) |

### Limits cases

`limits/pass-pose`, `limits/pass-fast` and `limits/pass-beyond` are what
Studio's animation pass finds on short tracks of every joint animatable, for
a robot with joints: each track judged against the limits its joint declares
(`static/model`'s `joints/<joint>/limits`), as Studio judges an animation
before the robot plays it. A track runs from its joint's default at 0 ms to
one value, both keypoints with no transition stated, which an animation eases
cubically. The pass plays the tracks for as long as they run, samples them
every 10 ms and takes rates over a 20 ms control period (`period` 0.02). It
checks position, velocity, acceleration and jerk, not torque.

| Case | Each track |
|---|---|
| `pass-pose` | to its joint's rising fraction of its range in 1 s, as the rig cases' pose puts it |
| `pass-fast` | the same, in 50 ms |
| `pass-beyond` | in 1 s, 0.1 past its joint's maximum bound for an even index, past its minimum for an odd one |

| Input | Value |
|---|---|
| `tracks/<animatable>` | the track's keypoints, `[ms, value]` each |

| Output | Kind | Value |
|---|---|---|
| `violations` | exact | each interval in which a joint breaks a limit, `{ kind, joint }`, by joint, then kind, then time: `kind` is `upper`, `lower`, `velocity`, `acceleration` or `jerk`, and `joint` the joint's animatable |
| `peaks` | closed-form | each such interval's `startMs` and `endMs`, its worst value `peak` at `peakMs`, and the `limit`, in the same order |
| `clearance` | exact | for a rig that declares clearance between links: each run of samples in which a pair of links breaches its clearance, `{ links, overlapping, first, last }`, by its first sample; sample `k` is at `k` × 10 ms, and `overlapping` says whether the links overlap or only come within the pair's gap |

`limits/unlimited`, `limits/collision`, `limits/velocity` and `limits/both`
are how a robot's rig resolves a pose its playback limits refuse, for a
robot whose file carries a rig: `rig/maximum`'s inputs written under each
combination of the two limits. With `collision`, a serial chain moves toward
its pose only as far as the rig's clearance allows; with `velocity`, each of
its joints moves within its declared speed and acceleration. A rig with a
joint that declares no speed records neither case that limits speed. Each
case runs and records as the rig cases do.

| Input | Value |
|---|---|
| `limits/collision`, `limits/velocity` | whether the limit applies; Studio sets them on the robot, not through a key |
| `joints/<joint>` | as in `rig/maximum` |

| Output | Kind | Value |
|---|---|---|
| `<joint>/target` | solve | as in the rig cases |
| `held` | exact | the chains the limits hold at their last pose, their motion paused, by chain id |

`limits/bundle-unlimited`, `limits/bundle-collision`,
`limits/bundle-velocity` and `limits/bundle-both` are the same for a robot
whose rig its family's device bundle carries, where the bundle's emulation
file declares the device's limit switches (its `steps.limit`):
`rig/bundle-maximum`'s inputs, with the switches at each combination the
file accepts. They record as `rig/bundle-maximum` does.

| Input | Value |
|---|---|
| `<switch>` | a limit switch, under its key and at the value the emulation file gives for on or off (`reachy/head/keep_within_limits`, `reachy/head/limit_speed`) |
| `<input>` | as in `rig/bundle-maximum` |
