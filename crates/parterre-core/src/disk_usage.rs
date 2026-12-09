//! What deleting a worktree would free on disk (#160): reasonably true and quick to measure,
//! not exact. A file counts the space allocated to it, so many small ones count their blocks.
//! A file also linked from outside what is measured, such as pnpm's store, frees nothing and
//! counts nothing; one whose links are all inside counts once. Links are never followed. On
//! APFS a file counts only what it shares with no clone, as pnpm clones there.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

use parterre_util::Cancel;

use crate::Repo;

const KB: u64 = 1024;
const MB: u64 = KB * 1024;
const GB: u64 = MB * 1024;

/// Threads walking one tree: it waits on the file system, which answers several at once.
const THREADS: usize = 8;

/// What is measured, each on its own.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    /// What deleting the worktree in this folder would free: the folder and, for a linked
    /// worktree, its own folder in the git folder (its index, mostly).
    Worktree(PathBuf),
    /// The repository's git folder (its common dir), without its worktrees' own folders and
    /// the deleted worktrees in its trash (#465).
    GitFolder(PathBuf),
    /// The space left on the disk this folder is on.
    FreeSpace(PathBuf),
}

/// Measures `target` in bytes. `left_out`: what [`left_out`] gives for its repository.
pub fn measure(target: &Target, left_out: &[PathBuf], cancel: &Cancel) -> io::Result<u64> {
    match target {
        Target::Worktree(dir) => {
            let mut folders = vec![dir.clone()];
            // A linked worktree's own folder names the common dir in `commondir`. A main
            // worktree's `.git` file (`--separate-git-dir`, a submodule) names the git folder
            // itself, which deleting the worktree doesn't free.
            let admin = crate::trash::admin_of(dir).filter(|a| a.join("commondir").is_file());
            folders.extend(admin);
            size_on_disk(&folders, left_out, cancel)
        }
        Target::GitFolder(dir) => {
            let mut skip = left_out.to_vec();
            skip.push(dir.join("worktrees"));
            skip.push(crate::trash::folder(dir));
            size_on_disk(std::slice::from_ref(dir), &skip, cancel)
        }
        Target::FreeSpace(dir) => sys::free_space(dir),
    }
}

/// What a walk of one of `repo`'s worktrees leaves out (#466): its other worktrees, nested in
/// one, and its git folder, which holds the history they all share and the deleted worktrees
/// on their way out (#465).
pub fn left_out(repo: &Repo) -> Vec<PathBuf> {
    let worktrees = repo.worktrees.iter().map(|w| w.path.clone());
    worktrees.chain([repo.common_dir().to_owned()]).collect()
}

/// The space the files under `folders` take that deleting them would free, as the module
/// says. Folders in `skip` (worktrees nested in one) are left out. The first folder must be
/// there and readable; the others (a worktree's own folder in the git folder) may be missing,
/// and what can't be read inside any of them is passed over. Once `cancel` is cancelled it
/// stops before the next folder, failing as `Interrupted`.
pub fn size_on_disk(folders: &[PathBuf], skip: &[PathBuf], cancel: &Cancel) -> io::Result<u64> {
    let Some((first, rest)) = folders.split_first() else {
        return Ok(0);
    };
    let first = first.canonicalize()?;
    std::fs::read_dir(&first)?;
    let mut roots = vec![first];
    roots.extend(rest.iter().filter_map(|f| f.canonicalize().ok()));
    // One not there yet may be made while the walk goes on: by its folder's place on disk.
    let on_disk = |p: &PathBuf| {
        p.canonicalize()
            .ok()
            .or_else(|| Some(p.parent()?.canonicalize().ok()?.join(p.file_name()?)))
    };
    let skip: Vec<PathBuf> = skip
        .iter()
        .filter_map(on_disk)
        .filter(|p| !roots.contains(p))
        .collect();
    let walk = Walk {
        queue: Mutex::new(Queue {
            folders: roots,
            busy: 0,
        }),
        changed: Condvar::new(),
        skip,
        cancel,
        total: AtomicU64::new(0),
        linked: Mutex::new(HashMap::new()),
    };
    std::thread::scope(|s| {
        for _ in 0..THREADS {
            s.spawn(|| walk.run());
        }
    });
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let linked = walk.linked.into_inner().unwrap_or_else(|e| e.into_inner());
    let freed: u64 = linked
        .values()
        .filter(|l| l.met >= l.links)
        .map(|l| l.bytes)
        .sum();
    Ok(walk.total.into_inner() + freed)
}

/// A file as the walk counts it.
struct File {
    /// Allocated to it, and on APFS not shared with a clone.
    bytes: u64,
    links: u64,
    /// The device and file number: the same for each of its links.
    id: (u64, u64),
}

/// A file with more links than one, met in the walk.
struct Linked {
    links: u64,
    met: u64,
    bytes: u64,
}

struct Queue {
    folders: Vec<PathBuf>,
    /// Threads reading a folder, which may add more.
    busy: usize,
}

/// One tree walked by several threads: each takes a folder, counts its files and hands back
/// its folders, until none is left and no thread is reading one.
struct Walk<'a> {
    queue: Mutex<Queue>,
    changed: Condvar,
    skip: Vec<PathBuf>,
    cancel: &'a Cancel,
    total: AtomicU64,
    linked: Mutex<HashMap<(u64, u64), Linked>>,
}

impl Walk<'_> {
    fn run(&self) {
        loop {
            let folder = {
                let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if self.cancel.is_cancelled() {
                        queue.folders.clear();
                    }
                    if let Some(folder) = queue.folders.pop() {
                        queue.busy += 1;
                        break folder;
                    }
                    if queue.busy == 0 {
                        self.changed.notify_all();
                        return;
                    }
                    queue = self.changed.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
            };
            let found = self.read(&folder);
            let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            let more = !found.is_empty();
            queue.folders.extend(found);
            queue.busy -= 1;
            if more || queue.busy == 0 {
                self.changed.notify_all();
            }
        }
    }

    /// Counts `folder`'s files and returns its folders to walk.
    fn read(&self, folder: &Path) -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(folder) else {
            return Vec::new();
        };
        let (mut folders, mut bytes) = (Vec::new(), 0);
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let path = entry.path();
                if !self.skip.contains(&path) {
                    bytes += sys::folder_bytes(&entry);
                    folders.push(path);
                }
                continue;
            }
            // Not followed: a link's own size.
            let Some(file) = sys::file(&entry, kind.is_symlink()) else {
                continue;
            };
            if file.links <= 1 {
                bytes += file.bytes;
                continue;
            }
            let mut linked = self.linked.lock().unwrap_or_else(|e| e.into_inner());
            let seen = linked.entry(file.id).or_insert(Linked {
                links: file.links,
                met: 0,
                bytes: file.bytes,
            });
            seen.met += 1;
        }
        self.total.fetch_add(bytes, Ordering::Relaxed);
        folders
    }
}

#[cfg(unix)]
mod sys {
    use std::fs::DirEntry;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use super::File;

    /// `lstat`'s blocks of 512 bytes, whatever the file system's block size.
    const BLOCK: u64 = 512;

    pub fn file(entry: &DirEntry, _link: bool) -> Option<File> {
        let meta = entry.metadata().ok()?;
        let allocated = meta.blocks() * BLOCK;
        #[cfg(target_os = "macos")]
        let allocated = if meta.is_file() && allocated > 0 {
            super::apfs::private_size(&entry.path()).map_or(allocated, |p| p.min(allocated))
        } else {
            allocated
        };
        Some(File {
            bytes: allocated,
            links: meta.nlink(),
            id: (meta.dev(), meta.ino()),
        })
    }

    /// A folder's own blocks, which hold its list of files.
    pub fn folder_bytes(entry: &DirEntry) -> u64 {
        entry.metadata().map_or(0, |m| m.blocks() * BLOCK)
    }

    pub fn free_space(dir: &Path) -> io::Result<u64> {
        let s = rustix::fs::statvfs(dir)?;
        Ok(s.f_bavail * s.f_frsize)
    }
}

/// `getattrlist`, declared by hand as the app's macOS calls are.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod apfs {
    use std::ffi::{CString, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    /// `ATTR_BIT_MAP_COUNT`.
    const BITMAP_COUNT: u16 = 5;
    /// `ATTR_CMN_RETURNED_ATTRS`: the reply says which attributes it has.
    const RETURNED_ATTRS: u32 = 0x8000_0000;
    /// `ATTR_CMNEXT_PRIVATESIZE`, an extended common attribute.
    const PRIVATE_SIZE: u32 = 0x0000_0008;
    /// `FSOPT_NOFOLLOW`.
    const NO_FOLLOW: u32 = 0x1;
    /// `FSOPT_ATTR_CMN_EXTENDED`: `forkattr` asks for extended common attributes.
    const EXTENDED: u32 = 0x20;

    /// `struct attrlist`.
    #[repr(C)]
    #[derive(Default)]
    struct Request {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    /// `attribute_set_t`.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Attributes {
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    /// The reply asked for: its length, which attributes it has, and the private size, each
    /// attribute 4-byte aligned.
    #[repr(C, packed(4))]
    #[derive(Default)]
    struct Reply {
        length: u32,
        returned: Attributes,
        private_size: i64,
    }

    unsafe extern "C" {
        fn getattrlist(
            path: *const c_char,
            request: *mut c_void,
            reply: *mut c_void,
            size: usize,
            options: u32,
        ) -> c_int;
    }

    /// The bytes of a file on APFS that no clone of it shares: what deleting it frees. `None`
    /// where the file system doesn't say.
    pub fn private_size(path: &Path) -> Option<u64> {
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut request = Request {
            bitmapcount: BITMAP_COUNT,
            commonattr: RETURNED_ATTRS,
            forkattr: PRIVATE_SIZE,
            ..Request::default()
        };
        let mut reply = Reply::default();
        // SAFETY: the path is NUL-terminated, and the reply's buffer is as large as said.
        let r = unsafe {
            getattrlist(
                path.as_ptr(),
                (&raw mut request).cast(),
                (&raw mut reply).cast(),
                size_of::<Reply>(),
                NO_FOLLOW | EXTENDED,
            )
        };
        let (returned, size) = (reply.returned, reply.private_size);
        if r != 0 || returned.forkattr & PRIVATE_SIZE == 0 {
            return None;
        }
        u64::try_from(size).ok()
    }

    #[cfg(test)]
    unsafe extern "C" {
        fn clonefile(from: *const c_char, to: *const c_char, flags: u32) -> c_int;
    }

    /// `to` made a clone of `from`, sharing its blocks.
    #[cfg(test)]
    pub fn clone(from: &Path, to: &Path) {
        let from = CString::new(from.as_os_str().as_bytes()).unwrap();
        let to = CString::new(to.as_os_str().as_bytes()).unwrap();
        // SAFETY: both names are NUL-terminated.
        assert_eq!(unsafe { clonefile(from.as_ptr(), to.as_ptr(), 0) }, 0);
    }
}

/// `NtQueryInformationByName` and `GetDiskFreeSpaceExW`, declared by hand as the app's Windows
/// calls are.
#[cfg(windows)]
#[allow(unsafe_code)]
mod sys {
    use std::ffi::c_void;
    use std::fs::DirEntry;
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::Path;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::File;

    /// `FileStatInformation`, of `FILE_INFORMATION_CLASS`.
    const FILE_STAT_INFORMATION: i32 = 68;
    /// `OBJ_CASE_INSENSITIVE`: names as Windows compares them.
    const CASE_INSENSITIVE: u32 = 0x40;
    /// `STATUS_INVALID_INFO_CLASS`: Windows 10 1703 has the call but not the class.
    const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003_u32 as i32;

    /// Once Windows has said it can't tell, it isn't asked for each file.
    static UNSUPPORTED: AtomicBool = AtomicBool::new(false);

    /// `UNICODE_STRING`: lengths in bytes.
    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    /// `OBJECT_ATTRIBUTES`.
    #[repr(C)]
    struct ObjectAttributes {
        length: u32,
        root_directory: *mut c_void,
        object_name: *const UnicodeString,
        attributes: u32,
        security_descriptor: *const c_void,
        security_quality_of_service: *const c_void,
    }

    /// `IO_STATUS_BLOCK`.
    #[repr(C)]
    struct IoStatusBlock {
        status: usize,
        information: usize,
    }

    /// `FILE_STAT_INFORMATION`.
    #[repr(C)]
    #[derive(Default)]
    struct Stat {
        file_id: i64,
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        allocation_size: i64,
        end_of_file: i64,
        file_attributes: u32,
        reparse_tag: u32,
        number_of_links: u32,
        effective_access: u32,
    }

    type QueryByName = unsafe extern "system" fn(
        *const ObjectAttributes,
        *mut IoStatusBlock,
        *mut c_void,
        u32,
        i32,
    ) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const c_void;
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_to_caller: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
    }

    pub fn file(entry: &DirEntry, link: bool) -> Option<File> {
        if !link && let Some(stat) = stat(&entry.path()) {
            return Some(File {
                bytes: u64::try_from(stat.allocation_size).unwrap_or(0),
                links: u64::from(stat.number_of_links),
                id: (0, stat.file_id as u64),
            });
        }
        // What the folder's listing says: the length, as one file of its own.
        let meta = entry.metadata().ok()?;
        Some(File {
            bytes: if link { 0 } else { meta.len() },
            links: 1,
            id: (0, 0),
        })
    }

    /// A folder's list of files lives in the file table, not in blocks of its own.
    pub fn folder_bytes(_: &DirEntry) -> u64 {
        0
    }

    pub fn free_space(dir: &Path) -> io::Result<u64> {
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        let mut free = 0;
        // SAFETY: the name is NUL-terminated; the other two answers aren't asked for.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(free)
    }

    /// `NtQueryInformationByName`, from Windows 10 1703: looked up rather than linked, so that
    /// an older Windows still starts, and counts lengths instead. `FileStatInformation` came in
    /// 1709; [`stat`] stops asking where it is missing.
    fn query_by_name() -> Option<QueryByName> {
        static QUERY: OnceLock<Option<QueryByName>> = OnceLock::new();
        *QUERY.get_or_init(|| {
            let ntdll: Vec<u16> = "ntdll.dll".encode_utf16().chain([0]).collect();
            // SAFETY: the name is NUL-terminated; ntdll is in every process.
            let module = unsafe { GetModuleHandleW(ntdll.as_ptr()) };
            if module.is_null() {
                return None;
            }
            let name = b"NtQueryInformationByName\0";
            // SAFETY: the module is loaded and the name NUL-terminated.
            let found = unsafe { GetProcAddress(module, name.as_ptr()) };
            // SAFETY: the export has QueryByName's signature.
            (!found.is_null()).then(|| unsafe { std::mem::transmute::<_, QueryByName>(found) })
        })
    }

    /// A file's allocated size, links and number by its name, without opening it.
    fn stat(path: &Path) -> Option<Stat> {
        if UNSUPPORTED.load(Ordering::Relaxed) {
            return None;
        }
        let query = query_by_name()?;
        let name = nt_name(path)?;
        let bytes = u16::try_from(name.len() * 2).ok()?;
        let unicode = UnicodeString {
            length: bytes,
            maximum_length: bytes,
            buffer: name.as_ptr(),
        };
        let attributes = ObjectAttributes {
            length: size_of::<ObjectAttributes>() as u32,
            root_directory: std::ptr::null_mut(),
            object_name: &unicode,
            attributes: CASE_INSENSITIVE,
            security_descriptor: std::ptr::null(),
            security_quality_of_service: std::ptr::null(),
        };
        let mut status = IoStatusBlock {
            status: 0,
            information: 0,
        };
        let mut stat = Stat::default();
        // SAFETY: the name outlives the call, and the answer's buffer is as large as said.
        let r = unsafe {
            query(
                &attributes,
                &mut status,
                (&raw mut stat).cast(),
                size_of::<Stat>() as u32,
                FILE_STAT_INFORMATION,
            )
        };
        // NTSTATUS: negative is an error.
        if r == STATUS_INVALID_INFO_CLASS {
            UNSUPPORTED.store(true, Ordering::Relaxed);
        }
        (r >= 0).then_some(stat)
    }

    /// The NT name of a full path: `\??\C:\…`, `\??\UNC\server\…`.
    fn nt_name(path: &Path) -> Option<Vec<u16>> {
        let text = path.to_str()?;
        let rest = if let Some(rest) = text.strip_prefix(r"\\?\") {
            rest.to_owned()
        } else if let Some(rest) = text.strip_prefix(r"\\") {
            format!(r"UNC\{rest}")
        } else if path.is_absolute() {
            text.to_owned()
        } else {
            return None;
        };
        Some(format!(r"\??\{rest}").encode_utf16().collect())
    }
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

    /// Bytes no file system makes smaller: random, as compressing ones would shrink a
    /// pattern, and not zeros, which some leave sparse.
    fn write(path: &Path, bytes: usize) {
        let mut x = 0x9E37_79B9_7F4A_7C15_u64 ^ bytes as u64;
        let data: Vec<u8> = (0..bytes)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        std::fs::write(path, data).unwrap();
    }

    fn size(dir: &Path, skip: &[PathBuf]) -> u64 {
        size_on_disk(&[dir.to_owned()], skip, &Cancel::new()).unwrap()
    }

    /// What `file` alone adds to its empty folder's size.
    fn alone(file: usize) -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let empty = size(dir.path(), &[]);
        write(&dir.path().join("f"), file);
        size(dir.path(), &[]) - empty
    }

    #[test]
    fn a_file_counts_the_space_it_takes() {
        // NTFS keeps a file this small in its file table, taking no space of its own.
        #[cfg(unix)]
        {
            let one = alone(100);
            assert!(one >= 100, "{one}");
        }
        let big = alone(3 * MB as usize);
        assert!((3 * MB..4 * MB).contains(&big), "{big}");
    }

    #[test]
    fn a_nested_worktree_is_left_out_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join("a.txt"), 100);
        std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
        write(&root.join("sub/deeper/c"), 30);
        let without = size(root, &[]);
        // Another worktree's folder, as far as the walk can tell.
        let skipped = root.join("worktrees/topic");
        std::fs::create_dir_all(&skipped).unwrap();
        write(&skipped.join("big"), 500_000);
        let nested = size(root, std::slice::from_ref(&skipped));
        // Only the folder `worktrees` itself is new.
        assert!(nested - without < 64 * KB, "{without} → {nested}");
        assert!(size(root, &[]) >= nested + 500_000);
        assert!(size(&skipped, &[root.to_owned()]) >= 500_000);
        assert!(size_on_disk(&[root.join("gone")], &[], &Cancel::new()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let before = size(&root, &[]);
        let far = dir.path().join("far");
        std::fs::create_dir(&far).unwrap();
        write(&far.join("big"), 500_000);
        std::os::unix::fs::symlink(&far, root.join("link")).unwrap();
        std::os::unix::fs::symlink(far.join("big"), root.join("file-link")).unwrap();
        assert!(size(&root, &[]) - before < 64 * KB);
    }

    /// pnpm's store links its files into `node_modules`: deleting those frees nothing.
    #[test]
    fn a_file_linked_from_outside_frees_nothing_and_one_linked_inside_counts_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let empty = size(&root, &[]);
        write(&root.join("f"), 500_000);
        let one = size(&root, &[]);
        assert!(one - empty >= 500_000);
        std::fs::hard_link(root.join("f"), root.join("sub/g")).unwrap();
        assert_eq!(size(&root, &[]), one, "both links inside: counted once");
        let store = dir.path().join("store");
        std::fs::create_dir(&store).unwrap();
        std::fs::hard_link(root.join("f"), store.join("f")).unwrap();
        assert_eq!(size(&root, &[]), empty, "linked from outside: nothing");
        // Both folders measured together hold every link again.
        let both = size_on_disk(&[root, store], &[], &Cancel::new());
        assert!(both.unwrap() >= 500_000);
    }

    /// pnpm clones its store's files into `node_modules` on APFS: deleting a clone frees only
    /// what it no longer shares.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_clone_frees_only_what_it_does_not_share() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let empty = size(&root, &[]);
        write(&dir.path().join("store"), 2_000_000);
        apfs::clone(&dir.path().join("store"), &root.join("clone"));
        let cloned = size(&root, &[]);
        assert!(cloned - empty < 64 * KB, "{empty} → {cloned}");
        // Rewritten, the clone shares nothing.
        write(&root.join("clone"), 2_000_000);
        assert!(size(&root, &[]) - empty >= 2_000_000);
    }

    #[test]
    fn a_worktree_counts_its_own_folder_in_the_git_folder() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        let admin = dir.path().join("common/worktrees/wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let gitdir = format!("gitdir: {}\n", admin.display());
        std::fs::write(worktree.join(".git"), gitdir).unwrap();
        let measure = |t: &Target| measure(t, &[], &Cancel::new()).unwrap();
        let before = measure(&Target::Worktree(worktree.clone()));
        let git_before = measure(&Target::GitFolder(dir.path().join("common")));
        write(&admin.join("index"), 500_000);
        assert!(measure(&Target::Worktree(worktree)) >= before + 500_000);
        let git_after = measure(&Target::GitFolder(dir.path().join("common")));
        assert_eq!(
            git_after, git_before,
            "the git folder leaves it to the worktree"
        );
    }

    /// `git init --separate-git-dir`, or a submodule: the `.git` file names the git folder
    /// itself, which stays the repository's (#466).
    #[test]
    fn a_main_worktrees_git_file_does_not_bring_its_git_folder_in() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        let git = dir.path().join("git");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(git.join("objects")).unwrap();
        write(&git.join("objects/pack"), 500_000);
        let gitdir = format!("gitdir: {}\n", git.display());
        std::fs::write(worktree.join(".git"), gitdir).unwrap();
        let left_out = [worktree.clone(), git];
        let size = measure(&Target::Worktree(worktree), &left_out, &Cancel::new());
        assert!(size.unwrap() < 64 * KB);
    }

    #[test]
    fn a_disk_has_space_free() {
        let dir = tempfile::tempdir().unwrap();
        let free = measure(
            &Target::FreeSpace(dir.path().to_owned()),
            &[],
            &Cancel::new(),
        );
        assert!(free.unwrap() > 0);
    }

    #[test]
    fn a_cancelled_walk_stops() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("a"), 10);
        let cancel = Cancel::new();
        cancel.cancel();
        let e = size_on_disk(&[dir.path().to_owned()], &[], &cancel).unwrap_err();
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
