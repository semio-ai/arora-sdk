//! Reads a serial chain from a robot model's glTF.
//!
//! - [`chain`]: the chain from a root node to a tip node, each named by its
//!   `RobotData` id: its degrees of freedom, mimic joints included, and the
//!   steps that carry the root frame to the tip frame.

pub mod chain;
