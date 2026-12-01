//! Kinds of mechanism, and the mechanisms a host has registered.
//!
//! A kind is a way of solving a level above the robot's joints: a serial
//! chain, or a Stewart platform. Each kind is one module of this crate, which
//! publishes the functions a tree calls (its host module) and builds a
//! mechanism of its kind from a GLB and the rig's description of it. The
//! device loads every kind's host module from [`kinds`], and the host
//! registers each of a rig's chains through [`register`] by its kind's name,
//! so adding a kind is writing its module and listing it here.
//!
//! What the host asks of a mechanism outside a tick, to map a key from one
//! level to another, goes through [`Mechanism`], so the host calls the same
//! code the tree runs without knowing the kind.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use anyhow::{anyhow, Result};
use arora::HostModule;
use serde::Serialize;
use serde_json::Value as Json;

use crate::chain::Dof;
use crate::kinematics::Solution;

/// A level above the joints, as the host maps keys through it.
pub trait Mechanism: Send + Sync {
    /// Its joints, in the order its vectors take them, and its drawn-only
    /// joints.
    fn info(&self) -> Info;
    /// The target value `joints` give, in the mechanism's root frame.
    fn fk(&self, joints: &[f64]) -> Vec<f64>;
    /// The tip's pose `[x, y, z, qx, qy, qz, qw]` `joints` give.
    fn tip(&self, joints: &[f64]) -> [f64; 7];
    /// The goal the tree's solve aims at for blend `blend`, target `target`
    /// and keyed `joints`: where the joints put the tip, moved toward the
    /// target by the blend.
    fn goal(&self, blend: f64, target: &[f64], joints: &[f64]) -> Vec<f64>;
    /// The joints nearest to reaching `target`, searched from `start`.
    fn ik(&self, target: &[f64], start: &[f64]) -> Answer;
    /// The joints the tree gives at blend `blend`, target `target` and keyed
    /// `joints`: the solve to the blended goal, resolved as the tree resolves
    /// it.
    fn solve(&self, blend: f64, target: &[f64], joints: &[f64]) -> Solution;
}

/// What a mechanism tells the host about itself.
#[derive(Debug, Clone, Serialize)]
pub struct Info {
    pub kind: &'static str,
    /// Its joints: every degree of freedom its vectors index.
    pub joints: Vec<Dof>,
    /// Joints the GLB animates that only the drawing needs, worked out by the
    /// tree so the model draws assembled.
    pub drawn: Vec<Dof>,
}

/// A solve's answer: the joints and how far they leave the tip from the
/// target, and, where the kind works it out, the pose the joints put the tip
/// at.
#[derive(Debug, Clone, Serialize)]
pub struct Answer {
    #[serde(flatten)]
    pub solution: Solution,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pose: Option<[f64; 7]>,
}

/// A kind of mechanism: its name, as a rig file's chain names it; the host
/// module that publishes its functions; and how to build one.
pub struct Kind {
    /// Supported target kinds, using the rig's type names.
    pub targets: &'static [&'static str],
    /// Exported solver function names, resolved through the host module.
    pub functions: &'static [&'static str],
    /// Residual names, in the order the residual function returns them.
    pub residuals: &'static [&'static str],
    /// Whether independent joint limits describe the valid joint set.
    pub constraint: Constraint,
    pub name: &'static str,
    pub module: fn() -> HostModule,
    /// Builds the mechanism the rig's `spec` describes from `glb` and keeps it
    /// under `id` for the kind's functions.
    #[allow(clippy::type_complexity)]
    pub register: fn(id: &str, glb: &[u8], spec: &Json) -> Result<Arc<dyn Mechanism>>,
}

/// The constraint on a mechanism's joint space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Constraint {
    /// Every combination within the individual limits is valid.
    Box,
    /// Loop closure couples the joints, so their level cannot lead.
    Coupled,
}

/// Every kind, in the order the device loads their modules.
pub fn kinds() -> &'static [Kind] {
    static KINDS: [Kind; 2] = [crate::serial::KIND, crate::stewart::KIND];
    &KINDS
}

fn registry() -> &'static RwLock<HashMap<String, Arc<dyn Mechanism>>> {
    static MECHANISMS: OnceLock<RwLock<HashMap<String, Arc<dyn Mechanism>>>> = OnceLock::new();
    MECHANISMS.get_or_init(Default::default)
}

/// Builds a mechanism of kind `kind` from `glb` and the rig's `spec`, and
/// keeps it under `id`, replacing what was there.
pub fn register(kind: &str, id: &str, glb: &[u8], spec: &Json) -> Result<Arc<dyn Mechanism>> {
    let k = kinds().iter().find(|k| k.name == kind).ok_or_else(|| {
        anyhow!(
            "no kind of mechanism `{kind}`: the runtime has {}",
            names().join(", ")
        )
    })?;
    let m = (k.register)(id, glb, spec).map_err(|e| anyhow!("{kind} `{id}`: {e}"))?;
    registry()
        .write()
        .unwrap()
        .insert(id.to_string(), m.clone());
    Ok(m)
}

/// The mechanism kept under `id`.
pub fn mechanism(id: &str) -> Option<Arc<dyn Mechanism>> {
    registry().read().unwrap().get(id).cloned()
}

/// Every kind's name.
pub fn names() -> Vec<&'static str> {
    kinds().iter().map(|k| k.name).collect()
}
