//! The emptier of a repository's trash, the program run again (#464).

use std::path::PathBuf;
use std::process::Command;

fn exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_parterre"))
}

/// `parterre --empty-trash <common dir>` deletes what git let go of, and returns.
#[test]
fn the_emptier_empties_the_trash_and_ends() {
    let dir = tempfile::tempdir().unwrap();
    let common = dir.path().join(".git");
    // Renamed as one git has let go of, as the emptier does before deleting it.
    let left = common.join("parterre-trash/gone-1-2.gone/deep/er");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join("file"), "x").unwrap();
    let status = Command::new(exe())
        .arg("--empty-trash")
        .arg(&common)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!common.join("parterre-trash").exists());
}
