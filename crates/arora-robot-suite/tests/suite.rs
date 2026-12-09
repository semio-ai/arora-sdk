//! The robot suite, run through Arora.

use std::path::{Path, PathBuf};

use arora_robot_suite::{run, Arora};

fn check(root: &Path) {
    let report = run(root, &Arora).unwrap_or_else(|error| panic!("{}: {error:#}", root.display()));
    assert!(report.ok(), "{}: {report}", root.display());
    println!("{}: {report}", root.display());
}

/// The synthetic fixtures beside this crate, written by hand.
#[test]
fn synthetic() {
    check(&Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures"));
}

/// The fixtures root at `ARORA_ROBOT_FIXTURES`: a checkout of the private
/// fixtures repository.
#[test]
#[ignore = "needs ARORA_ROBOT_FIXTURES, a checkout of the fixtures repository"]
fn fixtures_repository() {
    let root = std::env::var_os("ARORA_ROBOT_FIXTURES")
        .map(PathBuf::from)
        .expect("ARORA_ROBOT_FIXTURES names a fixtures root");
    check(&root);
}
