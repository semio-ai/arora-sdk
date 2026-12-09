//! `pending.json`: the cases Arora does not pass yet.

use std::path::Path;

use anyhow::{ensure, Context, Result};
use serde::Deserialize;

use crate::fixture::{check_format, read_json, Level};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    format: u32,
    pending: Vec<Entry>,
}

/// Cases Arora does not pass yet, and why.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Entry {
    /// A robot's cases: all of them (`<robot>`), a level's
    /// (`<robot>/<level>`) or one (`<robot>/<level>/<case>`).
    pub(crate) cases: String,
    /// What Arora lacks to pass them.
    pub(crate) reason: String,
}

impl Entry {
    /// Whether the entry lists the case or robot `id`.
    pub(crate) fn covers(&self, id: &str) -> bool {
        id.strip_prefix(self.cases.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    }
}

/// The entries of `root/pending.json`; none when there is no such file.
///
/// Each entry is `<robot>`, `<robot>/<level>` or `<robot>/<level>/<case>`,
/// gives a reason, and is listed once; no entry covers another.
pub(crate) fn load(root: &Path) -> Result<Vec<Entry>> {
    let path = root.join("pending.json");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file: File = read_json(&path)?;
    check_format("pending.json", file.format)?;
    check(&file.pending).context("pending.json")?;
    Ok(file.pending)
}

fn check(entries: &[Entry]) -> Result<()> {
    for (i, entry) in entries.iter().enumerate() {
        let parts: Vec<&str> = entry.cases.split('/').collect();
        ensure!(
            parts.len() <= 3 && parts.iter().all(|part| !part.is_empty()),
            "`{}` is not `<robot>`, `<robot>/<level>` or `<robot>/<level>/<case>`",
            entry.cases
        );
        if let Some(level) = parts.get(1) {
            ensure!(
                Level::parse(level).is_some(),
                "`{}` names no level",
                entry.cases
            );
        }
        ensure!(
            !entry.reason.trim().is_empty(),
            "`{}` gives no reason",
            entry.cases
        );
        for other in &entries[..i] {
            ensure!(
                !other.covers(&entry.cases) && !entry.covers(&other.cases),
                "`{}` and `{}` overlap",
                other.cases,
                entry.cases
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(cases: &str) -> Entry {
        Entry {
            cases: cases.into(),
            reason: "no rig loader".into(),
        }
    }

    #[test]
    fn an_entry_covers_its_robot_level_or_case() {
        assert!(entry("g1").covers("g1/rig/rest"));
        assert!(entry("g1/rig").covers("g1/rig/rest"));
        assert!(entry("g1/rig/rest").covers("g1/rig/rest"));
        assert!(!entry("g1").covers("g10/rig/rest"));
        assert!(!entry("g1/rig").covers("g1/rig-x/rest"));
        assert!(!entry("g1/rig/rest").covers("g1/rig/rest-arms"));
    }

    #[test]
    fn entries_name_a_level_give_a_reason_and_do_not_overlap() {
        assert!(check(&[entry("g1/rig"), entry("g1/limits/swing"), entry("ur5")]).is_ok());
        let error = |entries: &[Entry]| check(entries).unwrap_err().to_string();
        assert!(error(&[entry("g1/legs")]).contains("names no level"));
        assert!(error(&[entry("g1/rig/rest/more")]).contains("is not"));
        assert!(error(&[entry("g1"), entry("g1/rig")]).contains("overlap"));
        assert!(error(&[entry("g1/rig"), entry("g1/rig")]).contains("overlap"));
        let silent = Entry {
            cases: "g1".into(),
            reason: " ".into(),
        };
        assert!(error(&[silent]).contains("gives no reason"));
    }
}
