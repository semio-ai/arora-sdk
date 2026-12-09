//! Behavior trees generated as Rust by this crate's build script, as a device
//! crate generates its behavior, and tested against the tree interpreter.

#[allow(dead_code, unused_imports)]
pub mod shared {
    include!("shared.rs");
}

/// The test trees, generated.
pub mod generated {
    arora_behavior_tree::include_behavior!("mixed");
    arora_behavior_tree::include_behavior!("halts");
    arora_behavior_tree::include_behavior!("robot");
    arora_behavior_tree::include_behavior!("robot40");
}

#[cfg(test)]
mod tests;
