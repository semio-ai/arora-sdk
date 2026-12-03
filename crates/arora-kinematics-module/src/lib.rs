//! Host modules for kinematics and levels of control.
//!
//! - [`chain`]: a serial chain read from a GLB's `RobotData`, mimic joints
//!   included.
//! - [`clearance`]: self-collision margins for declared pairs of links.
//! - [`kinematics`]: FK, closest-within-limits IK, and the chain resolver.
//! - [`tracking`]: IK that follows a moving target from the previous answer,
//!   in bounded steps, and along a path on a fixed grid.
//! - [`mechanism`]: the kinds of mechanism a level can be solved by, and the
//!   mechanisms registered under instance-scoped ids.
//! - [`core`]: the host module every chain's tree uses, whatever its kind.
//! - [`serial`] and [`stewart`]: the kinds, each with the host module a
//!   behavior tree calls.
//! - [`device`]: the Arora device carrying every kind's module and a tree
//!   loaded from text.

pub mod chain;
pub mod clearance;
pub mod core;
pub mod device;
pub mod kinematics;
pub mod mechanism;
pub mod serial;
pub mod stewart;
pub mod tracking;
