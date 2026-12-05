# arora-kinematics-module

Host modules for serial-chain IK/FK, six-rod Stewart platforms and levels
of control. The crate is unpublished and uses Arora 18 without default
features. JavaScript bindings are supplied by consumers.

## Register with a device

```rust,no_run
use arora::{Arora, HostModule};
use arora_kinematics_module::{core::levels_core, mechanism};

let builder = Arora::builder()
    .with_host_module(HostModule::of::<levels_core::Module>());
let device = mechanism::kinds().iter()
    .fold(builder, |builder, kind| builder.with_host_module((kind.module)()))
    .build()?;
# Ok::<(), anyhow::Error>(())
```

`mechanism::register(kind, id, glb, spec)` builds a mechanism from RobotData
node ids. Namespace `id` per robot instance: registrations are process-wide
and replacing an id replaces the mechanism for every device using it.
`mechanism::mechanism(id)` returns direct FK, IK, blended goal and solve
operations through `Mechanism`. `device::build_device` carries all three
modules; `device::load_tree` loads a behavior tree in the text language.

`mechanism::kinds()` describes supported target kinds, exported solver
function names, residual names in output order and joint-space constraints.
Serial joints have a `box` constraint; Stewart motors have `coupled` loop
closure and cannot independently lead an animation.

## Modules and values

The host modules expose these functions:

| Host module | Functions |
|---|---|
| `levels-core` | `lead_blend`, `gather`, `gather_after`, `splice`, `resolve_chain` |
| `levels-serial` | `serial_goal`, `serial_ik`, `serial_residual`, `serial_fk` |
| `levels-stewart` | `stewart_blend_goal`, `stewart_ik`, `stewart_fk`, `stewart_residual`, `stewart_drawn` |

Targets are in the root frame, in metres and radians: pose
`[x,y,z,qx,qy,qz,qw]`, position `[x,y,z]`, orientation `[qx,qy,qz,qw]`, or a
direction point `[x,y,z]` with an aim axis and distance in its specification.
Joint vectors follow `info().joints`, including held joints. A missing or
non-finite joint takes its default. Serial targets support all four kinds;
Stewart targets support pose only.

Residuals are ordinary output values. A behavior writes serial residuals to
`<instance>/<chain>/ik/position_error` and `rotation_error`; Stewart adds
`rod_error` and `limit_excess`. The functions themselves never write keys.
A behavior routes solved joints to `ik/<joint>`, resolved motor inputs to
`<joint>/target`, and passive drawing joints to `drawn/<joint>`, all under
the instance namespace. Same-tick dependencies use tree output ports.

The leading level's authored target is retained even if unreachable.
Serial IK returns a solution within limits with residuals. Stewart solves
closed-form IK and slides from a valid start along the reachable boundary;
FK uses damped Newton and verifies the closed form. Geometry comes from the
GLB at its zero pose; six rods and closed loops are required.

For observed servo positions, `Stewart::fk_unchecked_near(motors, near)`
returns an assembled pose without enforcing motor limits or projecting it.
It requires six finite angles, starts from the supplied seed (or the GLB zero
pose) and returns `None` if rod closure on the assembly branch fails. Its
closed-form IK agrees with the observation within 1e-8 radians. It does not
change previous-search memory. Callers apply their operating envelope after
recovering the observed pose; `fk` and `fk_near` retain their projected behavior.

`Rod::angle_unchecked(pose)` exposes each rod's branch angle (radians) and
reach shortfall (metres), without motor-limit checks. Inspect `Stewart::rods`
in order to retain a first-failing-rod diagnostic. A non-finite calculation
returns `(NaN, NaN)`; callers check finiteness before testing shortfall.

`Stewart::closest_with_margins(request, from, extra)` adds caller-supplied
scalar validity margins to the mechanism's boundary slide. A deterministic
callback returns a fixed-length vector of finite values; every value must be
non-negative at a valid pose. Its margins participate in finite gradients,
projection and restoration, so smooth, consistently scaled values are
required. The supplied start must satisfy both mechanism and extra constraints;
invalid starts or non-finite inputs/evaluations return `None`. There is no
fallback start or search-memory effect. Empty extra margins reproduce the
ordinary `closest` result for a valid start. The completion flag uses the
same exact weighted-distance comparison; quaternion roundoff can leave it false
even when the returned pose is unchanged.

## Tracking a moving target

`kinematics::ik_blend` solves each frame afresh from the authored joints, so
nothing ties one frame's answer to the next. `tracking` solves each frame
from the previous answer instead:

- `tracking::track(chain, goal, previous, options)` takes one bounded step:
  damped least-squares iterations from `previous`, within the joint limits,
  each accepted only if it lowers the error. Together they move no revolute
  joint more than `options.max_step` (0.1 rad by default) and no prismatic
  joint more than `options.max_slide` (1 cm); a step that would pass a cap
  is shortened along its direction to reach it, and the call ends there.
  Where no step lowers the error short of the goal (a stretched, singular
  pose), one step along the error's most negative curvature is tried. It
  never restarts. It returns the joints, the remaining error and a
  `Status`: `OnTarget`, `Lagging` (the error fell; the next call continues)
  or `NoProgress` (nothing lowered the error: out of reach, or pinned by
  limits; the joints come back unchanged).
- `tracking::Continuation` walks a path of goals (`tracking::line`, or any
  function of a parameter from 0 to 1) on a grid fixed in the path's
  parameter, in two levels. The coarse grid has no step longer than 1 cm or
  0.05 rad by default except across a jump; each of its intervals splits
  into fine steps that number at least `options.catch_up_points` over the
  path (a player passes duration times frame rate, so a chain that fell
  behind catches up a cap per fine step). An interval is walked in its fine
  steps when the answer at its start is not on target, or when the goal at
  one of its fine points strays further than the spacings from the goal at
  its start (a turn out and back, or a jump); otherwise it is one call. At
  the default `catch_up_points` of 1 there is no fine grid, so a goal that
  moves out and back between two coarse points is not followed and a chain
  catches up only a cap per coarse step; a caller that wants either sets
  it, typically to the path's duration times a frame rate. A chain on target the whole way costs one
  call per coarse step, however dense the catch-up grid. The joints at a
  parameter do not depend on the rate it is sampled at or on seeking. A
  path with a goal that is not finite, or that needs more than
  `options.max_points` points, is refused.
- `kinematics::solve_near(chain, goal, reference)` is the fresh solve for a
  key or a drag's release: it runs the restart search and, of the answers
  that reach the goal, returns the one nearest `reference` (a free-turning
  joint measured the shorter way round, 0.1 m of slide counted as 1 rad).

All three are pure functions of their inputs: one answer bit for bit on one
platform (native and `wasm32` math libraries can differ in the last bit).
The tests pin the continuity these give on a UR5-like arm, a leg with a
mimic joint and an eight-joint arm on a prismatic lift.

### Tracking serial chains and platforms with constraints

`tracking::track_problem` takes one capped step over a `tracking::Problem`.
Construct a `SerialProblem` for a chain, goal and previous joints, or a
`PlatformProblem` for a Stewart platform, goal pose and previous pose.
Pass the adapter's `start()` and a `Stall` carried with the walk. For a
platform, decode the result with `pose` before re-centring the chart on it
for the next step. `motors` resolves the platform's configured assembly
branch through the closed form.

Attach a `MarginSource` to enforce additional inequalities. Each tracking
iteration evaluates the margins and the gradients of every row at its
current state (a source without gradients is differenced, two evaluations
per variable); each trial step then evaluates the values, and restoring a
trial that broke a margin asks for gradients of the broken rows only. For reporting alone, evaluate
the same source on the returned state, separately from the solve. Joint
bounds and the platform's rod reach and motor limits apply in every mode.

The answer says whether it is on target, lagging while moving, at the edge,
or blocked. A fresh search runs once when a stalled episode begins. Where
the search finds an alternate on target, the result includes the alternate
and whether it also satisfies the enforced declared margins. The tracker
still returns its capped local answer. Reaching the goal or moving toward
it clears the stall; clear it also when changing constraints or reseeding.

`Stewart::project_with_tracking` projects a pose request onto what the
platform and an optional `MarginSource` allow, from the previous pose.
`Stewart::project_with_budget` is the same call with a bound on how many
times the margins are evaluated; when it runs out, the answer is the best
pose found so far, marked as cut short.

### Limit and discontinuity modes

`tracking::continue_step` applies a `DiscontinuityMode` (stop short, lag
toward an alternate, or allow the jump) and a `LimitsMode` (report only, or
keep within limits) to one tracking result. `constrain_step` advances along
a proposed segment in pieces. A piece is accepted when its end passes a
point check and lower bounds over it (the mechanism's own sweep bound, and
`declared_lower_bounds` for declared margins) hold for every enforced row;
pieces grow while the bounds hold and shrink near a barrier, and the move
stops at the end of the last accepted piece. One stretch is not bounded: a
row resting on its limit whose value rises at the first thousandth of the
move is excused from its bound over that thousandth, and the result is
flagged `sampled_departure`; the rest of the move is bounded. A move along
a flat limit gains nothing and is held. A mechanism row without a bound
holds a move in either mode. An unbounded declared row holds a move under
keep within limits and is flagged under report only. A start that already breaks a declared margin is returned held with
`start_outside_limits`. With `TransitionConstraints::declared_signed`,
margins that stay signed where broken, such as
`clearance::Clearance::signed_margins`, and a lower bound on those signed
values, it may leave as long as the bound shows the broken margin stays at
or above its starting value.

For serial links, prepare a `clearance::ClearanceStepper` from the
clearance, one common-root chain per shape link, and the full joint order.
Its `step` takes the current and requested joint vectors and a movable-joint
mask. Retain the stepper between calls so distant pairs reuse their margin
bounds. Active rows use witness-point Jacobians to project the request at a
working standoff (2 mm by default). The delivered straight joint segment is
checked in at most 16 substeps; a new call can continue a lagging move.
Near a floor, support-plane gaps at both ends and a bound on angular
acceleration can certify a complete rotating subsegment. The same test
certifies the signed margin of an overlapping start. An unproved interval
is shortened within the substep budget. Joint boxes apply in
both limit modes. In report-only mode the returned violations include the
observed endpoints and `uncertified_sweep` flags any unresolved interval.

## Validation and external models

```sh
cargo check -p arora-kinematics-module --locked
cargo test -p arora-kinematics-module --locked
cargo check -p arora-kinematics-module --locked --target wasm32-unknown-unknown
```

The default suite checks a synthetic serial chain, behavior-tree output flow,
kind descriptors and Pollen-derived geometry-only Stewart IK/FK and sliding.
The Stewart fixture has no passive joint degrees of freedom.

The robot model test suites live under `tests/kinematics.rs`,
`tests/stewart.rs` and `tests/trees.rs`. They require external
models `Ur5.glb`, `Edelweiss.glb`, `ReachyMini.glb`, `ReachyMini-share.glb`
and the corresponding rig JSON files. Supply them separately and run:

```sh
ARORA_KINEMATICS_ASSETS="$KINEMATICS_ASSETS" \
  cargo test -p arora-kinematics-module --features external-model-tests
```

Without that feature those asset-dependent suites are excluded explicitly;
they are not evidence that a real imported robot or its passive joints work.

## License

Apache-2.0; see [LICENSE](LICENSE) and [NOTICE](NOTICE). The Stewart per-rod
closed form and the Reachy Mini kinematics data derive from Pollen Robotics'
Apache-2.0 `reachy_mini_rust_kinematics` and `reachy_mini` package. The
formula attribution is retained in `src/stewart.rs`.
