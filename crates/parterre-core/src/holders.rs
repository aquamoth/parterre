//! The programs in the way of moving a worktree's folder aside, killed (#464). Windows renames
//! no folder while any program holds something inside it: a file open, a folder as its current
//! folder, a `.node` or `.dll` loaded, an `.exe` running. Those are a terminal, an editor's
//! helper, node or a compiler server nobody wants once the worktree is being deleted. Explorer
//! is never killed. Elsewhere an open file stops no rename, so nothing is.

use std::path::Path;

/// A program killed, as Windows names its executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Killed {
    pub name: String,
    pub id: u32,
}

/// Kills every program holding something in `folder`: who they were.
#[cfg(windows)]
pub(crate) fn kill(folder: &Path) -> Vec<Killed> {
    windows::kill(folder)
}

#[cfg(not(windows))]
pub(crate) fn kill(_folder: &Path) -> Vec<Killed> {
    Vec::new()
}

/// `node.exe (5678), Code.exe (1234)`.
pub fn list(killed: &[Killed]) -> String {
    killed
        .iter()
        .map(|k| format!("{} ({})", k.name, k.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Whether `path` is `folder` or in it, on Windows' terms: letters in any case, `\` or `/`,
/// with or without the `\\?\` prefix.
#[cfg_attr(not(windows), allow(dead_code))]
fn inside(path: &str, folder: &str) -> bool {
    let norm = |s: &str| {
        let s = s.replace('/', "\\");
        let s = s
            .strip_prefix(r"\\?\UNC\")
            .map(|r| format!(r"\\{r}"))
            .or_else(|| s.strip_prefix(r"\\?\").map(str::to_owned))
            .unwrap_or(s);
        s.trim_end_matches('\\').to_lowercase()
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
    use std::path::Path;

    use super::{Killed, inside};

    type HANDLE = *mut c_void;
    const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;
    const TH32CS_SNAPPROCESS: u32 = 0x2;
    const TH32CS_SNAPMODULE: u32 = 0x8;
    const TH32CS_SNAPMODULE32: u32 = 0x10;
    const PROCESS_DUP_HANDLE: u32 = 0x40;
    const PROCESS_TERMINATE: u32 = 0x1;
    const SYNCHRONIZE: u32 = 0x0010_0000;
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
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            class: u32,
            information: *mut c_void,
            length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    fn text(wide: &[u16]) -> String {
        let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
        String::from_utf16_lossy(&wide[..len])
    }

    pub fn kill(folder: &Path) -> Vec<Killed> {
        let folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_owned());
        let folder = folder.to_string_lossy().into_owned();
        // SAFETY: no arguments.
        let me = unsafe { GetCurrentProcessId() };
        let names = processes();
        let mut holding: HashSet<u32> = names
            .keys()
            .copied()
            .filter(|&id| id != me && modules_inside(id, &folder))
            .collect();
        holding.extend(handles_inside(&folder, me));
        let mut killed: Vec<Killed> = holding
            .into_iter()
            .filter(|id| *id > 4)
            .filter_map(|id| {
                let name = names.get(&id).cloned().unwrap_or_default();
                // The desktop's shell: its windows let go of a folder being deleted anyway.
                if name.eq_ignore_ascii_case("explorer.exe") {
                    return None;
                }
                terminate(id).then_some(Killed { name, id })
            })
            .collect();
        killed.sort_by_key(|k| k.id);
        killed
    }

    /// Every process's id, with its executable's name.
    fn processes() -> HashMap<u32, String> {
        let mut found = HashMap::new();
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
            found.insert(entry.process_id, text(&entry.exe_file));
            // SAFETY: as above.
            more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
        }
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(snapshot) };
        found
    }

    /// Whether process `id` runs an executable, or has a `.dll` or `.node` loaded, from inside
    /// `folder`. False for a process it may not look into.
    fn modules_inside(id: u32, folder: &str) -> bool {
        // SAFETY: a snapshot of one process's modules, closed below.
        let snapshot =
            unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, id) };
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }
        // SAFETY: plain data, for which all zeroes is valid; `size` is set as the call asks.
        let mut entry: ModuleEntry = unsafe { std::mem::zeroed() };
        entry.size = size_of::<ModuleEntry>() as u32;
        let mut found = false;
        // SAFETY: `entry` is the size it says.
        let mut more = unsafe { Module32FirstW(snapshot, &mut entry) } != 0;
        while more && !found {
            found = inside(&text(&entry.exe_path), folder);
            // SAFETY: as above.
            more = unsafe { Module32NextW(snapshot, &mut entry) } != 0;
        }
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(snapshot) };
        found
    }

    /// The processes with a file or folder inside `folder` open, its current folder among them.
    fn handles_inside(folder: &str, me: u32) -> HashSet<u32> {
        let mut found = HashSet::new();
        let Some(table) = handle_table() else {
            return found;
        };
        // A file handle of this process's own tells which object type files are.
        let Ok(probe) = std::fs::File::open(std::env::current_exe().unwrap_or_default()) else {
            return found;
        };
        let probe = probe.as_raw_handle() as usize;
        let Some(file_type) = table
            .iter()
            .find(|h| h.process_id == me as usize && h.handle == probe)
            .map(|h| h.object_type_index)
        else {
            return found;
        };
        let mut processes: HashMap<usize, HANDLE> = HashMap::new();
        for entry in table.iter().filter(|h| h.object_type_index == file_type) {
            let id = entry.process_id;
            if id == me as usize || found.contains(&(id as u32)) {
                continue;
            }
            let process = *processes.entry(id).or_insert_with(|| {
                // SAFETY: opening a process by id; a null handle is checked below.
                unsafe { OpenProcess(PROCESS_DUP_HANDLE, 0, id as u32) }
            });
            if process.is_null() {
                continue;
            }
            if open_path(process, entry.handle).is_some_and(|p| inside(&p, folder)) {
                found.insert(id as u32);
            }
        }
        for process in processes.into_values().filter(|p| !p.is_null()) {
            // SAFETY: opened above, closed once.
            unsafe { CloseHandle(process) };
        }
        found
    }

    /// The path of a disk file or folder that `process` holds as `handle`. Pipes and the like
    /// are passed over before their name is asked, which may never answer for them.
    fn open_path(process: HANDLE, handle: usize) -> Option<String> {
        let mut copy: HANDLE = std::ptr::null_mut();
        // SAFETY: copies a handle of another process into this one, closed below.
        let duplicated = unsafe {
            DuplicateHandle(
                process,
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
        let mut path = None;
        // SAFETY: `copy` is a handle of this process.
        if unsafe { GetFileType(copy) } == FILE_TYPE_DISK {
            let mut buffer = vec![0u16; 1024];
            // SAFETY: `buffer` holds as many characters as said.
            let len = unsafe {
                GetFinalPathNameByHandleW(copy, buffer.as_mut_ptr(), buffer.len() as u32, 0)
            } as usize;
            if len > 0 && len < buffer.len() {
                path = Some(String::from_utf16_lossy(&buffer[..len]));
            }
        }
        // SAFETY: duplicated above, closed once.
        unsafe { CloseHandle(copy) };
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
            if start + count * size > buffer.len() {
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

    /// Kills process `id` and waits a little for it to go: whether it was killed.
    fn terminate(id: u32) -> bool {
        // SAFETY: opening a process by id; a null handle is checked below.
        let process = unsafe { OpenProcess(PROCESS_TERMINATE | SYNCHRONIZE, 0, id) };
        if process.is_null() {
            return false;
        }
        // SAFETY: `process` was opened above with the access both calls need.
        let killed = unsafe { TerminateProcess(process, 1) } != 0;
        if killed {
            // SAFETY: as above.
            unsafe { WaitForSingleObject(process, 5000) };
        }
        // SAFETY: opened above, closed once.
        unsafe { CloseHandle(process) };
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
    }

    #[test]
    fn killed_programs_are_listed_tersely() {
        let killed = [
            Killed {
                name: "node.exe".into(),
                id: 5678,
            },
            Killed {
                name: "Code.exe".into(),
                id: 1234,
            },
        ];
        assert_eq!(list(&killed), "node.exe (5678), Code.exe (1234)");
    }
}
