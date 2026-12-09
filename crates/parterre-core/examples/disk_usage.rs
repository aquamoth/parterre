//! What deleting each folder would free, measured as a worktree is but with nothing nested
//! left out (not its `.git` folder either), and how long that takes (#160):
//! `cargo run --release -p parterre-core --example disk_usage -- <folder>...`.
//! Beside it, every file's length summed by one thread with no links looked at, for
//! comparison.

use std::path::{Path, PathBuf};
use std::time::Instant;

use parterre_core::disk_usage::{self, Target};
use parterre_util::Cancel;

fn main() {
    for folder in std::env::args_os().skip(1).map(PathBuf::from) {
        let start = Instant::now();
        let freed = disk_usage::measure(&Target::Worktree(folder.clone()), &[], &Cancel::new());
        let took = start.elapsed();
        let start = Instant::now();
        let (lengths, files) = lengths(&folder);
        let plain = start.elapsed();
        match freed {
            Ok(bytes) => println!(
                "{}: frees {} in {took:.2?}; {files} files of {} in {plain:.2?}",
                folder.display(),
                disk_usage::size_text(bytes),
                disk_usage::size_text(lengths),
            ),
            Err(e) => println!("{}: {e}", folder.display()),
        }
    }
}

/// Every file's length, links not followed, and how many files.
fn lengths(dir: &Path) -> (u64, u64) {
    let (mut bytes, mut files) = (0, 0);
    let mut folders = vec![dir.to_owned()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                folders.push(entry.path());
            } else if let Ok(meta) = entry.metadata() {
                bytes += meta.len();
                files += 1;
            }
        }
    }
    (bytes, files)
}
