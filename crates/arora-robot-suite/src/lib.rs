//! The robot suite: fixtures of real robots, the cases recorded on them, and
//! the harness that checks Arora against those records.
//!
//! A fixtures root holds one folder per robot under `robots/`, and a
//! `pending.json` listing the cases Arora does not pass yet; the crate's
//! readme describes the format. [`run`] loads every robot, runs each of its
//! cases through an [`Implementation`] and compares what it gives with the
//! record, each value within the tolerance of its [`ValueKind`]. [`Arora`] is
//! Arora's implementation.

mod arora;
mod compare;
mod fixture;
mod harness;
mod pending;

pub use arora::Arora;
pub use fixture::{
    Case, Fixture, Layer, Level, Outputs, Robot, Source, Step, Tolerances, ValueKind, FORMAT,
};
pub use harness::{run, Implementation, Report};
