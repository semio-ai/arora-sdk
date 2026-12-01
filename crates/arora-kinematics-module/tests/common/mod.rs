#![allow(dead_code)]

use std::collections::HashMap;

use nalgebra::{Isometry3, Quaternion, Translation3, UnitQuaternion, Vector3};
use serde_json::Value as Json;

use arora_kinematics_module::chain::{chain_from_glb, glb_json, Chain, Solver};

pub fn asset(name: &str) -> Vec<u8> {
    let root = std::env::var("ARORA_KINEMATICS_ASSETS")
        .unwrap_or_else(|_| format!("{}/tests/assets", env!("CARGO_MANIFEST_DIR")));
    let path = format!("{root}/{name}");
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The chain entry `chain` of rig file `rig`.
pub fn rig_chain(rig: &str, chain: &str) -> Json {
    let rig: Json = serde_json::from_slice(&asset(rig)).unwrap();
    rig["chains"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == chain)
        .unwrap_or_else(|| panic!("{rig}: no chain {chain}"))
        .clone()
}

/// The solver a rig file's chain entry states.
pub fn solver(c: &Json) -> Solver {
    serde_json::from_value(c["solver"].clone()).expect("the chain states its solver")
}

/// The chain a rig file's chain entry names, built from `glb`.
pub fn rigged(glb: &str, rig: &str, chain: &str) -> Chain {
    let c = rig_chain(rig, chain);
    chain_from_glb(
        &asset(glb),
        c["root"]["node"].as_str().unwrap(),
        c["tip"]["node"].as_str().unwrap(),
        solver(&c),
    )
    .unwrap_or_else(|e| panic!("{chain}: {e}"))
}

pub fn ur5() -> Chain {
    rigged("Ur5.glb", "Ur5.rig.json", "arm")
}

pub fn leg(leg: &str) -> Chain {
    rigged("Edelweiss.glb", "Edelweiss.rig.json", leg)
}

/// A fixed pseudo-random sequence in [0, 1).
pub struct Lcg(pub u64);
impl Lcg {
    pub fn next(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Joints drawn within `chain`'s limits, kept `margin` inside them.
    pub fn joints(&mut self, chain: &Chain, margin: f64) -> Vec<f64> {
        chain
            .joints
            .iter()
            .map(|j| {
                let (lo, hi) = (j.min + margin, j.max - margin);
                lo + (hi - lo) * self.next()
            })
            .collect()
    }
}

/// The tip's transform relative to the root, walking the glTF itself: each
/// node's own TRS, except the joints `rotations` names, whose rotation is
/// replaced by the given one. An independent reading of the file, to check
/// the chain against.
pub fn gltf_walk(
    glb: &[u8],
    root: &str,
    tip: &str,
    rotations: &HashMap<&str, UnitQuaternion<f64>>,
) -> Isometry3<f64> {
    let gltf = glb_json(glb).unwrap();
    let nodes = gltf["nodes"].as_array().unwrap();
    let name = |n: &Json| -> Option<String> {
        n.pointer("/extensions/RobotData/name")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };
    let index = |target: &str| {
        nodes
            .iter()
            .position(|n| {
                name(n).as_deref() == Some(target)
                    && n.pointer("/extensions/RobotData/type")
                        .and_then(|t| t.as_str())
                        != Some("shape")
            })
            .unwrap()
    };
    let mut parent = vec![None; nodes.len()];
    for (i, n) in nodes.iter().enumerate() {
        for c in n["children"].as_array().into_iter().flatten() {
            parent[c.as_u64().unwrap() as usize] = Some(i);
        }
    }
    let (r, mut at) = (index(root), index(tip));
    let mut t = Isometry3::identity();
    while at != r {
        let n = &nodes[at];
        let tr = n["translation"]
            .as_array()
            .map(|a| {
                Vector3::new(
                    a[0].as_f64().unwrap(),
                    a[1].as_f64().unwrap(),
                    a[2].as_f64().unwrap(),
                )
            })
            .unwrap_or_else(Vector3::zeros);
        let rot = match name(n).and_then(|nm| rotations.get(nm.as_str()).copied()) {
            Some(q) => q,
            None => n["rotation"]
                .as_array()
                .map(|a| {
                    let f = |i: usize| a[i].as_f64().unwrap();
                    UnitQuaternion::from_quaternion(Quaternion::new(f(3), f(0), f(1), f(2)))
                })
                .unwrap_or_else(UnitQuaternion::identity),
        };
        t = Isometry3::from_parts(Translation3::from(tr), rot) * t;
        at = parent[at].unwrap();
    }
    t
}
