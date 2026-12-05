//! One tick of a tree on the device the browser runs, at blend 0, 1 and 0.5,
//! built the way the page builds one: chains registered from the rig file,
//! and the tree in the shape the page generates, every key and chain id under
//! the robot instance's namespace.

mod common;

use std::time::Duration;

use arora::Arora;
use arora_kinematics_module::chain::{chain_from_glb, Chain};
use arora_kinematics_module::device::{build_device, load_tree};
use arora_kinematics_module::kinematics::{blend_goal, fk, Target};
use arora_kinematics_module::mechanism;
use arora_kinematics_module::serial::{self, Serial};
use arora_types::data::{Key, StateChange};
use arora_types::value::Value;
use common::{asset, Lcg};

fn write(device: &Arora, values: Vec<(String, Value)>) {
    let mut change = StateChange::new();
    for (key, value) in values {
        change.set.insert(Key::new(key), Some(value));
    }
    device.store().write(change).expect("the store takes it");
}

fn read(device: &Arora, key: &str) -> f64 {
    match device.store().read(&[Key::new(key)]).pop().flatten() {
        Some(Value::F64(v)) => v,
        other => panic!("{key}: {other:?}"),
    }
}

fn tick(device: &mut Arora) {
    device
        .step(Duration::from_millis(10))
        .expect("the step runs");
    assert_eq!(*device.behavior_error().borrow(), None);
}

/// One chain of a rig file, as the page reads it.
struct Rigged {
    id: String,
    chain: Chain,
    kind: Target,
    target: String,
}

/// The rig file's chains, registered from the GLB under `<instance>/<chain>`
/// by their kind, as the page registers them.
fn rigged(instance: &str, glb: &[u8], rig: &str) -> Vec<Rigged> {
    let rig: serde_json::Value = serde_json::from_slice(&asset(rig)).unwrap();
    rig["chains"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let id = c["id"].as_str().unwrap().to_string();
            let kind = if c["target"]["type"].as_str().unwrap().starts_with("pose") { Target::Pose } else { Target::Position };
            let spec = serde_json::json!({ "root": c["root"]["node"], "tip": c["tip"]["node"], "target": kind, "solver": c["solver"] });
            mechanism::register("serial", &format!("{instance}/{id}"), glb, &spec).expect("the chain builds");
            let chain = serial::serial(&format!("{instance}/{id}")).unwrap().chain.clone();
            Rigged { id, chain, kind, target: c["target"]["address"].as_str().unwrap().to_string() }
        })
        .collect()
}

/// The tree the page generates for serial chains, its keys under `instance`.
fn tree(instance: &str, chains: &[Rigged]) -> String {
    let unpack = |from: &str, keys: Vec<String>| {
        let outs: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| format!("out_{i}: {{{k}}}"))
            .collect();
        format!("  unpack(values: @{from}._ret, {})", outs.join(", "))
    };
    let mut lines = vec!["parallel".to_string()];
    for c in chains {
        let ids: Vec<&str> = c.chain.joints.iter().map(|d| d.id.as_str()).collect();
        let node = format!("{instance}_{}", c.id);
        lines.push(unpack(
            &format!("{node}_rig"),
            ids.iter()
                .map(|j| format!("{instance}/{j}/target"))
                .collect(),
        ));
        lines.push(unpack(
            &format!("{node}_ik"),
            ids.iter().map(|j| format!("{instance}/ik/{j}")).collect(),
        ));
        lines.push(unpack(
            &format!("{node}_residual"),
            vec![
                format!("{instance}/{}/ik/position_error", c.id),
                format!("{instance}/{}/ik/rotation_error", c.id),
            ],
        ));
    }
    for c in chains {
        let (n, chain) = (
            format!("{instance}_{}", c.id),
            format!("{instance}/{}", c.id),
        );
        let (target, blend) = (
            format!("{instance}/{}", c.target),
            format!("{instance}/{}/blend", c.id),
        );
        let gathered: Vec<String> = c
            .chain
            .joints
            .iter()
            .enumerate()
            .map(|(i, d)| format!("v{i}: {{{instance}/joints/{}}}", d.id))
            .collect();
        lines.push(String::new());
        lines.push(format!("{n}_joints: gather({})", gathered.join(", ")));
        lines.push(format!("{n}_goal: serial_goal(chain: \"{chain}\", blend: {{{blend}}}, target: {{{target}}}, joints: @{n}_joints._ret)"));
        lines.push(format!("{n}_ik: serial_ik(chain: \"{chain}\", blend: {{{blend}}}, target: {{{target}}}, joints: @{n}_joints._ret)"));
        lines.push(format!("{n}_residual: serial_residual(chain: \"{chain}\", joints: @{n}_ik._ret, goal: @{n}_goal._ret)"));
        lines.push(format!("{n}_rig: resolve_chain(blend: {{{blend}}}, ik: @{n}_ik._ret, joints: @{n}_joints._ret)"));
    }
    lines.join("\n") + "\n"
}

/// One device carrying a copy of the robot per instance, each with its
/// chains and tree.
fn device(instances: &[&str], glb: &str, rig: &str) -> (Arora, Vec<(String, Vec<Rigged>)>) {
    let glb = asset(glb);
    let copies: Vec<(String, Vec<Rigged>)> = instances
        .iter()
        .map(|i| (i.to_string(), rigged(i, &glb, rig)))
        .collect();
    let mut device = build_device().expect("the device builds");
    load_tree(&mut device, &combined(&copies)).expect("the tree loads");
    (device, copies)
}

/// One tree for every copy: a root `parallel` holding every copy's leaves,
/// then every copy's detached nodes.
fn combined(copies: &[(String, Vec<Rigged>)]) -> String {
    let mut leaves = vec!["parallel".to_string()];
    let mut detached = Vec::new();
    for (instance, chains) in copies {
        let text = tree(instance, chains);
        let mut lines = text.lines().skip(1);
        for line in lines.by_ref() {
            if line.is_empty() {
                break;
            }
            leaves.push(line.to_string());
        }
        detached.extend(lines.map(str::to_string));
    }
    leaves.push(String::new());
    leaves.extend(detached);
    leaves.join("\n") + "\n"
}

/// A chain's keys for `keyed` joints, `target`, and `blend`, under `instance`.
fn inputs(
    instance: &str,
    c: &Rigged,
    keyed: &[f64],
    target: &[f64],
    blend: f64,
) -> Vec<(String, Value)> {
    let mut values: Vec<(String, Value)> = c
        .chain
        .joints
        .iter()
        .zip(keyed)
        .map(|(d, v)| (format!("{instance}/joints/{}", d.id), Value::F64(*v)))
        .collect();
    values.push((
        format!("{instance}/{}", c.target),
        Value::ArrayF64(target.to_vec()),
    ));
    values.push((format!("{instance}/{}/blend", c.id), Value::F64(blend)));
    values
}

/// Every chain of every copy, each at its own blend from 0, 1 and 0.5 in
/// turn, and each from its own keyed joints and target, solves to its blended
/// goal in the tick, and its Rig′ is the keyed joints at 0 and the solve
/// elsewhere: the chains' resolvers, and the copies, are independent.
fn solves_each_chain(instances: &[&str], glb: &str, rig: &str, margin: f64, seed: u64) {
    let (mut device, copies) = device(instances, glb, rig);
    let mut rng = Lcg(seed);
    let chains: Vec<(&str, &Rigged)> = copies
        .iter()
        .flat_map(|(i, cs)| cs.iter().map(move |c| (i.as_str(), c)))
        .collect();
    let keyed: Vec<(Vec<f64>, Vec<f64>)> = chains
        .iter()
        .map(|(_, c)| {
            let q = rng.joints(&c.chain, margin);
            let tip = fk(&c.chain, &rng.joints(&c.chain, margin));
            let target = c.kind.of(&tip);
            (q, target)
        })
        .collect();
    let blends = [0.0, 1.0, 0.5];
    for round in 0..3 {
        let mut values = Vec::new();
        for (n, ((instance, c), (q, target))) in chains.iter().zip(&keyed).enumerate() {
            values.extend(inputs(instance, c, q, target, blends[(n + round) % 3]));
        }
        write(&device, values);
        tick(&mut device);
        for (n, ((instance, c), (q, target))) in chains.iter().zip(&keyed).enumerate() {
            let blend = blends[(n + round) % 3];
            let ik: Vec<f64> = c
                .chain
                .joints
                .iter()
                .map(|d| read(&device, &format!("{instance}/ik/{}", d.id)))
                .collect();
            let goal = c
                .kind
                .goal(&blend_goal(&c.chain, &c.kind, blend, target, q))
                .unwrap();
            let (p, r) = arora_kinematics_module::kinematics::residual(&c.chain, &ik, &goal);
            assert!(
                p < 1e-4 && r < 1e-3,
                "{instance}/{} blend {blend}: IK is {p} m, {r} rad off",
                c.id
            );
            for (i, d) in c.chain.joints.iter().enumerate() {
                let rig = read(&device, &format!("{instance}/{}/target", d.id));
                let expected = if blend > 0.0 { ik[i] } else { q[i] };
                assert!(
                    (rig - expected).abs() < 1e-12,
                    "{instance}/{} blend {blend}, {}: {rig} vs {expected}",
                    c.id,
                    d.name
                );
            }
        }
    }
}

#[test]
fn an_arm_solves_to_its_blended_goal() {
    solves_each_chain(&["robot"], "Ur5.glb", "Ur5.rig.json", 0.1, 21);
}

#[test]
fn each_leg_solves_to_its_blended_goal() {
    solves_each_chain(&["robot"], "Edelweiss.glb", "Edelweiss.rig.json", 0.05, 33);
}

/// Two copies of one robot in one device keep to their own keys and chains.
#[test]
fn two_copies_of_a_robot_do_not_collide() {
    solves_each_chain(&["left", "right"], "Ur5.glb", "Ur5.rig.json", 0.1, 21);
}

/// A joint on two chains' paths is written by its owner alone, and the other
/// chain's solve holds it where the owner resolved it, in the same tick: the
/// tree splices the owner's resolved joints into the other's joints level.
#[test]
fn a_held_joint_takes_its_owners_value() {
    let glb = asset("Ur5.glb");
    let base = "60c6fc77-5dc7-41ed-a02b-19e70bcec2d7";
    let solver = common::solver(&common::rig_chain("Ur5.rig.json", "arm"));
    let chain = |tip: &str| chain_from_glb(&glb, base, tip, solver).unwrap();
    // The upper arm owns the shoulder and elbow; the wrist's chain runs over
    // them to the tool, and holds them.
    let upper = chain("fc2e1db0-9d1a-4e8e-92e1-8b278af25258");
    let wrist_free = chain("b383d877-963f-45fa-966a-ab694ae99814");
    let shared: Vec<String> = upper.joints.iter().map(|d| d.id.clone()).collect();
    let wrist = wrist_free.clone().holding(&shared);
    assert_eq!(wrist.held, [true, true, true, false, false, false]);
    serial::register(
        "robot/upper",
        Serial {
            chain: upper.clone(),
            target: Target::Position,
        },
    );
    serial::register(
        "robot/wrist",
        Serial {
            chain: wrist.clone(),
            target: Target::Position,
        },
    );
    let k = |key: &str| format!("{{robot/{key}}}");
    let gather = |c: &Chain| {
        c.joints
            .iter()
            .enumerate()
            .map(|(i, d)| format!("v{i}: {}", k(&format!("joints/{}", d.id))))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let own = |c: &Chain| {
        c.joints
            .iter()
            .enumerate()
            .filter(|(i, _)| !c.is_held(*i))
            .map(|(i, d)| format!("out_{i}: {}", k(&format!("{}/target", d.id))))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let tree = format!(
        "parallel\n  unpack(values: @upper_rig._ret, {})\n  unpack(values: @wrist_rig._ret, {})\n\n\
         upper_joints: gather({})\n\
         upper_ik: serial_ik(chain: \"robot/upper\", blend: {}, target: {}, joints: @upper_joints._ret)\n\
         upper_rig: resolve_chain(blend: {}, ik: @upper_ik._ret, joints: @upper_joints._ret)\n\
         wrist_keyed: gather({})\n\
         wrist_joints: splice(into: @wrist_keyed._ret, from: @upper_rig._ret, at: f64[0, 0, 1, 1, 2, 2])\n\
         wrist_ik: serial_ik(chain: \"robot/wrist\", blend: {}, target: {}, joints: @wrist_joints._ret)\n\
         wrist_rig: resolve_chain(blend: {}, ik: @wrist_ik._ret, joints: @wrist_joints._ret)\n",
        own(&upper),
        own(&wrist),
        gather(&upper),
        k("upper/blend"),
        k("upper/target.position"),
        k("upper/blend"),
        gather(&wrist),
        k("wrist/blend"),
        k("wrist/target.position"),
        k("wrist/blend"),
    );
    let mut device = build_device().unwrap();
    load_tree(&mut device, &tree).expect("the tree loads");
    let mut rng = Lcg(13);
    let keyed = rng.joints(&wrist_free, 0.1);
    let mut nearby = |q: &[f64]| {
        q.iter()
            .map(|v| v + 0.3 * (rng.next() - 0.5))
            .collect::<Vec<f64>>()
    };
    let elbow = fk(&upper, &nearby(&keyed[..3])).translation.vector;
    let reach = fk(&wrist_free, &nearby(&keyed)).translation.vector;
    let mut values: Vec<(String, Value)> = wrist
        .joints
        .iter()
        .zip(&keyed)
        .map(|(d, v)| (format!("robot/joints/{}", d.id), Value::F64(*v)))
        .collect();
    values.push((
        "robot/upper/target.position".into(),
        Value::ArrayF64(vec![elbow.x, elbow.y, elbow.z]),
    ));
    values.push((
        "robot/wrist/target.position".into(),
        Value::ArrayF64(vec![reach.x, reach.y, reach.z]),
    ));
    values.push(("robot/upper/blend".into(), Value::F64(1.0)));
    values.push(("robot/wrist/blend".into(), Value::F64(1.0)));
    write(&device, values);
    tick(&mut device);
    let rig: Vec<f64> = wrist
        .joints
        .iter()
        .map(|d| read(&device, &format!("robot/{}/target", d.id)))
        .collect();
    let (p, _) = arora_kinematics_module::kinematics::residual(
        &upper,
        &rig[..3],
        &Target::Position.goal(elbow.as_slice()).unwrap(),
    );
    assert!(p < 1e-4, "the owner solves its own target: {p} m off");
    // The wrist's solve starts from the owner's shoulder and elbow and keeps
    // them, so its own joints bring the tip no further from its target than
    // the keyed wrist angles leave it there.
    let unmoved = fk(&wrist_free, &[&rig[..3], &keyed[3..]].concat())
        .translation
        .vector;
    let moved = fk(&wrist_free, &rig).translation.vector;
    assert!(
        (moved - reach).norm() <= (unmoved - reach).norm() + 1e-9,
        "the wrist's own joints do not help"
    );
    assert!(
        (rig[3] - keyed[3]).abs() > 1e-6,
        "the wrist's own joints are solved"
    );
}

/// A joint vector longer than one `gather` takes is built by `gather_after`
/// calls in a row, as the page's tree does for a chain of more than eight
/// joints.
#[test]
fn a_joint_vector_runs_past_eight_joints() {
    let keys: Vec<String> = (0..11).map(|i| format!("robot/joints/j{i}")).collect();
    let part = |r: std::ops::Range<usize>| {
        r.map(|i| format!("v{}: {{{}}}", i % 8, keys[i]))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let tree = format!(
        "parallel\n  unpack(values: @all._ret, {})\n\nfirst: gather({})\nall: gather_after(head: @first._ret, {})\n",
        (0..11).map(|i| format!("out_{i}: {{robot/out/{i}}}")).collect::<Vec<_>>().join(", "),
        part(0..8),
        part(8..11),
    );
    let mut device = build_device().unwrap();
    load_tree(&mut device, &tree).expect("the tree loads");
    write(
        &device,
        keys.iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), Value::F64(i as f64 * 0.5)))
            .collect(),
    );
    tick(&mut device);
    for i in 0..11 {
        assert_eq!(read(&device, &format!("robot/out/{i}")), i as f64 * 0.5);
    }
}

/// The tree's blend follows the lead track: wholly at one level between two
/// keys it leads, and easing from one to the other across a span between
/// keys led by each, with no speed at either key.
#[test]
fn the_blend_follows_the_lead_track() {
    use arora_kinematics_module::core::span_blend;
    assert_eq!(span_blend(0.0, 0.0, 0.4), 0.0);
    assert_eq!(span_blend(1.0, 1.0, 0.4), 1.0);
    assert_eq!(span_blend(0.0, 1.0, 0.0), 0.0);
    assert_eq!(span_blend(0.0, 1.0, 1.0), 1.0);
    assert_eq!(span_blend(1.0, 0.0, 0.5), 0.5);
    let slope = |b: f64, a: f64, u: f64| (span_blend(b, a, u + 1e-6) - span_blend(b, a, u)) / 1e-6;
    assert!(slope(0.0, 1.0, 0.0).abs() < 1e-5 && slope(0.0, 1.0, 1.0 - 1e-6).abs() < 1e-5);
    // In a tree, a port carries the blend to the chain's functions.
    let tree = "parallel\n  unpack(values: @rig._ret, out_0: {robot/out})\n\nw: lead_blend(before: {robot/lead/before}, after: {robot/lead/after}, phase: {robot/lead/phase})\nrig: resolve_chain(blend: @w._ret, ik: f64[2], joints: f64[1])\n";
    let mut device = build_device().unwrap();
    load_tree(&mut device, tree).expect("the tree loads");
    for (before, after, phase, out) in [
        (0.0, 0.0, 0.5, 1.0),
        (1.0, 1.0, 0.5, 2.0),
        (0.0, 1.0, 0.0, 1.0),
        (0.0, 1.0, 0.3, 2.0),
    ] {
        write(
            &device,
            vec![
                ("robot/lead/before".into(), Value::F64(before)),
                ("robot/lead/after".into(), Value::F64(after)),
                ("robot/lead/phase".into(), Value::F64(phase)),
            ],
        );
        tick(&mut device);
        assert_eq!(
            read(&device, "robot/out"),
            out,
            "lead {before} → {after} at {phase}"
        );
    }
}
