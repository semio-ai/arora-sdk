# arora-kinematics-module

Reads a serial chain from a robot model: the path of glTF nodes from a root
node down to a tip node, each named by its `RobotData` id, with the joints
that move it and the mimic joints that follow them. The crate is
unpublished.

## Reading a chain

- `chain::chain_from_gltf(gltf, root, tip, solver)` reads the chain from a
  glTF's JSON; `chain::chain_from_glb` reads it from a binary glTF.
- A `Chain` lists its independent degrees of freedom (`joints`), in the order
  the path first meets them, and its `steps`: static transforms and joint
  motions, applied in order from the root.
- A mimic joint adds no degree of freedom: it moves as
  `multiplier * leader + offset`. A leader that is off the path is still one
  of the chain's degrees of freedom, since the path's motion depends on it.
- `Solver` states how a solve weighs and judges a pose for the chain; the
  reader keeps it with the chain.

[`src/chain.rs`](src/chain.rs) documents how each node's transform and each
joint's motion are read.

## License

Apache-2.0; see [LICENSE](LICENSE) and [NOTICE](NOTICE).
