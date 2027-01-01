# Arora 18.1 playback release checklist

Simulated playback results with `arora` 18.0.0 are compatibility evidence.
Verification of the published 18.1 combination
is pending. The transport and performance changes planned for 18.2 have
their own acceptance and release.

## Before publication

- [ ] Record the accepted SDK, Studio, Bridge client and router revisions,
  the robot bundle's SHA-256 and the rollback artifacts. Check the module
  ID `76697a69-6a00-0000-0d00-000000000000` and the exported signatures
  against the accepted build. Run `cargo test --locked -p arora-animation-module --test abi`.
- [ ] Confirm acceptance and the four versions below with the release
  owner. Check all eligible versions before merging. The [SDK release
  workflow](building.md#releasing) can publish every new version on its
  list on a push to `main`. Publication cannot replace an existing version.

| Delivery | Target |
| --- | --- |
| Runtime crate `arora` | 18.1.0 |
| Playback crate `arora-animation` | 1.1.0 |
| Module crate `arora-animation-module` | 2.1.0 |
| Installed robot module `@arora/animation` | 3.1.0, delivered separately |

## Verify the published inputs

- [ ] Confirm all three crate versions on crates.io. In Studio, update the
  simulated UR5 runner's exact `arora` requirement from `=18.0.0` to
  `=18.1.0`. Refresh both lockfiles under `packages/studio-arora` and
  `packages/studio-arora/tests/e2e/playback/ur5/runner`. Verify those
  three versions resolve from the registry in each, without local patches.
- [ ] Follow the Studio playback harness prerequisites. From the Studio
  repository root, rebuild both artifacts and run the published-input
  checks for [ARORA-269](https://linear.app/semio-ai/issue/ARORA-269).
  Use the rebuilt runner and module with no previous runner override.

  ```sh
  npm run build -w @semio/studio-arora
  npm run build:ur5-runner -w @semio/studio-arora
  node packages/studio-arora/tests/e2e/playback.mjs --case 1,15,23 --json release-18.1.json
  ```

- [ ] Compare all three results with the accepted run. Record the revisions,
  lockfiles and results together. Investigate any changed behavior before
  rollout. Verify the separately delivered robot bundle against the accepted
  checksum and repeat the checks with `--module <unpacked-module-directory>`
  if it differs from the module used by the harness. A changed bundle
  requires acceptance before delivery.
- [ ] Package the header, records and guest together using the
  [module build instructions](../modules/animation/readme.md#building-and-testing).
  Check for all 31 legacy signatures and both new follower methods
  (`follow_pose`, `follow_joint`) among the 39 functions in this candidate.
  A pre-release 3.1.0 bundle with 37 functions has heartbeat support only
  for this comparison. Identify the build by digest and capabilities.
- [ ] Run the Studio harness with the packaged robot bundle and
  `--cases packages/studio-arora/tests/e2e/playback/follow-cases.mjs`.
  Check delayed reversal (903) and release of a held arm after heartbeat
  expiry (904). Repeat drag and Stop cases 901 and 902 from `drag-cases.mjs`
  with both the new bundle and the streamed fallback. Keep hardware that
  can resume a retained target excluded until separately verified.
- [ ] Verify the exact 3.0.0 pin still retrieves the original bundle and
  Studio warns when independent stopping is unavailable. Confirm the 3.1.0
  module reports `stops_on_loss` and monitors the driver's players.
  Record Vizij compatibility separately and retain the previous deployment
  and bundle for rollback. Physical UR arms remain outside this release
  [under the ROS 2 HAL limitations](../crates/arora-hal-ros2/readme.md#position-controller-limitations).
