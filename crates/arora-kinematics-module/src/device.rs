//! The Arora device the spike runs: the core module and every kind's
//! module, and a behavior tree loaded from its text form. Nothing here knows
//! a robot: the page registers the mechanisms a rig names and generates the
//! tree from the rig file.

use anyhow::{anyhow, bail, Result};
use arora::{Arora, FunctionIndex, HostModule, MethodSignature, ModuleFunction};
use arora_behavior::interpreter_module;
use arora_behavior_tree::text;

use crate::core::levels_core;
use crate::mechanism::kinds;

/// A device carrying the core module and every kind's module, on the
/// runtime's in-process defaults otherwise (fake HAL, private store, no
/// bridge).
pub fn build_device() -> Result<Arora> {
    kinds()
        .iter()
        .fold(
            Arora::builder().with_host_module(HostModule::of::<levels_core::Module>()),
            |b, k| b.with_host_module((k.module)()),
        )
        .build()
}

/// The function index a tree's names resolve against: the device's methods.
pub fn function_index(methods: &[MethodSignature]) -> FunctionIndex {
    methods
        .iter()
        .map(|m| {
            (
                m.id,
                ModuleFunction {
                    module_id: m.module_id,
                    function_id: m.id,
                    function_name: m.name.clone(),
                    function: m.function.clone(),
                },
            )
        })
        .collect()
}

/// The graph of a tree's text, or every error with its `line:column`.
/// Warnings do not stop it.
pub fn resolve_tree(source: &str, functions: &FunctionIndex) -> Result<arora_behavior::Graph> {
    let parsed = text::parse(source);
    let loaded = text::resolve(&parsed.document, functions);
    let errors: Vec<String> = parsed
        .diagnostics
        .iter()
        .chain(&loaded.diagnostics)
        .filter(|d| d.severity == text::Severity::Error)
        .map(|d| {
            let (line, column) = line_column(source, d.span.start);
            format!("{line}:{column}: {}", d.message)
        })
        .collect();
    if !errors.is_empty() {
        bail!("the tree does not resolve: {}", errors.join("; "));
    }
    Ok(loaded.graph)
}

fn line_column(source: &str, offset: usize) -> (usize, usize) {
    let before = &source[..offset.min(source.len())];
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
    (line, column)
}

/// Load `source` as `device`'s behavior; it runs from the next step.
pub fn load_tree(device: &mut Arora, source: &str) -> Result<()> {
    let graph = resolve_tree(source, &function_index(&device.describe_methods(None)))?;
    device
        .call(interpreter_module::encode_load(&graph))
        .map_err(|e| anyhow!("the behavior did not load: {e}"))?;
    Ok(())
}
