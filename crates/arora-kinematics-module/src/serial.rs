//! A serial chain as a kind of mechanism: the `levels-serial` host module a
//! behavior tree calls, and its registration.
//!
//! A module function receives only the arguments its call carries, so a
//! chain reaches it by id: [`register`] builds a chain from a GLB once, when
//! the page sets the robot up, and keeps it with its target's type under an
//! id, which each call names (`chain: "robot/arm"`). The registry is the
//! process's, shared by every runtime and by the direct calls the page makes,
//! so the page names every chain under its robot instance's namespace.
//!
//! The functions never fail a call: a call naming an unknown chain or
//! carrying a target of the wrong length answers an empty vector, which the
//! tree's `unpack` refuses to write, leaving the keys as they were.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use anyhow::anyhow;
use arora::HostModule;
use serde::Deserialize;

use crate::chain::{chain_from_glb, Chain, Solver};
use crate::kinematics::{self, pose_to_array, Solution, Target};
use crate::mechanism::{Answer, Info, Kind, Mechanism};

/// A chain and what its target sets of its tip.
#[derive(Debug, Clone)]
pub struct Serial {
    pub chain: Chain,
    pub target: Target,
}

/// A serial chain as a rig file describes it, nodes by `RobotData` id.
#[derive(Debug, Clone, Deserialize)]
pub struct SerialSpec {
    pub root: String,
    pub tip: String,
    pub target: Target,
    pub solver: Solver,
    /// Joints the chain's solve holds, by animatable id: joints another chain
    /// owns, and joints the rig excludes from the chain.
    #[serde(default)]
    pub held: Vec<String>,
}

pub const KIND: Kind = Kind {
    targets: &["pose", "position", "orientation", "direction"],
    functions: &["serial_goal", "serial_ik", "serial_residual", "serial_fk"],
    residuals: &["position_error", "rotation_error"],
    constraint: crate::mechanism::Constraint::Box,
    name: "serial",
    module: || HostModule::of::<levels_serial::Module>(),
    register: |id, glb, spec| {
        let spec: SerialSpec = serde_json::from_value(spec.clone()).map_err(|e| anyhow!("{e}"))?;
        let chain = chain_from_glb(glb, &spec.root, &spec.tip, spec.solver)?.holding(&spec.held);
        Ok(register(
            id,
            Serial {
                chain,
                target: spec.target,
            },
        ) as Arc<dyn Mechanism>)
    },
};

fn registry() -> &'static RwLock<HashMap<String, Arc<Serial>>> {
    static CHAINS: OnceLock<RwLock<HashMap<String, Arc<Serial>>>> = OnceLock::new();
    CHAINS.get_or_init(Default::default)
}

/// Keep `serial` under `id`, replacing what was there.
pub fn register(id: &str, serial: Serial) -> Arc<Serial> {
    let serial = Arc::new(serial);
    registry()
        .write()
        .unwrap()
        .insert(id.to_string(), serial.clone());
    serial
}

/// The chain kept under `id`.
pub fn serial(id: &str) -> Option<Arc<Serial>> {
    registry().read().unwrap().get(id).cloned()
}

impl Mechanism for Serial {
    fn info(&self) -> Info {
        Info {
            kind: KIND.name,
            joints: self.chain.joints.clone(),
            drawn: Vec::new(),
        }
    }

    fn fk(&self, joints: &[f64]) -> Vec<f64> {
        self.target.of(&kinematics::fk(&self.chain, joints))
    }

    fn tip(&self, joints: &[f64]) -> [f64; 7] {
        pose_to_array(&kinematics::fk(&self.chain, joints))
    }

    fn goal(&self, blend: f64, target: &[f64], joints: &[f64]) -> Vec<f64> {
        kinematics::blend_goal(&self.chain, &self.target, blend, target, joints)
    }

    fn ik(&self, target: &[f64], start: &[f64]) -> Answer {
        let solution = match self.target.goal(target) {
            Some(goal) => kinematics::ik(&self.chain, &goal, start),
            None => unreached(&self.chain, start),
        };
        Answer {
            solution,
            pose: None,
        }
    }

    fn solve(&self, blend: f64, target: &[f64], joints: &[f64]) -> Solution {
        let mut s = kinematics::ik_blend(&self.chain, &self.target, blend, target, joints);
        s.joints = kinematics::resolve(blend, &s.joints, joints);
        s
    }
}

/// The start, as the answer to a target that is no goal.
fn unreached(chain: &Chain, start: &[f64]) -> Solution {
    Solution {
        joints: chain.sanitize(start),
        position_error: f64::NAN,
        rotation_error: f64::NAN,
        reached: false,
    }
}

#[arora_module::module(
    id = "396e9375-0d00-44fc-bcf3-7f46e2207000",
    name = "levels-serial",
    version = "0.1.0",
    author = "Semio",
    license = "Apache-2.0",
    description = "Serial-chain IK and FK over chains read from a GLB's RobotData"
)]
pub mod levels_serial {
    use super::*;

    /// The goal (a value of the chain's target, root frame) the chain's IK
    /// solves to: where `joints` put the tip, moved toward `target` by
    /// `blend`, 0 to 1.
    #[export(id = "396e9375-0d00-44fc-bcf3-7f46e2207010")]
    pub fn serial_goal(
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207011")] chain: String,
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207012")] blend: Option<f64>,
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207013")] target: Vec<f64>,
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207014")] joints: Vec<f64>,
    ) -> Vec<f64> {
        match serial(&chain) {
            Some(s) => {
                kinematics::blend_goal(&s.chain, &s.target, blend.unwrap_or(0.0), &target, &joints)
            }
            None => Vec::new(),
        }
    }

    /// The joints of `chain` for the goal blended from where `joints` put the
    /// tip toward `target` by `blend`, within the joint limits, solved by
    /// climbing the blend from the joints, each step staying near the last,
    /// so a singular pose spreads its swing across the blend. A joint the
    /// chain holds stays where `joints` has it.
    #[export(id = "396e9375-0d00-44fc-bcf3-7f46e2207020")]
    pub fn serial_ik(
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207021")] chain: String,
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207022")] blend: Option<f64>,
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207023")] target: Vec<f64>,
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207024")] joints: Vec<f64>,
    ) -> Vec<f64> {
        match serial(&chain) {
            Some(s) if target.len() == s.target.len() => {
                kinematics::ik_blend(&s.chain, &s.target, blend.unwrap_or(0.0), &target, &joints)
                    .joints
            }
            _ => Vec::new(),
        }
    }

    /// How far `joints` leave the tip from `goal`, a value of the chain's
    /// target: `[position error in m, rotation error in rad]`, the one a
    /// target does not set being 0.
    #[export(id = "396e9375-0d00-44fc-bcf3-7f46e2207030")]
    pub fn serial_residual(
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207031")] chain: String,
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207032")] joints: Vec<f64>,
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207033")] goal: Vec<f64>,
    ) -> Vec<f64> {
        match serial(&chain).and_then(|s| Some((s.target.goal(&goal)?, s))) {
            Some((goal, s)) => {
                let (p, r) = kinematics::residual(&s.chain, &joints, &goal);
                vec![p, r]
            }
            None => Vec::new(),
        }
    }

    /// The value of the chain's target (root frame) at `joints`.
    #[export(id = "396e9375-0d00-44fc-bcf3-7f46e2207040")]
    pub fn serial_fk(
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207041")] chain: String,
        #[param(id = "396e9375-0d00-44fc-bcf3-7f46e2207042")] joints: Vec<f64>,
    ) -> Vec<f64> {
        match serial(&chain) {
            Some(s) => s.fk(&joints),
            None => Vec::new(),
        }
    }
}
