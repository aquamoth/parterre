//! Deleting a worktree's folder by moving it aside first (#464). On one volume a rename takes
//! a moment however many files there are, where deleting them takes about 140 µs each on
//! Windows with Defender on (#457, #463): the files go afterwards, in the background, from
//! `parterre-trash` in the repository's common git dir. What a quit or a crash leaves there
//! goes the next time the repository is opened. A folder whose worktree git still has, moved
//! but not yet let go of, is never deleted: it may go back.
//!
//! The app empties it in a process of its own, which goes on when the window is closed: the
//! worktree was deleted, so its files go (#464).

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// The folder in the common git dir that moved worktrees wait in.
const FOLDER: &str = "parterre-trash";

/// What a folder in it git has let go of is renamed to end with, as it is deleted.
const GONE: &str = ".gone";

/// Beside it, locked by whoever is emptying it: one at a time.
const LOCK: &str = "parterre-trash.lock";

/// Threads deleting one tree: more add nothing once Defender is the limit (#457).
const THREADS: usize = 16;

/// The program that empties a trash when run as `<program> --empty-trash <common dir>`.
static EMPTIER: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Where `common_dir`'s moved worktrees wait to be deleted.
pub fn folder(common_dir: &Path) -> PathBuf {
    common_dir.join(FOLDER)
}

/// The administrative folder of the worktree in `folder`, as its `.git` file names it:
/// `<common>/worktrees/<id>`. `None` when it has none.
pub(crate) fn admin_of(folder: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(folder.join(".git")).ok()?;
    let gitdir = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    Some(folder.join(gitdir))
}

/// Whether git has let go of the worktree moved to `moved`: its `.git` file names an
/// administrative folder known to be gone. Anything else, no `.git`, one that is no worktree's
/// or can't be read, keeps it: it may yet go back.
fn let_go(moved: &Path, common_dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(moved.join(".git")) else {
        return false;
    };
    let id = text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("gitdir:"))
        .and_then(|gitdir| Some(Path::new(gitdir.trim()).file_name()?.to_owned()));
    id.is_some_and(|id| {
        matches!(
            common_dir.join("worktrees").join(id).try_exists(),
            Ok(false)
        )
    })
}

/// The trash, unless it is a link, whose target isn't the repository's to empty.
fn own_folder(common_dir: &Path) -> Option<PathBuf> {
    let trash = folder(common_dir);
    let meta = std::fs::symlink_metadata(&trash).ok()?;
    (meta.is_dir() && !meta.file_type().is_symlink()).then_some(trash)
}

/// Moves `path` into the trash of `common_dir`, under a name of its own: where it went.
/// Fails, leaving it where it was, when another volume or a program holding something in it
/// stands in the way.
pub(crate) fn move_aside(path: &Path, common_dir: &Path) -> io::Result<PathBuf> {
    made(common_dir)?;
    let trash = folder(common_dir);
    // Its first 64 characters: a name any longer may leave no room for `.gone`, whatever
    // the folder's (#465).
    let name: String = path
        .file_name()
        .map(|n| n.to_string_lossy().chars().take(64).collect())
        .unwrap_or_default();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let to = trash.join(format!("{name}-{}-{nanos}", std::process::id()));
    let moved = rename_into(path, &to, common_dir);
    if moved.is_err() {
        // Made for nothing: a trash left empty would start an emptier at every open.
        let _ = std::fs::remove_dir(&trash);
    }
    moved.map(|()| to)
}

fn rename_into(path: &Path, to: &Path, common_dir: &Path) -> io::Result<()> {
    match std::fs::rename(path, to) {
        // The trash was emptied, and deleted, just then.
        Err(e) if e.kind() == io::ErrorKind::NotFound && path.exists() => {
            made(common_dir)?;
            std::fs::rename(path, to)
        }
        other => other,
    }
}

/// Makes `common_dir`'s trash, unless it is a link: again when an emptier deleted it, empty,
/// just as it was made.
fn made(common_dir: &Path) -> io::Result<()> {
    let trash = folder(common_dir);
    for _ in 0..3 {
        std::fs::create_dir_all(&trash)?;
        match std::fs::symlink_metadata(&trash) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => return Ok(()),
            Ok(_) => return Err(io::Error::other("the trash is a link")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("the trash was deleted as it was made"))
}

/// Puts back what [`move_aside`] moved, when git would not let go of it after all.
pub(crate) fn put_back(moved: &Path, path: &Path) -> io::Result<()> {
    std::fs::rename(moved, path)
}

/// Has [`empty_in_background`] run `program --empty-trash <common dir>`, a process that
/// outlives the one that started it, which hands the argument to [`empty_now`]. Without it, a
/// thread empties the trash, and stops with the process.
pub fn empty_with(program: PathBuf) {
    *EMPTIER.lock().unwrap_or_else(|e| e.into_inner()) = Some(program);
}

/// Empties `common_dir`'s trash in the background: in a process of its own when
/// [`empty_with`] named the program, else on a thread.
pub fn empty_in_background(common_dir: &Path) {
    if common_dir.as_os_str().is_empty() || own_folder(common_dir).is_none() {
        return;
    }
    let program = EMPTIER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(program) = program
        && start(&program, common_dir).is_ok()
    {
        return;
    }
    let common_dir = common_dir.to_owned();
    std::thread::spawn(move || empty_now(&common_dir));
}

/// Starts the emptier, apart from this process: not in its console, its process group or,
/// where it may leave it, its Windows job, all of which end with it.
fn start(program: &Path, common_dir: &Path) -> io::Result<()> {
    let command = || {
        let mut cmd = Command::new(program);
        // Not in parterre's current folder, which may be a worktree it deletes next.
        cmd.arg("--empty-trash")
            .arg(common_dir)
            .current_dir(common_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd
    };
    #[cfg(windows)]
    let child = {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let detached = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        std_handles_kept();
        // A job that allows no breakaway refuses the flag: then it stays in it.
        command()
            .creation_flags(detached | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
            .or_else(|_| command().creation_flags(detached).spawn())?
    };
    #[cfg(not(windows))]
    let child = command().spawn()?;
    // Reaped when it ends, if this process is still there to.
    let mut child = child;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Keeps this process's standard handles from the programs it starts: Windows hands a child
/// every handle that may be inherited, and a pipe parterre's output goes to, a script's say,
/// would stay open until the emptier ends, and the script wait for it. Each child that is
/// to have one is handed a copy of its own.
#[cfg(windows)]
#[allow(unsafe_code)]
fn std_handles_kept() {
    type Handle = *mut std::ffi::c_void;
    const STD_INPUT_HANDLE: u32 = -10i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const HANDLE_FLAG_INHERIT: u32 = 0x1;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> Handle;
        fn SetHandleInformation(handle: Handle, mask: u32, flags: u32) -> i32;
    }
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: plain values in; a handle that is none or invalid fails harmlessly.
        unsafe {
            let handle = GetStdHandle(which);
            if !handle.is_null() && handle as isize != -1 {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// Empties `common_dir`'s trash, and returns once it is empty, or holds only what can't be
/// deleted now or git still has; at once when another is at it. Nothing is said of what can't
/// be deleted: it is tried again next time.
pub fn empty_now(common_dir: &Path) {
    let Some(mut lock) = claim(common_dir) else {
        return;
    };
    // What couldn't be deleted is left for next time, not tried again and again.
    let mut stuck = Vec::new();
    let fresh = |stuck: &mut Vec<PathBuf>, claimed: bool| -> Vec<PathBuf> {
        let found = deletable_into(common_dir, claimed, stuck);
        found.into_iter().filter(|p| !stuck.contains(p)).collect()
    };
    loop {
        let found = fresh(&mut stuck, true);
        if !found.is_empty() {
            stuck.extend(empty(common_dir, found));
            continue;
        }
        // Let go, unless something came in just then: its emptier found this one at it. A trash
        // left empty goes, so that opening the repository starts no emptier.
        if let Some(trash) = own_folder(common_dir) {
            let _ = std::fs::remove_dir(trash);
        }
        // Unlocked first: a program this process starts has a copy of every file it has open
        // until it runs, and a lock only closed would be held by it a moment longer.
        let _ = lock.unlock();
        drop(lock);
        // Only looked at: renaming is for whoever holds the lock.
        if fresh(&mut stuck, false).is_empty() {
            return;
        }
        match claim(common_dir) {
            Some(again) => lock = again,
            None => return,
        }
    }
}

/// The lock on `common_dir`'s trash, unless another thread or process holds it.
fn claim(common_dir: &Path) -> Option<File> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(common_dir.join(LOCK))
        .ok()?;
    lock.try_lock().ok()?;
    Some(lock)
}

/// What in `common_dir`'s trash git has let go of, each renamed `….gone` first when the lock
/// is `claimed`, so that what a quit or a crash leaves halfway, its `.git` gone with the rest,
/// still goes. Windows: by the `\\?\` form of its paths, the only one that names a file called
/// `NUL` or `CON` and not the device (#449).
#[cfg(test)]
fn deletable(common_dir: &Path, claimed: bool) -> Vec<PathBuf> {
    deletable_into(common_dir, claimed, &mut Vec::new())
}

/// [`deletable`], with what couldn't be renamed added to `refused`: left for next time, not
/// found again and again.
fn deletable_into(common_dir: &Path, claimed: bool, refused: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let Some(trash) = own_folder(common_dir).and_then(|t| std::fs::canonicalize(t).ok()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&trash) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(GONE) {
                return Some(path);
            }
            if !let_go(&path, common_dir) {
                return None;
            }
            if !claimed {
                return Some(path);
            }
            let gone = trash.join(format!("{name}{GONE}"));
            if std::fs::rename(&path, &gone).is_err() {
                refused.push(path);
                return None;
            }
            Some(gone)
        })
        .collect()
}

/// Deletes `found` in `common_dir`'s trash, then the trash itself once empty: what of it is
/// left.
fn empty(common_dir: &Path, found: Vec<PathBuf>) -> Vec<PathBuf> {
    for path in &found {
        delete_tree(path);
        // A folder without write permission keeps what's in it: `rm -rf`'s too, which a
        // read-only module cache, Go's say, needs. Its owner may write it. On Windows, a
        // read-only file on a drive that can't delete one as it is: FAT's, exFAT's, a share's.
        if std::fs::symlink_metadata(path).is_ok() {
            writable(path);
            let _ = std::fs::remove_dir_all(path);
        }
    }
    let _ = std::fs::remove_dir(folder(common_dir));
    found
        .into_iter()
        .filter(|p| std::fs::symlink_metadata(p).is_ok())
        .collect()
}

/// Deletes `root` and everything in it, never following a link or a junction: one is deleted
/// itself. [`THREADS`] threads take the folders `root` holds, each deleted whole by the
/// standard library, which opens each folder by the one it is in and refuses a link put in its
/// place meanwhile, as a program still at work in the folder may (a package manager's say). A
/// walk by paths would delete what the link points to. The rest it deletes with `root`, a
/// read-only file on Windows without changing it: a file's permissions are never changed, as a
/// hard link elsewhere has them too. What can't be deleted is left.
pub(crate) fn delete_tree(root: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        // A link to a folder, and a junction, are folders to Windows.
        let _ = std::fs::remove_file(root).or_else(|_| std::fs::remove_dir(root));
        return;
    }
    let held: Vec<PathBuf> = std::fs::read_dir(root)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    let held: Vec<PathBuf> = held
        .into_iter()
        .filter(|path| std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.is_symlink()))
        .collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..THREADS.min(held.len()) {
            s.spawn(|| {
                while let Some(path) = held.get(next.fetch_add(1, Ordering::Relaxed)) {
                    // A link put here since is deleted itself.
                    let _ = std::fs::remove_dir_all(path);
                }
            });
        }
    });
    let _ = std::fs::remove_dir_all(root);
}

/// Gives the owner of every folder in `root` the right to write it, and to look into it. Each
/// is opened through the one it is in, and refused when a link was put in its place meanwhile:
/// a folder elsewhere is never changed.
#[cfg(unix)]
fn writable(root: &Path) {
    use rustix::fs::{CWD, Mode, OFlags};
    let (Some(parent), Some(name)) = (root.parent(), root.file_name()) else {
        return;
    };
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    if let Ok(parent) = rustix::fs::openat(CWD, parent, flags, Mode::empty()) {
        writable_at(&parent, name);
    }
}

/// [`writable`] for the folder `name` in the one open as `parent`, then each folder in it.
#[cfg(unix)]
fn writable_at<P: rustix::path::Arg + Copy>(parent: &std::os::fd::OwnedFd, name: P) {
    use rustix::fs::{FileType, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let folder = match rustix::fs::openat(parent, name, flags, Mode::empty()) {
        Ok(folder) => folder,
        // Not even its owner may read it: let in first.
        Err(rustix::io::Errno::ACCESS) => {
            let_owner_in(parent, name);
            match rustix::fs::openat(parent, name, flags, Mode::empty()) {
                Ok(folder) => folder,
                Err(_) => return,
            }
        }
        Err(_) => return,
    };
    if let Ok(stat) = rustix::fs::fstat(&folder) {
        let mode = Mode::from_raw_mode(stat.st_mode as rustix::fs::RawMode) | Mode::RWXU;
        let _ = rustix::fs::fchmod(&folder, mode);
    }
    let Ok(entries) = rustix::fs::Dir::read_from(&folder) else {
        return;
    };
    let folders: Vec<std::ffi::CString> = entries
        .flatten()
        .filter(|e| matches!(e.file_type(), FileType::Directory | FileType::Unknown))
        .map(|e| e.file_name().to_owned())
        .filter(|name| name.as_bytes() != b"." && name.as_bytes() != b"..")
        .collect();
    for name in folders {
        writable_at(&folder, name.as_c_str());
    }
}

/// Gives the owner of folder `name` in `parent`, which it may not open, the right to: on Linux
/// through a handle on that very folder, which opening a link refuses; elsewhere by a change
/// that leaves a link put in its place as it is.
#[cfg(unix)]
fn let_owner_in<P: rustix::path::Arg + Copy>(parent: &std::os::fd::OwnedFd, name: P) {
    use rustix::fs::Mode;
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::OFlags;
        let only_the_folder = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let Ok(folder) = rustix::fs::openat(parent, name, only_the_folder, Mode::empty()) else {
            return;
        };
        let Ok(stat) = rustix::fs::fstat(&folder) else {
            return;
        };
        let mode = Mode::from_raw_mode(stat.st_mode as rustix::fs::RawMode) | Mode::RWXU;
        let itself = format!("/proc/self/fd/{}", std::os::fd::AsRawFd::as_raw_fd(&folder));
        let _ = rustix::fs::chmod(itself.as_str(), mode);
    }
    #[cfg(not(target_os = "linux"))]
    {
        use rustix::fs::{AtFlags, FileType};
        let Ok(stat) = rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) else {
            return;
        };
        if FileType::from_raw_mode(stat.st_mode as rustix::fs::RawMode) != FileType::Directory {
            return;
        }
        let mode = Mode::from_raw_mode(stat.st_mode as rustix::fs::RawMode) | Mode::RWXU;
        let _ = rustix::fs::chmodat(parent, name, mode, AtFlags::SYMLINK_NOFOLLOW);
    }
}

/// Clears the read-only flag of every folder in `root`, and of every file in it no hard link
/// elsewhere shares the flag with: the standard library deletes one as it is where the drive
/// can, not on FAT or exFAT, or a network share. Each through the handle it is looked at by,
/// not to be led by a link swapped in. One met elsewhere is left.
#[cfg(windows)]
#[allow(unsafe_code)]
fn writable(root: &Path) {
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    #[repr(C)]
    struct FileInformation {
        attributes: u32,
        times: [u32; 6],
        volume: u32,
        size: [u32; 2],
        links: u32,
        index: [u32; 2],
    }
    #[repr(C)]
    struct BasicInformation {
        times: [i64; 4],
        attributes: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            file: *mut std::ffi::c_void,
            information: *mut FileInformation,
        ) -> i32;
        fn SetFileInformationByHandle(
            file: *mut std::ffi::c_void,
            class: u32,
            information: *const BasicInformation,
            size: u32,
        ) -> i32;
    }
    const FILE_BASIC_INFO: u32 = 0;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    // Whether `path` is a folder to look into, and no link: a reparse point's own flag is
    // cleared, as it is deleted itself.
    let clear = |path: &Path, folder: bool| -> bool {
        let Ok(file) = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        else {
            return false;
        };
        // SAFETY: plain data, for which all zeroes is valid, written by the call.
        let mut information: FileInformation = unsafe { std::mem::zeroed() };
        // SAFETY: `file` is open; `information` is the size the call writes.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
            return false;
        }
        let attributes = information.attributes;
        if attributes & FILE_ATTRIBUTE_READONLY != 0 && (folder || information.links == 1) {
            // Times of 0 are left as they are, and so are attributes of 0: none left is
            // `FILE_ATTRIBUTE_NORMAL`.
            let rest = attributes & !FILE_ATTRIBUTE_READONLY;
            let basic = BasicInformation {
                times: [0; 4],
                attributes: if rest == 0 {
                    FILE_ATTRIBUTE_NORMAL
                } else {
                    rest
                },
            };
            // SAFETY: `file` is open for writing attributes; `basic` is the size it says.
            unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FILE_BASIC_INFO,
                    &basic,
                    size_of::<BasicInformation>() as u32,
                )
            };
        }
        folder && attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
    };
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        if !clear(&folder, true) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            // A link's own flag, as it is deleted itself; not looked into.
            if kind.is_symlink() {
                clear(&entry.path(), false);
            } else if kind.is_dir() {
                folders.push(entry.path());
            } else {
                clear(&entry.path(), false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder swapped for a link while the tree is deleted, as a package manager still at
    /// work in a worktree moved aside may, gets the link deleted and not what it points to.
    #[cfg(unix)]
    #[test]
    fn a_folder_swapped_for_a_link_meanwhile_keeps_what_it_points_to() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        for round in 0..20 {
            let canary = outside.join(format!("canary{round}"));
            std::fs::write(&canary, "keep").unwrap();
            let root = dir.path().join(format!("tree{round}"));
            let packages = root.join("node_modules");
            for i in 0..200 {
                std::fs::create_dir_all(packages.join(format!("p{i}/lib"))).unwrap();
                std::fs::write(packages.join(format!("p{i}/lib/index.js")), "x").unwrap();
            }
            let done = std::sync::atomic::AtomicBool::new(false);
            std::thread::scope(|s| {
                s.spawn(|| {
                    let mut i = 0;
                    while !done.load(Ordering::Relaxed) {
                        let package = packages.join(format!("p{}", i % 200));
                        let aside = packages.join(format!("aside{i}"));
                        if std::fs::rename(&package, &aside).is_ok() {
                            let _ = std::os::unix::fs::symlink(&outside, &package);
                        }
                        i += 1;
                    }
                });
                delete_tree(&root);
                done.store(true, Ordering::Relaxed);
            });
            assert!(canary.exists(), "round {round}: the link was followed");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// What a folder without write permission holds goes too, as with `rm -rf`.
    #[cfg(unix)]
    #[test]
    fn a_read_only_folder_is_emptied() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join(".git");
        let module = folder(&common).join("wt.gone/vendor/mod");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(module.join("go.mod"), "module x").unwrap();
        std::fs::set_permissions(&module, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Not even readable by its owner.
        let locked = folder(&common).join("wt.gone/locked");
        std::fs::create_dir_all(locked.join("inner")).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(empty(&common, deletable(&common, true)).is_empty());
        assert!(!folder(&common).exists());
    }

    /// A file linked to one elsewhere goes, in a folder that had to be made writable first,
    /// without the other's permissions changed: a hard link's are its inode's.
    #[cfg(unix)]
    #[test]
    fn a_hard_linked_file_keeps_the_other_names_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join(".git");
        let outside = dir.path().join("cache");
        std::fs::write(&outside, "shared").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o444)).unwrap();
        let entry = folder(&common).join("wt.gone");
        std::fs::create_dir_all(entry.join("sub")).unwrap();
        std::fs::hard_link(&outside, entry.join("linked")).unwrap();
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert!(empty(&common, deletable(&common, true)).is_empty());
        let mode = std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444);
    }

    /// A worktree's folder name as long as a file name may be is moved aside, and its entry
    /// still goes: named short enough to be renamed `….gone`.
    #[test]
    fn a_long_folder_name_is_emptied_too() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join(".git");
        std::fs::create_dir(&common).unwrap();
        let long = dir.path().join("\u{6728}".repeat(80));
        std::fs::create_dir(&long).unwrap();
        // Its worktree, which git let go of.
        let gitdir = format!("gitdir: {}\n", common.join("worktrees").join("w").display());
        std::fs::write(long.join(".git"), gitdir).unwrap();
        move_aside(&long, &common).unwrap();
        empty_now(&common);
        assert!(!folder(&common).exists());
    }

    /// Windows: read-only flags are cleared, for a network share's sake, of folders and of files
    /// with no other name: a hard link's flag is the other name's too, and stays.
    #[cfg(windows)]
    #[test]
    fn only_a_file_without_another_name_is_made_writable() {
        let dir = tempfile::tempdir().unwrap();
        let read_only = |p: &Path| {
            let mut permissions = std::fs::metadata(p).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(p, permissions).unwrap();
        };
        let outside = dir.path().join("cache");
        std::fs::write(&outside, "shared").unwrap();
        read_only(&outside);
        let root = dir.path().join("wt.gone");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub").join("own"), "own").unwrap();
        std::fs::hard_link(&outside, root.join("linked")).unwrap();
        // Read-only and nothing else, as a share may have it.
        let own = root.join("sub").join("own");
        let status = std::process::Command::new("attrib")
            .args(["-a", "+r"])
            .arg(&own)
            .status()
            .unwrap();
        assert!(status.success());
        read_only(&root.join("sub"));
        writable(&root);
        let is_read_only = |p: &Path| std::fs::metadata(p).unwrap().permissions().readonly();
        assert!(!is_read_only(&root.join("sub")) && !is_read_only(&root.join("sub").join("own")));
        assert!(is_read_only(&outside) && is_read_only(&root.join("linked")));
    }

    /// A link in the folders made writable is left as it is, and what it points to too.
    #[cfg(unix)]
    #[test]
    fn making_folders_writable_follows_no_link() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o555)).unwrap();
        let root = dir.path().join("wt.gone");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::set_permissions(root.join("sub"), std::fs::Permissions::from_mode(0o500)).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        writable(&root);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root.join("sub")), 0o700);
        assert_eq!(mode(&outside), 0o555, "not through the link");
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// One git let go of that can't be renamed, in a trash this user may not write, is left
    /// for next time: the emptier ends.
    #[cfg(unix)]
    #[test]
    fn an_entry_that_cant_be_renamed_ends_the_emptier() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join(".git");
        std::fs::create_dir_all(common.join("worktrees")).unwrap();
        let entry = folder(&common).join("wt-1-2");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join(".git"), "gitdir: ../.git/worktrees/wt\n").unwrap();
        let trash = folder(&common);
        std::fs::set_permissions(&trash, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(trash.join("probe"), "").is_ok() {
            return; // Root writes anyway: nothing to refuse.
        }
        let (send, ended) = std::sync::mpsc::channel();
        let at = common.clone();
        std::thread::spawn(move || {
            empty_now(&at);
            let _ = send.send(());
        });
        let result = ended.recv_timeout(std::time::Duration::from_secs(10));
        std::fs::set_permissions(&trash, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_ok(), "the emptier ended");
        assert!(entry.exists());
    }

    #[test]
    fn a_tree_is_deleted_whole() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("wt");
        for p in 0..20 {
            let d = root.join(format!("node_modules/p{p}/lib"));
            std::fs::create_dir_all(&d).unwrap();
            for f in 0..10 {
                std::fs::write(d.join(format!("f{f}.js")), "x").unwrap();
            }
        }
        let read_only = root.join("node_modules/p0/lib/f0.js");
        let mut permissions = std::fs::metadata(&read_only).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&read_only, permissions).unwrap();
        delete_tree(&root);
        assert!(!root.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_deleted_and_not_what_it_points_to() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), "x").unwrap();
        let root = dir.path().join("wt");
        std::fs::create_dir(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        delete_tree(&root);
        assert!(!root.exists());
        assert!(outside.join("kept").exists());
    }

    #[test]
    fn moved_aside_then_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join(".git");
        std::fs::create_dir(&common).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(wt.join("a/b")).unwrap();
        std::fs::write(wt.join("a/b/c"), "x").unwrap();
        // A worktree git has let go of: its administrative folder is gone.
        std::fs::write(wt.join(".git"), "gitdir: ../.git/worktrees/wt\n").unwrap();
        let moved = move_aside(&wt, &common).unwrap();
        assert!(!wt.exists() && moved.join("a/b/c").exists());
        assert!(moved.starts_with(folder(&common)));
        assert!(empty(&common, deletable(&common, true)).is_empty());
        assert!(!folder(&common).exists());
    }

    /// A move that fails leaves no trash behind, which would start an emptier at every open.
    #[test]
    fn a_failed_move_leaves_no_trash() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join(".git");
        std::fs::create_dir(&common).unwrap();
        assert!(move_aside(&dir.path().join("gone"), &common).is_err());
        assert!(!folder(&common).exists());
    }

    /// A tree deeper than the longest path the system takes goes too: the standard library
    /// deletes it folder by folder where whole paths can't name it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn a_tree_too_deep_to_name_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join(".git");
        let entry = folder(&common).join("deep.gone");
        let name = "d".repeat(200);
        // Past the longest path the system takes, 1024 bytes on macOS and 4096 on Linux, when
        // the halves are joined, but not each on its own.
        let levels = if cfg!(target_os = "macos") { 4 } else { 12 };
        let half: PathBuf = std::iter::repeat_n(name.as_str(), levels).collect();
        // Each half is made where its whole path is short enough, then moved below the other.
        std::fs::create_dir_all(entry.join(&half)).unwrap();
        let top = dir.path().join("top");
        std::fs::create_dir_all(top.join(&half)).unwrap();
        std::fs::write(top.join(&half).join("file"), "deep").unwrap();
        std::fs::rename(&top, entry.join(&half).join("top")).unwrap();
        assert!(empty(&common, deletable(&common, true)).is_empty());
        assert!(!folder(&common).exists());
    }

    /// A worktree moved aside that git still has may go back, so it stays; once git lets go
    /// of it, it goes. That goes for what a quit or a crash left too.
    #[test]
    fn only_what_git_let_go_of_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join(".git");
        let admin = common.join("worktrees").join("wt");
        std::fs::create_dir_all(&admin).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        // Relative, as `worktree.useRelativePaths` writes it: the id is all that's read.
        std::fs::write(wt.join(".git"), "gitdir: ../.git/worktrees/wt\n").unwrap();
        assert_eq!(admin_of(&wt), Some(wt.join("../.git/worktrees/wt")));
        let moved = move_aside(&wt, &common).unwrap();
        // Neither is known to be let go of: no `.git`, one that is a folder, one that names no
        // administrative folder.
        let trash = folder(&common);
        std::fs::create_dir_all(trash.join("no .git")).unwrap();
        std::fs::create_dir_all(trash.join("a repository/.git")).unwrap();
        std::fs::create_dir(trash.join("malformed")).unwrap();
        std::fs::write(trash.join("malformed/.git"), "not a gitdir line").unwrap();
        // One a quit left halfway, renamed as it was being deleted.
        std::fs::create_dir_all(trash.join("half.gone/sub")).unwrap();
        assert_eq!(
            deletable(&common, true).len(),
            1,
            "only the half-deleted one"
        );
        empty(&common, deletable(&common, true));
        assert!(moved.exists() && !trash.join("half.gone").exists());
        std::fs::remove_dir(&admin).unwrap();
        // Looked at without the lock, it is found and left as it is.
        let found = deletable(&common, false);
        let names: Vec<_> = found.iter().map(|p| p.file_name()).collect();
        assert_eq!(names, [moved.file_name()]);
        assert!(moved.exists());
        empty(&common, deletable(&common, true));
        assert!(!moved.exists());
        let left: Vec<_> = std::fs::read_dir(&trash)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left.len(), 3, "{left:?}");
    }

    /// A trash that is a link is never emptied, nor moved into: what it points to isn't the
    /// repository's.
    #[cfg(unix)]
    #[test]
    fn a_trash_that_is_a_link_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join(".git");
        std::fs::create_dir(&common).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("kept.gone")).unwrap();
        std::fs::write(elsewhere.join("kept.gone/file"), "x").unwrap();
        std::os::unix::fs::symlink(&elsewhere, folder(&common)).unwrap();
        assert!(deletable(&common, true).is_empty());
        empty_now(&common);
        assert!(elsewhere.join("kept.gone/file").exists());
        let wt = dir.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        assert!(move_aside(&wt, &common).is_err() && wt.exists());
    }
}
