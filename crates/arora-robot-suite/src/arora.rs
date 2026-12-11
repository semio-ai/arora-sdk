//! Arora's implementation: the cases Arora runs on a robot today.

use std::collections::BTreeMap;

use anyhow::{anyhow, bail, Context, Result};
use arora_kinematics_module::chain::{chain_from_gltf, Solver};
use serde_json::{json, Value as Json};

use crate::fixture::{Case, Fixture, Kind};

/// Runs `case` on `fixture`'s robot as Arora does: the implementation
/// [`run`](crate::run) checks Arora through.
///
/// It runs the static case `chains` and refuses every other case, naming
/// what Arora lacks.
pub fn arora(fixture: &Fixture, case: &Case) -> Result<Vec<BTreeMap<String, Json>>> {
    match case.kind {
        Kind::Chains => Ok(vec![chains(&fixture.model)?]),
        Kind::Model | Kind::Keys | Kind::Rig | Kind::Limits | Kind::PostHal => bail!(
            "Arora runs no {} case named `{}` yet",
            case.level(),
            case.name
        ),
    }
}

/// The static case `chains`: the chains of the model's rig, and each serial
/// chain's joints, as `arora-kinematics-module` reads them from the model's
/// `RobotData`.
///
/// | Output | Kind | Value |
/// |---|---|---|
/// | `chains` | exact | the rig's chain ids, in its order; empty without a rig |
/// | `chains/<chain>/kind` | exact | the chain's kind (`serial`) |
/// | `chains/<chain>/joints` | exact | its degrees of freedom, by joint id, as its path from root to tip first meets them |
/// | `chains/<chain>/joints/<joint>/min`, `max` | closed-form | the joint's limits; `null` where it states none |
/// | `chains/<chain>/joints/<joint>/default` | closed-form | its default, clamped to its limits |
///
/// The rig is the `rig` of the one node whose `RobotData` carries one. A
/// chain of any other kind than `serial` refuses the case.
fn chains(model: &Json) -> Result<BTreeMap<String, Json>> {
    let rigs: Vec<&Json> = model["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| node.pointer("/extensions/RobotData/rig"))
        .collect();
    let chains: &[Json] = match rigs.as_slice() {
        [] => &[],
        [rig] => rig["chains"]
            .as_array()
            .ok_or_else(|| anyhow!("the rig has no chains"))?,
        many => bail!("{} nodes carry a rig, and a model has one", many.len()),
    };
    let mut outputs = BTreeMap::new();
    let mut ids = Vec::new();
    for chain in chains {
        let id = chain["id"]
            .as_str()
            .ok_or_else(|| anyhow!("a chain of the rig has no id"))?;
        let kind = chain["kind"].as_str().unwrap_or_default();
        if kind != "serial" {
            bail!("Arora reads the joints of serial chains only, and chain `{id}` is `{kind}`");
        }
        let node = |end: &str| {
            chain[end]["node"]
                .as_str()
                .ok_or_else(|| anyhow!("chain `{id}` names no {end} node"))
        };
        let solver: Solver = serde_json::from_value(chain["solver"].clone())
            .with_context(|| format!("chain `{id}`'s solver"))?;
        let read = chain_from_gltf(model, node("root")?, node("tip")?, solver)
            .with_context(|| format!("chain `{id}`"))?;
        ids.push(id);
        outputs.insert(format!("chains/{id}/kind"), json!(kind));
        let joints: Vec<&str> = read.joints.iter().map(|joint| joint.id.as_str()).collect();
        outputs.insert(format!("chains/{id}/joints"), json!(joints));
        for joint in &read.joints {
            let key = |field: &str| format!("chains/{id}/joints/{}/{field}", joint.id);
            // A missing limit is infinite, which JSON writes as null.
            outputs.insert(key("min"), Json::from(joint.min));
            outputs.insert(key("max"), Json::from(joint.max));
            outputs.insert(key("default"), Json::from(joint.default));
        }
    }
    outputs.insert("chains".into(), json!(ids));
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rigged(chains: Json) -> Json {
        json!({"nodes": [{"extensions": {"RobotData": {"id": "base", "rig": {"chains": chains}}}}]})
    }

    #[test]
    fn a_model_has_one_rig() {
        let rig = json!({"extensions": {"RobotData": {"rig": {"chains": []}}}});
        let model = json!({"nodes": [rig, rig]});
        let error = chains(&model).unwrap_err().to_string();
        assert!(error.contains("2 nodes carry a rig"), "{error}");
    }

    #[test]
    fn only_serial_chains_are_read() {
        let model = rigged(json!([{"id": "head", "kind": "stewart"}]));
        let error = chains(&model).unwrap_err().to_string();
        assert!(error.contains("chain `head` is `stewart`"), "{error}");
    }

    #[test]
    fn a_chain_names_its_ends() {
        let model = rigged(json!([{"id": "arm", "kind": "serial", "tip": {"node": "hand"}}]));
        let error = chains(&model).unwrap_err();
        assert!(format!("{error:#}").contains("solver"), "{error:#}");
        let solver =
            json!({"rotationWeight": 0.2, "positionTolerance": 1e-5, "rotationTolerance": 1e-4});
        let model = rigged(
            json!([{"id": "arm", "kind": "serial", "tip": {"node": "hand"}, "solver": solver}]),
        );
        let error = chains(&model).unwrap_err().to_string();
        assert!(error.contains("chain `arm` names no root node"), "{error}");
    }
}
