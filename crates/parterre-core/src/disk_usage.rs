//! What a worktree takes on disk (#438).

use std::io;
use std::path::{Path, PathBuf};

use parterre_util::Cancel;

const KB: u64 = 1024;
const MB: u64 = KB * 1024;
const GB: u64 = MB * 1024;

/// The bytes of every file under `dir`, ignored ones too. Links count as themselves and are
/// never followed, and folders in `skip` (worktrees nested in this one) are left out, so that
/// nothing is counted twice. What can't be read inside is passed over; only `dir` itself fails.
/// Once `cancel` is cancelled it stops before the next folder, failing as `Interrupted`.
pub fn size_on_disk(dir: &Path, skip: &[PathBuf], cancel: &Cancel) -> io::Result<u64> {
    let root = dir.canonicalize()?;
    let skip: Vec<PathBuf> = skip
        .iter()
        .filter_map(|p| p.canonicalize().ok())
        .filter(|p| *p != root)
        .collect();
    let mut total = 0;
    let mut folders = vec![root];
    let mut first = true;
    while let Some(folder) = folders.pop() {
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if first => return Err(e),
            Err(_) => continue,
        };
        first = false;
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let path = entry.path();
                // Deleted worktrees on their way out, in the main worktree's `.git`: not its
                // size, and a walk in them would hold up their deletion (#465).
                let trash = entry.file_name() == crate::trash::FOLDER
                    && folder.file_name().is_some_and(|f| f == ".git");
                if !skip.contains(&path) && !trash {
                    folders.push(path);
                }
            } else if let Ok(meta) = entry.metadata() {
                // Not followed: a link's own size.
                total += meta.len();
            }
        }
    }
    Ok(total)
}

/// `532 bytes`, `12 KB`, `1.4 MB`, `2.0 GB`: at 1024, with one decimal above KB.
pub fn size_text(bytes: u64) -> String {
    let n = bytes as f64;
    // As shown: 1023.96 MB would read 1024.0 MB, so it is 1.0 GB.
    let kb = (n / KB as f64).round();
    let mb = (n / MB as f64 * 10.0).round() / 10.0;
    if bytes < KB {
        format!("{bytes} bytes")
    } else if kb < KB as f64 {
        format!("{kb:.0} KB")
    } else if mb < KB as f64 {
        format!("{mb:.1} MB")
    } else {
        format!("{:.1} GB", n / GB as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: usize) {
        std::fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn a_folder_counts_its_files_and_links_but_not_a_nested_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("a.txt"), 100);
        std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
        write(&root.join("sub/b.bin"), 2000);
        write(&root.join("sub/deeper/c"), 30);
        // Another worktree's folder, as far as the walk can tell.
        let skipped = root.join("worktrees/topic");
        std::fs::create_dir_all(&skipped).unwrap();
        write(&skipped.join("big"), 50_000);
        // The link is its own few bytes: the target's length, not the folder's files.
        #[cfg(unix)]
        let expected = {
            let target = root.join("sub");
            std::os::unix::fs::symlink(&target, root.join("link")).unwrap();
            2130 + target.as_os_str().len() as u64
        };
        #[cfg(not(unix))]
        let expected = 2130;
        let size = |dir: &Path, skip: &[PathBuf]| size_on_disk(dir, skip, &Cancel::new());
        assert_eq!(
            size(root, std::slice::from_ref(&skipped)).unwrap(),
            expected
        );
        assert_eq!(size(&skipped, &[root.to_owned()]).unwrap(), 50_000);
        // Not nested, nothing is left out.
        assert_eq!(size(root, &[]).unwrap(), expected + 50_000);
        assert!(size(&root.join("gone"), &[]).is_err());
    }

    /// Worktrees deleted, still being emptied from the main worktree's `.git`, aren't its size.
    #[test]
    fn the_trash_of_deleted_worktrees_is_not_counted() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("a"), 10);
        std::fs::create_dir_all(dir.path().join(".git/parterre-trash/wt.gone")).unwrap();
        write(&dir.path().join(".git/parterre-trash/wt.gone/big"), 50_000);
        write(&dir.path().join(".git/HEAD"), 5);
        assert_eq!(size_on_disk(dir.path(), &[], &Cancel::new()).unwrap(), 15);
    }

    #[test]
    fn a_cancelled_walk_stops() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("a"), 10);
        let cancel = Cancel::new();
        cancel.cancel();
        let e = size_on_disk(dir.path(), &[], &cancel).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn sizes_read_in_bytes_kb_mb_and_gb() {
        assert_eq!(size_text(0), "0 bytes");
        assert_eq!(size_text(1023), "1023 bytes");
        assert_eq!(size_text(1024), "1 KB");
        assert_eq!(size_text(12 * KB + 300), "12 KB");
        assert_eq!(size_text(MB - 1), "1.0 MB");
        assert_eq!(size_text(MB + MB / 2), "1.5 MB");
        assert_eq!(size_text(1400 * KB), "1.4 MB");
        assert_eq!(size_text(GB - KB), "1.0 GB");
        assert_eq!(size_text(GB * 3 / 2), "1.5 GB");
        assert_eq!(size_text(2048 * GB), "2048.0 GB");
    }
}
