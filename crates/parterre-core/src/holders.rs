//! The programs in the way of moving a worktree's folder aside (#464). Windows renames no
//! folder while any program holds something inside it: a file open, a folder as its current
//! folder, a `.node` or `.dll` loaded, an `.exe` running. Those are a terminal, an editor's
//! helper, node or a compiler server nobody wants once the worktree is being deleted: the
//! question to delete it names them (#465), and the deletion kills them. Explorer, parterre, git
//! and services are never killed. Elsewhere an open file stops no rename, so nothing is.

use std::path::{Path, PathBuf};

/// A program holding something in a worktree's folder, as Windows names its executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub name: String,
    pub id: u32,
}

/// The programs holding something in each of `folders`, in their order: one look for them all.
/// Those running from it, with a `.dll` or `.node` loaded from it, or with their current folder
/// in it, a terminal's say. Not those with only a file open there: naming one means holding a
/// copy of a program's handle a moment, and a file closed meanwhile can't be renamed, as git
/// does each object it writes, until the copy is closed. The deletion kills them all the same.
#[cfg(windows)]
pub(crate) fn find(folders: &[PathBuf]) -> Vec<Vec<Holder>> {
    windows::find(folders)
}

#[cfg(not(windows))]
pub(crate) fn find(folders: &[PathBuf]) -> Vec<Vec<Holder>> {
    vec![Vec::new(); folders.len()]
}

/// Whether `a` and `b`, as they are on disk (a `subst` drive's by the folder it stands for), are
/// on one volume, as a folder must be to be renamed into the other's. Taken to be when it can't
/// be told.
#[cfg(windows)]
pub(crate) fn same_volume(a: &Path, b: &Path) -> bool {
    match (windows::volume(a), windows::volume(b)) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
        _ => true,
    }
}

#[cfg(not(windows))]
pub(crate) fn same_volume(_a: &Path, _b: &Path) -> bool {
    true
}

/// Kills every program holding something in `folder`: who they were.
#[cfg(windows)]
pub(crate) fn kill(folder: &Path) -> Vec<Holder> {
    windows::kill(folder)
}

#[cfg(not(windows))]
pub(crate) fn kill(_folder: &Path) -> Vec<Holder> {
    Vec::new()
}

/// `node.exe (5678), Code.exe (1234)`.
pub fn list(holders: &[Holder]) -> String {
    holders
        .iter()
        .map(|k| format!("{} ({})", k.name, k.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether `path` is `folder` or in it, on Windows' terms: letters in any case, `\` or `/`,
/// with or without the `\\?\` prefix.
#[cfg(test)]
fn inside(path: &str, folder: &str) -> bool {
    inside_as(path, folder, true)
}

/// [`inside`], ignoring case only when `fold`: paths as a program typed them, not as the disk
/// has them. Exact for two the system named from the disk, as a folder made case-sensitive
/// may hold a `feature` and a `FEATURE` (#465).
#[cfg_attr(not(windows), allow(dead_code))]
fn inside_as(path: &str, folder: &str, fold: bool) -> bool {
    let norm = |s: &str| {
        let s = s.replace('/', "\\");
        let s = s
            .strip_prefix(r"\\?\UNC\")
            .map(|r| format!(r"\\{r}"))
            .or_else(|| s.strip_prefix(r"\\?\").map(str::to_owned))
            .unwrap_or(s);
        let s = s.trim_end_matches('\\');
        if fold {
            s.to_lowercase()
        } else if s.as_bytes().get(1) == Some(&b':') {
            // A drive's letter is in any case, and so are a share's server and name.
            s[..1].to_ascii_uppercase() + &s[1..]
        } else if let Some(share) = s.strip_prefix(r"\\") {
            let mut parts = share.splitn(3, '\\');
            let (server, name) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let rest = parts.next().map(|r| format!(r"\{r}")).unwrap_or_default();
            format!(r"\\{}\{}{rest}", server.to_lowercase(), name.to_lowercase())
        } else {
            s.to_owned()
        }
    };
    let (path, folder) = (norm(path), norm(folder));
    path == folder
        || path
            .strip_prefix(&folder)
            .is_some_and(|rest| rest.starts_with('\\'))
}

/// Toolhelp for the processes and their modules, the system's handle table for their open
/// files and current folders, declared by hand as the app's other Windows calls are.
#[cfg(windows)]
#[allow(unsafe_code, clippy::upper_case_acronyms)]
mod windows {
    use std::collections::{HashMap, HashSet};
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle as _;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use super::{Holder, inside_as};

    type HANDLE = *mut c_void;
    const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;
    const TH32CS_SNAPPROCESS: u32 = 0x2;
    const TH32CS_SNAPMODULE: u32 = 0x8;
    const TH32CS_SNAPMODULE32: u32 = 0x10;
    const ERROR_BAD_LENGTH: i32 = 24;
    const PROCESS_DUP_HANDLE: u32 = 0x40;
    const PROCESS_TERMINATE: u32 = 0x1;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const PROCESS_VM_READ: u32 = 0x10;
    const DUPLICATE_SAME_ACCESS: u32 = 0x2;
    const FILE_TYPE_DISK: u32 = 0x1;
    const SYSTEM_EXTENDED_HANDLE_INFORMATION: u32 = 64;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
    const MAX_PATH: usize = 260;

    #[repr(C)]
    struct ProcessEntry {
        size: u32,
        usage: u32,
        process_id: u32,
        default_heap_id: usize,
        module_id: u32,
        threads: u32,
        parent_process_id: u32,
        pri_class_base: i32,
        flags: u32,
        exe_file: [u16; MAX_PATH],
    }

    #[repr(C)]
    struct ModuleEntry {
        size: u32,
        module_id: u32,
        process_id: u32,
        glbl_cnt_usage: u32,
        proc_cnt_usage: u32,
        base_addr: *mut u8,
        base_size: u32,
        module: HANDLE,
        name: [u16; 256],
        exe_path: [u16; MAX_PATH],
    }

    /// `SYSTEM_HANDLE_TABLE_ENTRY_INFO_EX`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct HandleEntry {
        object: *mut c_void,
        process_id: usize,
        handle: usize,
        granted_access: u32,
        creator_back_trace_index: u16,
        object_type_index: u16,
        attributes: u32,
        reserved: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> HANDLE;
        fn Process32FirstW(snapshot: HANDLE, entry: *mut ProcessEntry) -> i32;
        fn Process32NextW(snapshot: HANDLE, entry: *mut ProcessEntry) -> i32;
        fn Module32FirstW(snapshot: HANDLE, entry: *mut ModuleEntry) -> i32;
        fn Module32NextW(snapshot: HANDLE, entry: *mut ModuleEntry) -> i32;
        fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> HANDLE;
        fn CloseHandle(handle: HANDLE) -> i32;
        fn GetCurrentProcess() -> HANDLE;
        fn GetCurrentProcessId() -> u32;
        fn DuplicateHandle(
            source_process: HANDLE,
            source: HANDLE,
            target_process: HANDLE,
            target: *mut HANDLE,
            access: u32,
            inherit: i32,
            options: u32,
        ) -> i32;
        fn GetFileType(file: HANDLE) -> u32;
        fn GetFinalPathNameByHandleW(file: HANDLE, path: *mut u16, len: u32, flags: u32) -> u32;
        fn TerminateProcess(process: HANDLE, exit_code: u32) -> i32;
        fn WaitForSingleObject(handle: HANDLE, milliseconds: u32) -> u32;
        fn ProcessIdToSessionId(process_id: u32, session_id: *mut u32) -> i32;
        fn QueryFullProcessImageNameW(
            process: HANDLE,
            flags: u32,
            name: *mut u16,
            len: *mut u32,
        ) -> i32;
        fn CancelSynchronousIo(thread: HANDLE) -> i32;
        fn QueryDosDeviceW(device: *const u16, target: *mut u16, max: u32) -> u32;
        fn GetVolumePathNameW(path: *const u16, volume: *mut u16, len: u32) -> i32;
        fn ReadProcessMemory(
            process: HANDLE,
            address: *const c_void,
            buffer: *mut c_void,
            size: usize,
            read: *mut usize,
        ) -> i32;
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            class: u32,
            information: *mut c_void,
            length: u32,
            return_length: *mut u32,
        ) -> i32;
        fn NtQueryInformationProcess(
            process: HANDLE,
            class: u32,
            information: *mut c_void,
            length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    /// `PROCESS_BASIC_INFORMATION`.
    #[repr(C)]
    struct BasicInformation {
        exit_status: i32,
        peb: usize,
        affinity_mask: usize,
        base_priority: i32,
        process_id: usize,
        parent_process_id: usize,
    }

    /// `UNICODE_STRING`.
    #[repr(C)]
    #[derive(Default)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: usize,
    }

    fn text(wide: &[u16]) -> String {
        let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        String::from_utf16_lossy(&wide[..len])
    }

    /// A process opened to be named and killed, held from when it is found: its id may be
    /// another's once it's gone. Named as it is opened, as it can't be once killed.
    struct Process(HANDLE, String);

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: opened by `open`, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    const ACCESS: u32 =
        PROCESS_DUP_HANDLE | PROCESS_TERMINATE | SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;

    fn open(id: u32) -> Option<Process> {
        // SAFETY: opening a process by id; a null handle is checked.
        let handle = unsafe { OpenProcess(ACCESS, 0, id) };
        if handle.is_null() {
            return None;
        }
        let name = image_name(handle);
        Some(Process(handle, name))
    }

    /// The file name of `process`'s executable, asked of the process itself; empty when it
    /// won't say.
    fn image_name(process: HANDLE) -> String {
        let mut buffer = vec![0u16; 1024];
        let mut len = buffer.len() as u32;
        // SAFETY: `buffer` holds `len` characters; `len` is written back.
        let named =
            unsafe { QueryFullProcessImageNameW(process, 0, buffer.as_mut_ptr(), &mut len) };
        if named == 0 {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buffer[..len as usize]);
        path.rsplit(['\\', '/'])
            .next()
            .unwrap_or_default()
            .to_owned()
    }

    /// A folder looked for, as given and as it is on disk. `None` for a drive's root, which
    /// would take in every program with a file open on it.
    struct Folder {
        given: String,
        canonical: String,
    }

    impl Folder {
        fn of(path: &Path) -> Option<Folder> {
            let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
            if path.components().count() < 3 || canonical.components().count() < 3 {
                return None;
            }
            Some(Folder {
                given: path.to_string_lossy().into_owned(),
                canonical: canonical.to_string_lossy().into_owned(),
            })
        }
    }

    pub fn find(paths: &[PathBuf]) -> Vec<Vec<Holder>> {
        let (processes, holding) = holding(paths, Handles::None);
        holding
            .into_iter()
            .map(|ids| {
                let mut found: Vec<Holder> = ids
                    .into_iter()
                    .filter_map(|id| Some(holder(id, processes.get(&id)?)))
                    .collect();
                found.sort_by_key(|h| h.id);
                found
            })
            .collect()
    }

    pub fn kill(path: &Path) -> Vec<Holder> {
        let (processes, holding) = holding(&[path.to_owned()], Handles::All);
        let mut killed: Vec<Holder> = holding
            .into_iter()
            .flatten()
            .filter_map(|id| {
                let process = processes.get(&id)?;
                terminate(process).then(|| holder(id, process))
            })
            .collect();
        killed.sort_by_key(|h| h.id);
        killed
    }

    fn holder(id: u32, process: &Process) -> Holder {
        Holder {
            name: process.1.clone(),
            id,
        }
    }

    /// Which of what a program holds [`holding`] looks at.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Handles {
        /// What it runs and has loaded, and its current folder: read without touching what
        /// it has open.
        None,
        /// Its open files and folders too, by a copy of each handle: the folder is held then,
        /// and its holders about to be killed.
        All,
    }

    /// The processes holding something in each of `paths`, by id, and each one opened.
    fn holding(paths: &[PathBuf], handles: Handles) -> (HashMap<u32, Process>, Vec<HashSet<u32>>) {
        let folders: Vec<Option<Folder>> = paths.iter().map(|p| Folder::of(p)).collect();
        let mut holding = vec![HashSet::new(); paths.len()];
        if folders.iter().all(Option::is_none) {
            return (HashMap::new(), holding);
        }
        let mut opened = Opened::new();
        let mut drives = HashMap::new();
        for id in process_ids() {
            // Opened first: held open, its id can't be another's by the time it's killed.
            if opened.get(id).is_none() {
                continue;
            }
            let mut held = vec![false; folders.len()];
            // A path as the program has it, in any case and maybe by an 8.3 short name, as
            // `%TEMP%` often has: one that may be in a folder is looked up on disk, in its case,
            // as a folder made case-sensitive may hold a `feature` and a `FEATURE` (#465).
            // Others aren't, not to wait on a network drive's.
            let mut hold = |path: &str| {
                for (i, folder) in folders.iter().enumerate() {
                    let Some(folder) = folder else { continue };
                    if held[i] || !(path.contains('~') || in_folder(path, folder, &mut drives)) {
                        continue;
                    }
                    // One not found there, renamed since or cut at 260 characters as Toolhelp
                    // names a module, is taken in its case as it is.
                    held[i] = match std::fs::canonicalize(path) {
                        Ok(long) => inside_as(&long.to_string_lossy(), &folder.canonical, false),
                        Err(_) => in_folder_as(path, folder, &mut drives, false),
                    };
                }
            };
            modules(id, &mut hold);
            if let Some(cwd) = current_folder(id) {
                hold(&cwd);
            }
            if held.iter().any(|h| *h) {
                for (i, _) in held.iter().enumerate().filter(|(_, h)| **h) {
                    holding[i].insert(id);
                }
            }
        }
        if handles == Handles::All {
            handles_inside(&folders, &mut opened, &mut holding);
        }
        let processes = opened
            .0
            .into_iter()
            .filter(|(id, _)| holding.iter().any(|h| h.contains(id)))
            .filter_map(|(id, process)| Some((id, process?)))
            .collect();
        (processes, holding)
    }

    /// The processes opened so far, each once; `None` for one that may not be looked into, or
    /// is left alone: this one, other parterres, git, the desktop's shell (whose windows let go
    /// of a folder being deleted anyway), the system's own, and services, which aren't the
    /// user's.
    struct Opened(HashMap<u32, Option<Process>>, u32, String);

    impl Opened {
        fn new() -> Opened {
            // SAFETY: no arguments.
            let me = unsafe { GetCurrentProcessId() };
            let mine = std::env::current_exe()
                .ok()
                .and_then(|e| Some(e.file_name()?.to_string_lossy().into_owned()))
                .unwrap_or_default();
            Opened(HashMap::new(), me, mine)
        }

        /// Whether process `id` is left alone, by its id alone.
        fn left_alone(&self, id: u32) -> bool {
            id == self.1 || id <= 4 || service(id)
        }

        fn get(&mut self, id: u32) -> Option<&Process> {
            if !self.0.contains_key(&id) {
                let process = (!self.left_alone(id)).then(|| open(id)).flatten();
                // One that won't say what it is may be the shell or a parterre: left alone.
                let process = process.filter(|p| {
                    let name = p.1.to_ascii_lowercase();
                    !name.is_empty()
                        && name != "explorer.exe"
                        && name != self.2.to_ascii_lowercase()
                        && !git(&name)
                });
                self.0.insert(id, process);
            }
            self.0.get(&id).and_then(Option::as_ref)
        }
    }

    /// Whether `name`, lowercase, is git's own: `git.exe`, `git-remote-https.exe`. Git is left
    /// to finish: killed while it writes, it leaves a lock behind that stops the next git, and
    /// parterre's own `git status` of the worktree is one.
    fn git(name: &str) -> bool {
        name == "git.exe" || name.starts_with("git-")
    }

    /// Whether `path` is in `folder`, as given or on disk, a `subst` drive's too.
    fn in_folder(path: &str, folder: &Folder, drives: &mut HashMap<String, String>) -> bool {
        in_folder_as(path, folder, drives, true)
    }

    /// Whether `path` is in `folder`, in any case when `fold`.
    fn in_folder_as(
        path: &str,
        folder: &Folder,
        drives: &mut HashMap<String, String>,
        fold: bool,
    ) -> bool {
        inside_as(path, &folder.given, fold)
            || inside_as(path, &folder.canonical, fold)
            || inside_as(&on_its_volume(path, drives), &folder.canonical, fold)
    }

    /// Whether process `id` is a service's, in session 0.
    fn service(id: u32) -> bool {
        let mut session = u32::MAX;
        // SAFETY: `session` is written once.
        unsafe { ProcessIdToSessionId(id, &mut session) != 0 && session == 0 }
    }

    /// `path` with a `subst` drive's letter replaced by the folder it stands for, as a module
    /// loaded by it is named: what the folder is canonically.
    fn on_its_volume(path: &str, drives: &mut HashMap<String, String>) -> String {
        let bare = path.strip_prefix(r"\\?\").unwrap_or(path);
        let Some(drive) = bare.get(..2).filter(|d| d.ends_with(':')) else {
            return path.to_owned();
        };
        let root = drives
            .entry(drive.to_ascii_uppercase())
            .or_insert_with(|| substituted(drive).unwrap_or_else(|| format!(r"{drive}\")));
        format!("{}{}", root.trim_end_matches('\\'), &bare[2..])
    }

    /// The folder `drive`, `X:`, stands for when `subst` made it: from the system's names for
    /// devices, which a network drive gone away doesn't keep it waiting on, as a look on disk
    /// would.
    fn substituted(drive: &str) -> Option<String> {
        let name: Vec<u16> = drive.encode_utf16().chain([0]).collect();
        let mut target = vec![0u16; 1024];
        // SAFETY: `name` ends in a nul; `target` holds as many characters as it says.
        let len =
            unsafe { QueryDosDeviceW(name.as_ptr(), target.as_mut_ptr(), target.len() as u32) };
        if len == 0 {
            return None;
        }
        // Several names, each ending in a nul: the first is the one in use. A share's as
        // `\\server\share`.
        let target = text(&target);
        let folder = target.strip_prefix(r"\??\")?;
        Some(match folder.strip_prefix(r"UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => folder.to_owned(),
        })
    }

    /// The folder the volume `path` is on is mounted at: `C:\`, or a folder another is mounted
    /// in.
    pub fn volume(path: &Path) -> Option<String> {
        let given = path.to_string_lossy().replace('/', "\\");
        let bare = match given.strip_prefix(r"\\?\UNC\") {
            Some(share) => format!(r"\\{share}"),
            None => given.strip_prefix(r"\\?\").unwrap_or(&given).to_owned(),
        };
        let wide: Vec<u16> = bare.encode_utf16().chain([0]).collect();
        let mut volume = vec![0u16; 1024];
        // SAFETY: `wide` ends in a nul; `volume` holds as many characters as it says.
        let found =
            unsafe { GetVolumePathNameW(wide.as_ptr(), volume.as_mut_ptr(), volume.len() as u32) };
        (found != 0).then(|| text(&volume))
    }

    /// Every process's id.
    fn process_ids() -> Vec<u32> {
        let mut found = Vec::new();
        // SAFETY: a snapshot of the processes, closed below.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return found;
        }
        // SAFETY: plain data, for which all zeroes is valid; `size` is set as the call asks.
        let mut entry: ProcessEntry = unsafe { std::mem::zeroed() };
        entry.size = size_of::<ProcessEntry>() as u32;
        // SAFETY: `entry` is the size it says.
        let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
        while more {
            found.push(entry.process_id);
            // SAFETY: as above.
            more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
        }
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(snapshot) };
        found
    }

    /// The current folder of process `id`, read from its memory: its process parameters'
    /// `CurrentDirectory`, at the offsets Windows has kept since XP. A 32-bit program's are its
    /// 32-bit ones, the only ones a change of folder updates. `None` for one it may not read,
    /// or in a 32-bit build.
    fn current_folder(id: u32) -> Option<String> {
        if cfg!(not(target_pointer_width = "64")) {
            return None;
        }
        // SAFETY: opening a process by id; a null handle is checked, and closed below.
        let process =
            unsafe { OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_LIMITED_INFORMATION, 0, id) };
        if process.is_null() {
            return None;
        }
        let folder = folder_of(process);
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(process) };
        folder
    }

    fn folder_of(process: HANDLE) -> Option<String> {
        const PROCESS_BASIC_INFORMATION: u32 = 0;
        const PROCESS_WOW64_INFORMATION: u32 = 26;
        let read = |address: usize, into: *mut c_void, size: usize| {
            let mut done = 0;
            // SAFETY: reads at most `size` bytes into `into`, which holds that many.
            let ok = unsafe {
                ReadProcessMemory(process, address as *const c_void, into, size, &mut done)
            };
            ok != 0 && done == size
        };
        let query = |class: u32, into: *mut c_void, size: usize| {
            // SAFETY: `into` holds `size` bytes.
            let status = unsafe {
                NtQueryInformationProcess(process, class, into, size as u32, std::ptr::null_mut())
            };
            status == 0
        };
        // A 32-bit program's own: `PEB32.ProcessParameters` at 0x10, its `CurrentDirectory` at
        // 0x24, a `UNICODE_STRING` of 32-bit fields.
        let mut peb32 = 0usize;
        if !query(
            PROCESS_WOW64_INFORMATION,
            (&raw mut peb32).cast(),
            size_of::<usize>(),
        ) {
            return None;
        }
        let (length, buffer) = if peb32 != 0 {
            let mut parameters = 0u32;
            if !read(peb32.checked_add(0x10)?, (&raw mut parameters).cast(), 4) || parameters == 0 {
                return None;
            }
            let mut name = [0u32; 2];
            let at = (parameters as usize).checked_add(0x24)?;
            if !read(at, (&raw mut name).cast(), 8) {
                return None;
            }
            ((name[0] & 0xffff) as usize, name[1] as usize)
        } else {
            let mut info = std::mem::MaybeUninit::<BasicInformation>::zeroed();
            let size = size_of::<BasicInformation>();
            if !query(PROCESS_BASIC_INFORMATION, info.as_mut_ptr().cast(), size) {
                return None;
            }
            // SAFETY: zeroed, then written by the call that succeeded; every field is a number.
            let peb = unsafe { info.assume_init() }.peb;
            // `PEB.ProcessParameters` at 0x20, its `CurrentDirectory` at 0x38.
            let mut parameters = 0usize;
            let at = peb.checked_add(0x20)?;
            if peb == 0 || !read(at, (&raw mut parameters).cast(), size_of::<usize>()) {
                return None;
            }
            let mut name = UnicodeString::default();
            let at = parameters.checked_add(0x38)?;
            if parameters == 0 || !read(at, (&raw mut name).cast(), size_of::<UnicodeString>()) {
                return None;
            }
            (usize::from(name.length), name.buffer)
        };
        let len = length / 2;
        if buffer == 0 || len == 0 {
            return None;
        }
        let mut wide = vec![0u16; len];
        read(buffer, wide.as_mut_ptr().cast(), len * 2).then(|| String::from_utf16_lossy(&wide))
    }

    /// Hands `each` the path of the executable process `id` runs and of every `.dll` or `.node`
    /// it has loaded, from one snapshot. Nothing for a process it may not look into.
    fn modules(id: u32, mut each: impl FnMut(&str)) {
        // Taken again while the process is loading or unloading a module, as the call asks.
        let mut tries = 0;
        let snapshot = loop {
            // SAFETY: a snapshot of one process's modules, closed below.
            let snapshot =
                unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, id) };
            tries += 1;
            if snapshot != INVALID_HANDLE_VALUE
                || tries == 10
                || std::io::Error::last_os_error().raw_os_error() != Some(ERROR_BAD_LENGTH)
            {
                break snapshot;
            }
        };
        if snapshot == INVALID_HANDLE_VALUE {
            return;
        }
        // SAFETY: plain data, for which all zeroes is valid; `size` is set as the call asks.
        let mut entry: ModuleEntry = unsafe { std::mem::zeroed() };
        entry.size = size_of::<ModuleEntry>() as u32;
        // SAFETY: `entry` is the size it says.
        let mut more = unsafe { Module32FirstW(snapshot, &mut entry) } != 0;
        while more {
            each(&text(&entry.exe_path));
            // SAFETY: as above.
            more = unsafe { Module32NextW(snapshot, &mut entry) } != 0;
        }
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(snapshot) };
    }

    /// Adds to `holding` the processes with a file or folder inside each of `folders` open,
    /// a current folder among them.
    fn handles_inside(
        folders: &[Option<Folder>],
        opened: &mut Opened,
        holding: &mut [HashSet<u32>],
    ) {
        // A file handle of this process's own, open when the table is read, tells which
        // object type files are.
        let Ok(probe) = std::fs::File::open(std::env::current_exe().unwrap_or_default()) else {
            return;
        };
        let Some(table) = handle_table() else {
            return;
        };
        let (me, probe) = (opened.1 as usize, probe.as_raw_handle() as usize);
        let Some(file_type) = table
            .iter()
            .find(|h| h.process_id == me && h.handle == probe)
            .map(|h| h.object_type_index)
        else {
            return;
        };
        let mut namer = Namer::start();
        for entry in table.iter().filter(|h| h.object_type_index == file_type) {
            let id = entry.process_id as u32;
            if holding.iter().all(|h| h.contains(&id)) {
                continue;
            }
            let Some(process) = opened.get(id) else {
                continue;
            };
            let Some(path) = namer.name(process, entry.handle) else {
                continue;
            };
            for (i, folder) in folders.iter().enumerate() {
                // Both named by the system from the disk, in its case.
                if folder
                    .as_ref()
                    .is_some_and(|f| inside_as(&path, &f.canonical, false))
                {
                    holding[i].insert(id);
                }
            }
        }
    }

    /// Names handles on a thread of its own: the name of a file another program is in the
    /// middle of a synchronous call on waits for that call, which may never end. One that takes
    /// too long has its wait cancelled; if that doesn't free the thread, it is left to it, and
    /// the next named on a new one.
    struct Namer {
        send: Sender<usize>,
        names: Receiver<Option<String>>,
        thread: JoinHandle<()>,
    }

    impl Namer {
        fn start() -> Namer {
            let (send, handles) = mpsc::channel::<usize>();
            let (named, names) = mpsc::channel();
            let thread = std::thread::spawn(move || {
                for copy in handles {
                    if named.send(disk_path(copy as HANDLE)).is_err() {
                        break;
                    }
                }
            });
            Namer {
                send,
                names,
                thread,
            }
        }

        /// The path of the disk file or folder that `process` holds as `handle`.
        fn name(&mut self, process: &Process, handle: usize) -> Option<String> {
            let mut copy: HANDLE = std::ptr::null_mut();
            // SAFETY: copies a handle of another process into this one, closed by the namer.
            let duplicated = unsafe {
                DuplicateHandle(
                    process.0,
                    handle as HANDLE,
                    GetCurrentProcess(),
                    &mut copy,
                    0,
                    0,
                    DUPLICATE_SAME_ACCESS,
                )
            };
            if duplicated == 0 {
                return None;
            }
            if self.send.send(copy as usize).is_err() {
                // SAFETY: duplicated above, and the namer never got it.
                unsafe { CloseHandle(copy) };
                *self = Namer::start();
                return None;
            }
            let wait = Duration::from_millis(200);
            if let Ok(path) = self.names.recv_timeout(wait) {
                return path;
            }
            // SAFETY: the namer's own thread, alive while `self` is.
            unsafe { CancelSynchronousIo(self.thread.as_raw_handle()) };
            match self.names.recv_timeout(wait) {
                Ok(path) => path,
                Err(_) => {
                    *self = Namer::start();
                    None
                }
            }
        }
    }

    /// The path of the file or folder `file` is, when it is one on a disk; closes it.
    fn disk_path(file: HANDLE) -> Option<String> {
        let mut path = None;
        // SAFETY: `file` is a handle of this process.
        if unsafe { GetFileType(file) } == FILE_TYPE_DISK {
            let mut buffer = vec![0u16; 1024];
            loop {
                // SAFETY: `buffer` holds as many characters as said.
                let len = unsafe {
                    GetFinalPathNameByHandleW(file, buffer.as_mut_ptr(), buffer.len() as u32, 0)
                } as usize;
                if len == 0 {
                    break;
                }
                // Too short: `len` is what it needs.
                if len >= buffer.len() {
                    buffer = vec![0u16; len + 1];
                    continue;
                }
                path = Some(String::from_utf16_lossy(&buffer[..len]));
                break;
            }
        }
        // SAFETY: duplicated for this, closed once.
        unsafe { CloseHandle(file) };
        path
    }

    /// Every open handle in the system, with its process and object type.
    fn handle_table() -> Option<Vec<HandleEntry>> {
        let mut buffer: Vec<u8> = vec![0; 1 << 20];
        for _ in 0..8 {
            let mut needed = 0u32;
            // SAFETY: `buffer` holds as many bytes as said.
            let status = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_EXTENDED_HANDLE_INFORMATION,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    &mut needed,
                )
            };
            if status == STATUS_INFO_LENGTH_MISMATCH {
                buffer = vec![0; (needed as usize).max(buffer.len() * 2) + (1 << 16)];
                continue;
            }
            if status < 0 {
                return None;
            }
            // `SYSTEM_HANDLE_INFORMATION_EX`: the count, a reserved word, then the entries.
            let word = size_of::<usize>();
            let count = usize::from_ne_bytes(buffer[..word].try_into().ok()?);
            let start = 2 * word;
            let size = size_of::<HandleEntry>();
            let end = count.checked_mul(size)?.checked_add(start)?;
            if end > buffer.len() {
                return None;
            }
            let entries = (0..count)
                .map(|i| {
                    // SAFETY: in the buffer, as checked above; read unaligned.
                    unsafe {
                        std::ptr::read_unaligned(
                            buffer[start + i * size..].as_ptr().cast::<HandleEntry>(),
                        )
                    }
                })
                .collect();
            return Some(entries);
        }
        None
    }

    /// Kills `process` and waits a little for it to go: whether it was killed.
    fn terminate(process: &Process) -> bool {
        // SAFETY: `process` was opened with the access both calls need.
        let killed = unsafe { TerminateProcess(process.0, 1) } != 0;
        if killed {
            // SAFETY: as above.
            unsafe { WaitForSingleObject(process.0, 5000) };
        }
        killed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_takes_windows_paths_as_windows_does() {
        let folder = r"C:\Source\CNet6.worktrees\feature-x";
        assert!(inside(
            r"\\?\C:\source\cnet6.worktrees\FEATURE-X\node_modules\a.node",
            folder
        ));
        assert!(inside(r"\\?\C:\Source\CNet6.worktrees\feature-x", folder));
        assert!(inside("C:/Source/CNet6.worktrees/feature-x/x", folder));
        assert!(!inside(
            r"\\?\C:\Source\CNet6.worktrees\feature-x2\a",
            folder
        ));
        assert!(!inside(r"\\?\C:\Source\CNet6.worktrees", folder));
        assert!(inside(r"\\?\UNC\server\share\wt\a", r"\\server\share\wt"));
        // As the disk names both: a case-sensitive folder's `FEATURE` is another folder.
        let on_disk = r"\\?\C:\repos\feature";
        assert!(inside_as(r"\\?\C:\repos\feature\a.js", on_disk, false));
        assert!(!inside_as(r"\\?\C:\repos\FEATURE\a.js", on_disk, false));
        assert!(inside_as(r"c:\repos\feature\a.js", on_disk, false));
        let share = r"\\?\UNC\Server\Share\feature";
        assert!(inside_as(r"\\server\SHARE\feature\a.js", share, false));
        assert!(!inside_as(r"\\server\share\FEATURE\a.js", share, false));
        assert!(inside_as(r"\\server\share", r"\\SERVER\Share", false));
    }

    #[test]
    fn killed_programs_are_listed_tersely() {
        let killed = [
            Holder {
                name: "node.exe".into(),
                id: 5678,
            },
            Holder {
                name: "Code.exe".into(),
                id: 1234,
            },
        ];
        assert_eq!(list(&killed), "node.exe (5678), Code.exe (1234)");
    }
}
