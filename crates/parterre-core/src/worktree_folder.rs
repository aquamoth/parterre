use std::path::{Component, Path, PathBuf};

use crate::git::{Git, GitError};

/// As VS Code suggests it: `<parent>/<repo>.worktrees` from the main worktree, and from a
/// linked one its siblings' folder. Nothing is stored: it is worked out each time.
pub fn default_root(main: &Path, open: &Path) -> PathBuf {
    if !same_path_on_disk(main, open) {
        return open.parent().unwrap_or(open).to_owned();
    }
    let name = main
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repository".into());
    main.parent()
        .unwrap_or(main)
        .join(format!("{name}.worktrees"))
}

/// Path separators, and the characters Windows allows in no file name.
pub fn forbidden(c: char) -> bool {
    matches!(c, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*') || c.is_control()
}

/// A folder name for a branch: `feature/x` becomes `feature-x`.
pub fn folder_name(branch: &str) -> String {
    branch
        .trim()
        .chars()
        .map(|c| if forbidden(c) { '-' } else { c })
        .collect()
}

/// A branch name made from a commit's subject: its first four words, lower case, joined by `-`.
pub fn subject_slug(subject: &str) -> String {
    subject
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join("-")
}

/// Why a typed folder name can't be used, regardless of what's on disk.
pub fn name_error(name: &str) -> Option<&'static str> {
    let name = name.trim();
    if name.is_empty() {
        Some("Enter a folder name.")
    } else if name == "." || name == ".." {
        Some("Enter a folder name other than . or ..")
    } else if name.chars().any(forbidden) {
        Some("A folder name can't contain / \\ < > : \" | ? or *.")
    } else {
        None
    }
}

/// A folder git would refuse to add a worktree in: a file, a folder with something in it, or
/// the folder of a worktree git still knows (`registered`), even one that's gone.
pub fn taken(path: &Path, registered: &[PathBuf]) -> bool {
    registered.iter().any(|r| same_path_on_disk(r, path))
        || path.is_file()
        || path.read_dir().is_ok_and(|mut d| d.next().is_some())
}

/// `base`, or `base-1`, `base-2`… when that's taken in `root`.
pub fn free_name(root: &Path, base: &str, registered: &[PathBuf]) -> String {
    std::iter::once(base.to_owned())
        .chain((1..).map(|k| format!("{base}-{k}")))
        .find(|name| !taken(&root.join(name), registered))
        .expect("an unbounded search finds a free name")
}

/// As written, or once symlinks are resolved.
pub fn same_path_on_disk(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Deletes `folder`, what git left of a worktree it has let go of: on Windows git deletes no
/// file with a name Windows reserves, such as `NUL` (#449). The standard library deletes each
/// entry by handle, relative to its folder's, so such names go too, and a link inside is
/// deleted, not followed. Nothing is deleted when `folder` is a link itself, or holds one of
/// the worktrees git still has (`kept`).
pub(crate) fn remove_left_behind(folder: &Path, kept: &[&Path]) -> Result<(), NotRemoved> {
    let metadata = std::fs::symlink_metadata(folder).map_err(NotRemoved::Failed)?;
    // On Windows, a junction or mount point too; not a folder that is some other reparse
    // point, such as one OneDrive keeps online only.
    if metadata.file_type().is_symlink() {
        return Err(NotRemoved::Refused("It is a link.".into()));
    }
    if !metadata.is_dir() {
        return Err(NotRemoved::Refused("It is not a folder.".into()));
    }
    let canonical = std::fs::canonicalize(folder).map_err(NotRemoved::Failed)?;
    let holds = |k: &Path| {
        k.starts_with(folder) || std::fs::canonicalize(k).is_ok_and(|k| k.starts_with(&canonical))
    };
    if let Some(inside) = kept.iter().find(|k| holds(k)) {
        return Err(NotRemoved::Refused(format!(
            "It holds worktree {}, which git still has.",
            inside.display()
        )));
    }
    std::fs::remove_dir_all(folder).map_err(NotRemoved::Failed)
}

/// Why [`remove_left_behind`] left a folder.
#[derive(Debug)]
pub(crate) enum NotRemoved {
    /// Deleting it isn't safe: why, as a sentence for after "left behind: folder.".
    Refused(String),
    /// Deleting it failed, before or partway.
    Failed(std::io::Error),
}

/// A folder inside a repository's working tree, where git status there would list it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inside {
    pub top: PathBuf,
    /// What *Exclude it* adds to that repository's `info/exclude`: the folder's first component
    /// below `top`, as `/name/`.
    pub pattern: String,
}

/// The working tree `folder` would be inside, unless it's ignored there. Asked of the nearest
/// folder that exists, so it works before the folder does.
pub fn inside_repository(folder: &Path) -> Option<Inside> {
    let existing = folder.ancestors().find(|a| a.is_dir())?;
    let top = Git::new(existing)
        .query(&["rev-parse", "--show-toplevel"])
        .ok()
        .flatten()
        .map(PathBuf::from)?;
    let top = std::fs::canonicalize(&top).unwrap_or(top);
    let canonical = std::fs::canonicalize(existing).ok()?;
    let rest = folder.strip_prefix(existing).ok()?;
    let full = canonical.join(rest);
    let relative = full.strip_prefix(&top).ok()?;
    let mut parts = relative.components().filter_map(|c| match c {
        Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
        _ => None,
    });
    let first = parts.next()?;
    let relative = relative.to_string_lossy().replace('\\', "/");
    let ignored = Git::new(&top)
        .query(&["check-ignore", "-q", "--", &format!("{relative}/")])
        .ok()
        .flatten()
        .is_some();
    (!ignored).then(|| Inside {
        top,
        pattern: format!("/{first}/"),
    })
}

/// Adds the pattern to that repository's `info/exclude`, which every worktree of it shares.
pub fn exclude(inside: &Inside) -> Result<(), GitError> {
    let path = Git::new(&inside.top).run(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "info/exclude",
    ])?;
    let path = PathBuf::from(path.trim());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|source| GitError::Create {
            path: dir.to_owned(),
            source,
        })?;
    }
    let mut text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(source) => return Err(GitError::Read { path, source }),
    };
    if text.lines().any(|l| l.trim() == inside.pattern) {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&inside.pattern);
    text.push('\n');
    std::fs::write(&path, text).map_err(|source| GitError::Write { path, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_is_beside_the_main_worktree_or_a_sibling_of_a_linked_one() {
        let main = Path::new("/src/parterre");
        assert_eq!(
            default_root(main, main),
            Path::new("/src/parterre.worktrees")
        );
        assert_eq!(
            default_root(main, Path::new("/src/parterre.worktrees/fix")),
            Path::new("/src/parterre.worktrees")
        );
    }

    #[test]
    fn folder_names_replace_separators_and_what_windows_forbids() {
        assert_eq!(folder_name("feature/x"), "feature-x");
        assert_eq!(folder_name("a<b>c|d\"e"), "a-b-c-d-e");
        assert_eq!(folder_name(" topic "), "topic");
    }

    #[test]
    fn a_subject_becomes_its_first_four_words() {
        assert_eq!(subject_slug("Parse numbers"), "parse-numbers");
        assert_eq!(
            subject_slug("Fix a typo in the docs, again"),
            "fix-a-typo-in"
        );
        assert_eq!(subject_slug("…"), "");
    }

    #[test]
    fn empty_dot_and_separators_are_not_folder_names() {
        assert!(name_error("").is_some());
        assert!(name_error("  ").is_some());
        assert!(name_error(".").is_some());
        assert!(name_error("..").is_some());
        assert!(name_error("a/b").is_some());
        assert!(name_error("a:b").is_some());
        assert_eq!(name_error("fix-typo"), None);
    }

    #[test]
    fn a_taken_folder_gets_a_number() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(free_name(root, "fix", &[]), "fix");
        // An empty folder is free; git adds a worktree there.
        std::fs::create_dir(root.join("fix")).unwrap();
        assert_eq!(free_name(root, "fix", &[]), "fix");
        std::fs::write(root.join("fix/notes.txt"), "x").unwrap();
        assert_eq!(free_name(root, "fix", &[]), "fix-1");
        std::fs::write(root.join("fix-1"), "a file").unwrap();
        // A registered worktree whose folder is gone still takes its name.
        let gone = root.join("fix-2");
        assert_eq!(free_name(root, "fix", &[gone]), "fix-3");
    }

    #[test]
    fn a_folder_left_behind_is_deleted_with_all_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        std::fs::create_dir_all(left.join("deep/er")).unwrap();
        std::fs::write(left.join("deep/er/file"), "x").unwrap();
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        remove_left_behind(&left, &[dir.path(), &other]).unwrap();
        assert!(!left.exists());
        assert!(other.exists(), "beside it, kept");
    }

    #[test]
    fn a_folder_holding_a_worktree_git_still_has_is_kept_whole() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let nested = left.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(left.join("file"), "x").unwrap();
        assert!(remove_left_behind(&left, &[&nested]).is_err());
        // Named by a way that only resolving it shows, it is still found.
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let roundabout = other.join("..").join("left").join("nested");
        assert!(!roundabout.starts_with(&left));
        assert!(remove_left_behind(&left, &[&roundabout]).is_err());
        assert!(remove_left_behind(&left, &[&left]).is_err());
        assert!(left.join("file").exists() && nested.exists());
    }

    #[test]
    fn a_file_where_the_folder_was_is_not_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("left");
        std::fs::write(&file, "x").unwrap();
        match remove_left_behind(&file, &[]) {
            Err(NotRemoved::Refused(why)) => assert_eq!(why, "It is not a folder."),
            other => panic!("{other:?}"),
        }
        assert!(file.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("file"), "x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        match remove_left_behind(&link, &[]) {
            Err(NotRemoved::Refused(why)) => assert_eq!(why, "It is a link."),
            other => panic!("{other:?}"),
        }
        assert!(link.exists());
        let left = dir.path().join("left");
        std::fs::create_dir(&left).unwrap();
        std::os::unix::fs::symlink(&target, left.join("inside")).unwrap();
        remove_left_behind(&left, &[]).unwrap();
        assert!(!left.exists());
        assert!(
            target.join("file").exists(),
            "the link went, not what it points to"
        );
    }
}
