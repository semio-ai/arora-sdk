//! Generate the test trees as Rust, as a device crate generates its behavior:
//! against the function index of the modules it runs, the probe module and
//! the dataflow nodes, with the scalar dataflow nodes computed in place.

#[allow(dead_code, unused_imports)]
mod shared {
    include!("src/shared.rs");
}

use std::cell::RefCell;
use std::rc::Rc;

use shared::{probe, robot_like, HALTS, MIXED};

use arora_behavior::{FunctionIndex, ModuleFunction};
use arora_behavior_tree::compiled::codegen::{generate, Options};

fn main() {
    println!("cargo:rerun-if-changed=src/shared.rs");
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let mut index: FunctionIndex = arora_dataflow_nodes::functions::function_index()
        .iter()
        .map(|(id, function)| (*id, function.clone()))
        .collect();
    let probe = probe(Rc::new(RefCell::new(Vec::new())));
    for description in probe.descriptions() {
        index.insert(
            description.id,
            ModuleFunction {
                module_id: probe.id(),
                function_id: description.id,
                function_name: description.name.clone(),
                function: description.function.clone(),
            },
        );
    }
    let inlining: arora_behavior_tree::compiled::codegen::CodeInlining =
        Rc::new(|function, parameters| {
            arora_dataflow_nodes::functions::scalar_plan(function, parameters)
                .map(|plan| plan.rust())
        });
    for (name, ty, text) in [
        ("mixed", "Mixed", MIXED.to_string()),
        ("halts", "Halts", HALTS.to_string()),
        ("robot", "Robot", robot_like(12)),
        ("robot40", "Robot40", robot_like(40)),
    ] {
        let code = generate(
            &text,
            &index,
            &Options {
                name: ty.to_string(),
                inlining: Some(inlining.clone()),
            },
        )
        .unwrap_or_else(|e| panic!("{name} generates: {e:?}"));
        std::fs::write(out.join(format!("{name}.rs")), code).expect("write the generated tree");
    }
}
