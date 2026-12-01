//! A serial chain read from a GLB's `RobotData` node extension.
//!
//! The chain is the path of glTF nodes from a root node down to a tip node,
//! each named by its `RobotData` id. A name is a label: a URDF import names
//! every mesh after the body it draws, and a joint after the node it moves,
//! so a name can stand for several nodes.
//! Every node strictly below the root, the tip included, contributes its
//! local transform; a node whose `RobotData` is a moving joint contributes
//! its joint motion instead.
//!
//! A joint node's own glTF transform is ignored: an exporter bakes the
//! joint's default value into it, and the joint's origin lives on the node
//! above it. The motion is a rotation about (or, for a prismatic joint, a
//! translation along) `RobotData.axis`, expressed in the joint node's parent
//! frame.
//!
//! Mimic joints (`RobotData.mimicTransform { multiplier, offset }`) carry the
//! `jointValue` animatable of the joint they follow; the leader is the joint
//! that carries the same animatable id without a `mimicTransform`. A mimic
//! adds no degree of freedom: its value is `multiplier * leader + offset`.
//! A leader that is off the path still becomes one of the chain's degrees of
//! freedom, since the path's motion depends on it.

use std::collections::HashMap;

use anyhow::{anyhow, bail, Context, Result};
use nalgebra::{Isometry3, Matrix3, Quaternion, Rotation3, Translation3, UnitQuaternion, Vector3};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;

/// How a solve weighs and judges a pose, as the rig states it for a chain.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Solver {
    /// Metres of position error worth one radian of orientation error, where
    /// a target trades the two off.
    pub rotation_weight: f64,
    /// Position error under which a target counts as reached, in metres.
    pub position_tolerance: f64,
    /// Orientation error under which a target counts as reached, in radians.
    pub rotation_tolerance: f64,
}

/// One independent degree of freedom: what `joints` vectors index.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Dof {
    /// The leading joint's `jointValue` animatable id: what a key, a track
    /// and the scene's joint control name it by.
    pub id: String,
    /// The leading joint's `RobotData` name: a label, never looked up.
    pub name: String,
    /// Lower and upper limits; `-inf`/`inf` when the joint states none.
    pub min: f64,
    pub max: f64,
    /// The animatable's default value, clamped to the limits.
    pub default: f64,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum JointKind {
    Revolute,
    Prismatic,
}

/// One link of the chain, applied in order from the root.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Step {
    /// A static transform: translation, then rotation as `[x, y, z, w]`.
    Fixed {
        translation: [f64; 3],
        rotation: [f64; 4],
    },
    /// A joint's motion about or along `axis`, driven by degree of freedom
    /// `dof` as `multiplier * q[dof] + offset`.
    Joint {
        name: String,
        kind: JointKind,
        axis: [f64; 3],
        dof: usize,
        multiplier: f64,
        offset: f64,
    },
}

/// A serial chain, root frame to tip frame.
#[derive(Debug, Clone, Serialize)]
pub struct Chain {
    pub root: String,
    pub tip: String,
    /// The independent degrees of freedom, in the order the path first meets
    /// them.
    pub joints: Vec<Dof>,
    pub steps: Vec<Step>,
    /// Per degree of freedom, whether a solve holds it where its start has
    /// it: a joint another chain owns, or one the rig excludes from this
    /// chain. FK still moves the tip by it. Empty when none is held.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<bool>,
    pub solver: Solver,
}

impl Chain {
    pub fn dof(&self) -> usize {
        self.joints.len()
    }

    /// Whether a solve holds degree of freedom `i` at its start.
    pub fn is_held(&self, i: usize) -> bool {
        self.held.get(i).copied().unwrap_or(false)
    }

    /// The chain with those of the joints `ids` (animatable ids) that are
    /// among its degrees of freedom held. A rig names a shared joint once for
    /// the whole robot, so an id off this chain's path is no error here.
    pub fn holding(mut self, ids: &[String]) -> Chain {
        self.held = self.joints.iter().map(|d| ids.contains(&d.id)).collect();
        self
    }

    /// Each joint's default value.
    pub fn defaults(&self) -> Vec<f64> {
        self.joints.iter().map(|j| j.default).collect()
    }

    /// `joints` clamped to the limits, a missing or non-finite entry taking
    /// the joint's default: the form every solver input is brought to.
    pub fn sanitize(&self, joints: &[f64]) -> Vec<f64> {
        self.joints
            .iter()
            .enumerate()
            .map(|(i, dof)| match joints.get(i) {
                Some(v) if v.is_finite() => v.clamp(dof.min, dof.max),
                _ => dof.default,
            })
            .collect()
    }
}

/// The JSON chunk of a binary glTF.
pub fn glb_json(glb: &[u8]) -> Result<Json> {
    if glb.len() < 20 || &glb[0..4] != b"glTF" {
        bail!("not a binary glTF");
    }
    let length = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let kind = &glb[16..20];
    if kind != b"JSON" || 20 + length > glb.len() {
        bail!("the GLB's first chunk is not its JSON");
    }
    serde_json::from_slice(&glb[20..20 + length]).context("the GLB's JSON does not parse")
}

/// The chain from the node whose `RobotData` id is `root` to the one whose
/// id is `tip`, in `glb`, solved as `solver` says.
pub fn chain_from_glb(glb: &[u8], root: &str, tip: &str, solver: Solver) -> Result<Chain> {
    chain_from_gltf(&glb_json(glb)?, root, tip, solver)
}

pub fn chain_from_gltf(gltf: &Json, root: &str, tip: &str, solver: Solver) -> Result<Chain> {
    let nodes = gltf["nodes"]
        .as_array()
        .ok_or_else(|| anyhow!("the glTF has no nodes"))?;
    let mut parent = vec![None; nodes.len()];
    for (i, node) in nodes.iter().enumerate() {
        for child in node["children"].as_array().into_iter().flatten() {
            let c = child
                .as_u64()
                .ok_or_else(|| anyhow!("node {i}: bad child"))? as usize;
            parent[c] = Some(i);
        }
    }
    let robot = |i: usize| nodes[i].pointer("/extensions/RobotData");
    let name_of = |i: usize| {
        robot(i)
            .and_then(|r| r["name"].as_str())
            .filter(|n| !n.is_empty())
            .or_else(|| nodes[i]["name"].as_str())
    };
    let find = |id: &str| -> Result<usize> {
        let found: Vec<usize> = (0..nodes.len())
            .filter(|&i| robot(i).and_then(|r| r["id"].as_str()) == Some(id))
            .collect();
        match found.as_slice() {
            [one] => Ok(*one),
            [] => bail!("no node has the RobotData id `{id}`"),
            many => bail!(
                "{} nodes have the RobotData id `{id}`: {many:?}",
                many.len()
            ),
        }
    };
    let root_index = find(root)?;
    let tip_index = find(tip)?;

    // The path, tip up to (not including) the root.
    let mut path = Vec::new();
    let mut at = tip_index;
    while at != root_index {
        path.push(at);
        at = parent[at].ok_or_else(|| {
            anyhow!(
                "`{root}` ({}) is not an ancestor of `{tip}` ({})",
                name_of(root_index).unwrap_or("unnamed"),
                name_of(tip_index).unwrap_or("unnamed")
            )
        })?;
    }
    path.reverse();

    // Every joint's animatable id, to find a mimic's leader anywhere in the
    // file.
    let animatable =
        |i: usize| robot(i).and_then(|r| r.pointer("/features/jointValue/value/id")?.as_str());
    let is_mimic = |i: usize| robot(i).is_some_and(|r| r.get("mimicTransform").is_some());
    let mut leaders: HashMap<&str, usize> = HashMap::new();
    for i in 0..nodes.len() {
        if let (Some(id), false) = (animatable(i), is_mimic(i)) {
            if moving_kind(robot(i)).is_some() {
                leaders.insert(id, i);
            }
        }
    }

    let mut joints: Vec<Dof> = Vec::new();
    let mut dof_of_node: HashMap<usize, usize> = HashMap::new();
    let mut steps: Vec<Step> = Vec::new();
    for &i in &path {
        let data = robot(i);
        match moving_kind(data) {
            Some(kind) => {
                let data = data.unwrap();
                let name = name_of(i).unwrap_or_default().to_string();
                let (leader, multiplier, offset) = if is_mimic(i) {
                    let mimic = &data["mimicTransform"];
                    let id = animatable(i)
                        .ok_or_else(|| anyhow!("mimic joint `{name}` names no animatable"))?;
                    let leader = *leaders
                        .get(id)
                        .ok_or_else(|| anyhow!("mimic joint `{name}`: no joint leads `{id}`"))?;
                    (
                        leader,
                        mimic["multiplier"].as_f64().unwrap_or(1.0),
                        mimic["offset"].as_f64().unwrap_or(0.0),
                    )
                } else {
                    (i, 1.0, 0.0)
                };
                let dof = match dof_of_node.get(&leader) {
                    Some(&d) => d,
                    None => {
                        joints.push(
                            dof_from(robot(leader).unwrap(), name_of(leader))
                                .with_context(|| format!("joint `{name}`"))?,
                        );
                        dof_of_node.insert(leader, joints.len() - 1);
                        joints.len() - 1
                    }
                };
                let axis = vec3(&data["axis"]).unwrap_or(Vector3::x());
                let axis = axis
                    .try_normalize(1e-12)
                    .ok_or_else(|| anyhow!("joint `{name}` has a zero axis"))?;
                steps.push(Step::Joint {
                    name,
                    kind,
                    axis: [axis.x, axis.y, axis.z],
                    dof,
                    multiplier,
                    offset,
                });
            }
            None => {
                let local = node_transform(&nodes[i])
                    .with_context(|| format!("node {i} ({:?})", name_of(i)))?;
                push_fixed(&mut steps, local);
            }
        }
    }
    Ok(Chain {
        root: root.to_string(),
        tip: tip.to_string(),
        joints,
        steps,
        held: Vec::new(),
        solver,
    })
}

/// A moving joint's kind, from its `RobotData.type`; `None` for anything
/// else, fixed joints included.
fn moving_kind(data: Option<&Json>) -> Option<JointKind> {
    match data?["type"].as_str()? {
        "revolute" | "continuous" => Some(JointKind::Revolute),
        "prismatic" => Some(JointKind::Prismatic),
        _ => None,
    }
}

fn dof_from(data: &Json, name: Option<&str>) -> Result<Dof> {
    let value = &data["features"]["jointValue"]["value"];
    let id = value["id"]
        .as_str()
        .ok_or_else(|| anyhow!("the joint has no jointValue animatable id"))?;
    let constraints = &value["constraints"];
    let continuous = data["type"].as_str() == Some("continuous");
    let min = (!continuous)
        .then(|| constraints["min"].as_f64())
        .flatten()
        .unwrap_or(f64::NEG_INFINITY);
    let max = (!continuous)
        .then(|| constraints["max"].as_f64())
        .flatten()
        .unwrap_or(f64::INFINITY);
    let default = value["default"].as_f64().unwrap_or(0.0).clamp(min, max);
    Ok(Dof {
        id: id.to_string(),
        name: name.unwrap_or_default().to_string(),
        min,
        max,
        default,
    })
}

fn vec3(v: &Json) -> Option<Vector3<f64>> {
    Some(Vector3::new(
        v["x"].as_f64()?,
        v["y"].as_f64()?,
        v["z"].as_f64()?,
    ))
}

fn floats<const N: usize>(v: &Json) -> Option<[f64; N]> {
    let a = v.as_array()?;
    if a.len() != N {
        return None;
    }
    let mut out = [0.0; N];
    for (o, x) in out.iter_mut().zip(a) {
        *o = x.as_f64()?;
    }
    Some(out)
}

/// A glTF node's local transform, scale dropped: a kinematic chain is rigid.
fn node_transform(node: &Json) -> Result<Isometry3<f64>> {
    if let Some(m) = floats::<16>(&node["matrix"]) {
        // Column-major.
        let rotation = Matrix3::new(m[0], m[4], m[8], m[1], m[5], m[9], m[2], m[6], m[10]);
        let rotation = Rotation3::from_matrix(&rotation);
        return Ok(Isometry3::from_parts(
            Translation3::new(m[12], m[13], m[14]),
            UnitQuaternion::from_rotation_matrix(&rotation),
        ));
    }
    let t = match &node["translation"] {
        Json::Null => [0.0; 3],
        v => floats::<3>(v).ok_or_else(|| anyhow!("bad translation {v}"))?,
    };
    let r = match &node["rotation"] {
        Json::Null => [0.0, 0.0, 0.0, 1.0],
        v => floats::<4>(v).ok_or_else(|| anyhow!("bad rotation {v}"))?,
    };
    Ok(Isometry3::from_parts(
        Translation3::new(t[0], t[1], t[2]),
        UnitQuaternion::from_quaternion(Quaternion::new(r[3], r[0], r[1], r[2])),
    ))
}

/// Append a static transform, folding it into a static step before it so FK
/// does one multiply per run of static nodes.
fn push_fixed(steps: &mut Vec<Step>, local: Isometry3<f64>) {
    if local.translation.vector.norm() < 1e-15 && local.rotation.angle() < 1e-15 {
        return;
    }
    let combined = match steps.last() {
        Some(Step::Fixed { .. }) => {
            let Some(Step::Fixed {
                translation,
                rotation,
            }) = steps.pop()
            else {
                unreachable!()
            };
            fixed_isometry(&translation, &rotation) * local
        }
        _ => local,
    };
    let q = combined.rotation.quaternion();
    let t = combined.translation.vector;
    steps.push(Step::Fixed {
        translation: [t.x, t.y, t.z],
        rotation: [q.i, q.j, q.k, q.w],
    });
}

pub(crate) fn fixed_isometry(translation: &[f64; 3], rotation: &[f64; 4]) -> Isometry3<f64> {
    Isometry3::from_parts(
        Translation3::new(translation[0], translation[1], translation[2]),
        UnitQuaternion::from_quaternion(Quaternion::new(
            rotation[3],
            rotation[0],
            rotation[1],
            rotation[2],
        )),
    )
}
