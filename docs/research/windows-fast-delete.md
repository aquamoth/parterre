# Deleting a large worktree on Windows much faster

Research note for [#463](https://github.com/aquamoth/parterre/issues/463), under the map
[#455](https://github.com/aquamoth/parterre/issues/455): *can deleting a large worktree's files
on Windows (tens of thousands of small files under `node_modules`, `bin` and `obj`) be made an
order of magnitude faster than deleting file by file? If not, can the user's wait be?*

The starting point is [#457](https://github.com/aquamoth/parterre/issues/457). On Windows 11 with
Defender real-time protection on:
- `git worktree remove` costs about 130–145 µs per file, on one thread.
- `rmdir /s /q` is no faster.
- 16 threads reach 2.0× for one worktree and 2.6× for a group of 3.
- MsMpEng used 1.2–2.5 cores during every delete.

Sources are Microsoft Learn, the source of the tools named, and git's own tests. A statement that
is my own conclusion is marked **(derived)**. A statement I could not check is marked
**(unverified)**. Nothing here was measured for this note; §7 lists what Trustfall-mini should
measure.

## TL;DR

- **No delete API gets 10×.** Every way to delete a file on Windows opens it, sets its
  disposition and closes it (§1). The ways differ in path parsing, read-only handling and pending
  deletes, not in that open. Defender sees each open. The per-file floor is Windows' and
  Defender's, and `rmdir /s /q` already shows it.
- **Only admin-level choices lower Defender's share** (§2):
  - **Dev Drive with performance mode:** a separate volume, made by an admin. Microsoft claims up to
    30% on builds.
  - **Exclusions:** need an elevated session, and every one is "a protection gap".

  Neither is parterre's to make for the user.
- **No API drops a non-empty folder at once** (§3):
  - `RemoveDirectoryW` and delete-at-reboot both need an empty folder, and delete-at-reboot needs
    admin.
  - Removing a junction removes only the link; the files stay where they are.
  - Volume Shadow Copy only adds copy-on-write work.
- **The wait can be cut by an order of magnitude: rename the folder aside, then delete it in the
  background** (§4).
  - A rename on the same volume touches one entry, however many files are below it **(derived)**.
  - git itself tests `git worktree remove` on a worktree that was moved away. It removes only the
    admin folder.
  - VS Code, pnpm and Bazel delete this way.
  - The cost is leftovers after a crash or quit, and failures that come late.

  The map [#455](https://github.com/aquamoth/parterre/issues/455) puts deleting in the background
  out of its scope, so this would be a fresh effort.
- **Within the map's scope, threads are the lever** (§5): 2–2.6× measured, with a handle-relative
  walk that never follows a reparse point.

## 1. Delete APIs and what each saves per file

Every option below makes the same three steps per file: an open, a set-disposition and a close.

| API | What it does | What it saves over git's delete |
|---|---|---|
| `DeleteFileW` (git for Windows) | Opens the path, sets the disposition, closes it; "marks a file for deletion on close" ([DeleteFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-deletefilew)) | Baseline |
| `NtSetInformationFile(FileDispositionInformationEx)` with `POSIX_SEMANTICS \| IGNORE_READONLY_ATTRIBUTE`, on a handle opened relative to its folder's (Rust std) | The name goes "from the visible namespace as soon as the POSIX delete handle has been closed" ([FILE_DISPOSITION_INFORMATION_EX](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntddk/ns-ntddk-_file_disposition_information_ex)). Read-only files go without a `chmod` | Path parsing from the root; a folder is empty as soon as its files are gone, so there are no `DIR_NOT_EMPTY` retries; one extra open and set per read-only file **(derived)** |
| `NtDeleteFile` / `ZwDeleteFile` | "deletes the specified file" ([ZwDeleteFile](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/content/ntifs/nf-ntifs-zwdeletefile)). It takes an `OBJECT_ATTRIBUTES`, so the kernel still opens the file | One user–kernel round trip; the open is still there **(derived)** |
| `CreateFileW(FILE_FLAG_DELETE_ON_CLOSE)` | "deleted immediately after all of its handles are closed" ([CreateFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew)). It affects a link's target unless `FILE_FLAG_OPEN_REPARSE_POINT` is set | Nothing over the above; it is easy to get wrong with links |
| `robocopy <empty> <dir> /MIR /MT:n` | `/MIR` is "/e plus /purge"; `/MT` defaults to 8 threads ([robocopy](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/robocopy)) | The same as threads (§5). How `/PURGE` treats a junction in the destination isn't documented **(unverified)** |

What the tools do:

- **git** walks with `opendir`/`readdir` and `lstat`, and deletes each entry with `unlink` and
  `rmdir` on its full path. It has no retries (`dir.c`, `remove_dir_recurse`).
  - Git for Windows' `mingw_unlink` calls `DeleteFileW`. On failure it does `_wchmod(…, 0666)`
    ("read-only files cannot be removed") and retries, sleeping `{ 0, 1, 10, 20, 40 }` ms. It
    then asks the user, but only on a terminal (`compat/mingw.c`).
  - `mingw_rmdir` refuses a symlink, because `RemoveDirectoryW` "would otherwise remove the
    target".
- **Rust std's `remove_dir_all`** on Windows
  ([`library/std/src/sys/fs/windows/remove_dir_all.rs`](https://github.com/rust-lang/rust/blob/master/library/std/src/sys/fs/windows/remove_dir_all.rs)):
  - Opens every child with `NtOpenFile` relative to its parent's handle, with
    `FILE_OPEN_REPARSE_POINT` and `OBJ_DONT_REPARSE`. The comment says this "ensures that we
    haven't been tricked into following a symlink".
  - Enumerates with `GetFileInformationByHandleEx(FileIdBothDirectoryInfo)`.
  - Deletes by handle with `FILE_DISPOSITION_FLAG_DELETE | POSIX_SEMANTICS |
    IGNORE_READONLY_ATTRIBUTE`, "supported for Windows 10 1607 (aka RS1) and later". It falls back
    to plain `FileDispositionInfo` on FAT32 and the like.
  - Runs on one thread. It retries up to 50 times with `yield_now`, on `DIR_NOT_EMPTY` and
    `SHARING_VIOLATION`.

  Parterre already uses it for what git leaves behind (`worktree_folder.rs`, `remove_left_behind`,
  #449).
- **The `remove_dir_all` crate** 1.0 deletes by handle in the same way
  ([`src/_impl/win.rs`](https://docs.rs/crate/remove_dir_all/latest/source/src/_impl/win.rs)).
  - Its opt-in `parallel` feature runs `par_bridge()` over each folder's entries.
  - Why: deletion is slow "when high syscall latency is occurring, such as on Windows", and even
    "file handle closing (yes, that can block)"
    ([`src/lib.rs`](https://docs.rs/crate/remove_dir_all/latest/source/src/lib.rs)).

Whether `DeleteFileW` itself uses POSIX semantics on current Windows: its page says "the use of
POSIX delete causes the file to be deleted while handles remain open", but Microsoft doesn't
document from which build `DeleteFileW` does this by default **(unverified)**. It doesn't matter
much here, because #457 measured git's `DeleteFileW` and Rust std's handle-relative POSIX delete
at about the same cost per thread.

**Conclusion (derived):** the API choice is worth a few percent and some correctness (read-only
files, reserved names like `NUL`, never following a link). It is not worth 10×, because the open
that Defender inspects is in every one of them.

## 2. Defender, and what lowers its cost

### What Microsoft documents
- **Synchronous real-time protection:** "Opening a file initiates a real-time protection scan".
  Performance mode is "Open now, scan later"
  ([performance mode](https://learn.microsoft.com/en-us/defender-endpoint/microsoft-defender-endpoint-antivirus-performance-mode)).
- **What `OnAccess` covers:** a file "opened, written, read, or modified"
  ([exclusions](https://learn.microsoft.com/en-us/defender-endpoint/configure-exclusions-microsoft-defender-antivirus)).
  No Defender page I found lists delete or rename as a trigger, or says whether an open for
  `DELETE` access alone is scanned **(unverified)**.
- **rustup's comments on Defender** (they are about writes): "Defender latency incurred on close
  calls", and "Defender: CPU limited, so more service points than cores brings no gain"
  ([`src/diskio/mod.rs`](https://github.com/rust-lang/rustup/blob/master/src/diskio/mod.rs)).
  That matches #457: threads stop helping at 8–16, while MsMpEng burns 1.2–2.5 cores.

### What lowers the cost

| Lever | Admin | What it does | Fit for parterre |
|---|---|---|---|
| **Dev Drive** ([docs](https://learn.microsoft.com/en-us/windows/dev-drive/)) | Yes: "Local administrator permissions"; "You must be a member of the Admin group to format" | A separate ReFS volume, at least 50 GB, Windows 11 22621.2338 or later. "Existing storage volumes cannot be converted"; C: can't be one. Only `WdFilter` stays attached by default | It is the user's choice of where to keep worktrees. Parterre can't make one |
| **Performance mode** (Dev Drive only) | Turned on by default on a trusted Dev Drive; otherwise `Set-MpPreference -PerformanceModeStatus Enabled` "as an administrator" | Defers the scan "until after the open file operation has completed". Microsoft calls it "significantly better protection than … folder exclusions" | The same: it comes with Dev Drive |
| **Folder, extension or process exclusion** ([exclusions](https://learn.microsoft.com/en-us/defender-endpoint/configure-exclusions-microsoft-defender-antivirus)) | Yes: PowerShell needs "an elevated PowerShell session"; managed devices set them by policy | A process exclusion "tells Microsoft Defender Antivirus to skip the files that the process opens" | "Every exclusion is a protection gap". Parterre must not ask for one or set one; a user or an admin may |
| `RealTimeScanDirection` ([Set-MpPreference](https://learn.microsoft.com/en-us/powershell/module/defender/set-mppreference)) | Yes **(derived)**: it changes a machine-wide setting | Incoming only, outgoing only, or both | It changes the user's security settings, so no |

Microsoft's numbers for Dev Drive:
- "Up to 30%" better build times with Dev Drive and performance mode together
  ([Windows Developer Blog, 2023-06-01](https://blogs.windows.com/windowsdeveloper/2023/06/01/dev-drive-performance-security-and-control-for-developers/)).
- About 25% for clone, build and restore
  ([Visual Studio blog](https://devblogs.microsoft.com/visualstudio/devdrive/)).

Neither measures deleting. Even if all of Defender's cost went away, the gain on deleting is
unknown until it is measured (§7).

**Conclusion (derived):** without changing the user's security settings or asking for admin,
nothing lowers Defender's cost per file. Threads spread it over more cores until MsMpEng is the
limit. A user who already works on a Dev Drive gets performance mode for free, and parterre needs
nothing for that.

## 3. Dropping a whole folder at once

- **No Win32 or NTFS call deletes a non-empty folder.**
  - `RemoveDirectoryW`: "This path must specify an empty directory"
    ([RemoveDirectoryW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-removedirectoryw)).
  - `MoveFileExW(MOVEFILE_DELAY_UNTIL_REBOOT)` deletes a folder "only if it is empty". It "can be
    used only if the process is in the context of a user who belongs to the administrators group"
    ([MoveFileExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-movefileexw)).
  - Every tool in §1 and §6 walks the tree.
  - The only O(1) drops are below the file system: formatting a volume, or detaching and deleting
    a VHD. Both need admin and a volume per worktree **(derived)**. They aren't an option.
- **Junctions and symlinks: removing one removes only the link.** `RemoveDirectoryW` "will remove
  the specified link regardless of whether the target directory is empty or not", and "the target
  directory itself is not affected"
  ([RemoveDirectoryW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-removedirectoryw)).
  `DeleteFileW` on a symbolic link deletes "the symbolic link …, not the target".
  - **For the user's idea:** if a worktree's `node_modules` were a junction into a shared store,
    deleting the worktree would be fast. But the files would stay in the store, and a store's
    cleanup is a per-file delete again **(derived)**.
  - **For parterre's safety:** a link inside a worktree must be deleted as a link and never
    walked. Rust std's walk does this (§1), and `remove_left_behind` refuses a worktree folder
    that is a link itself.
- **Volume Shadow Copy has no bearing, or makes deleting slower.** VSS is copy-on-write: "each
  block to be modified is read and then written to the volume's shadow copy storage area" before
  the change, and "if there are many changes, the copy-on-write method can become expensive"
  ([VSS](https://learn.microsoft.com/en-us/windows-server/storage/file-server/volume-shadow-copy-service)).
  - Deleting files changes MFT and index blocks, so a snapshot that exists adds work per delete
    **(derived)**.
  - VSS has no operation that removes files from the live volume.
  - Creating a snapshot needs admin **(unverified**: the pages don't say; `vssadmin` refuses
    unelevated in practice).
- **Rename aside on the same volume:** see §4.

## 4. Rename aside, then delete in the background

### How it works

1. **Rename the worktree folder aside.** Use `MoveFileExW` without `MOVEFILE_COPY_ALLOWED`: "When
   moving a directory, the destination must be on the same drive"
   ([MoveFileExW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-movefileexw)).
   A sibling of the worktree folder is always on the same volume; a folder in `%TEMP%` often
   isn't.
   - The rename changes one directory entry, whatever is below it, so it costs about as much as
     one file delete **(derived)**.
   - It doesn't follow links: it renames the folder itself. If the worktree folder is itself a
     junction, parterre already refuses it before this step.
2. **`git worktree remove <old path>` removes only the admin folder.** git's own test does exactly
   this ([`t/t2403-worktree-move.sh`](https://github.com/git/git/blob/master/t/t2403-worktree-move.sh),
   "remove missing worktree"): `mv to-be-gone gone && git worktree remove to-be-gone`.
   - `remove_worktree` validates with `WT_VALIDATE_WORKTREE_MISSING_OK`, and deletes the work tree
     only `if (file_exists(wt->path))` (`builtin/worktree.c`).
   - A locked worktree is not removed ("NOT remove missing-but-locked worktree", same test file).
     Parterre checks for a lock before this step anyway.
3. **Delete the aside folder on background threads,** with the handle-relative walk from §1.

The user waits for the lost-work check, the rename, the admin-folder removal and the branch
handling, about 1 s for a large worktree per #457, instead of 12.6 s. That is an order of
magnitude for the real CNet6 workload **(derived from #457's split; to be measured, §7)**.

### What it adds

- **A file held open stops the rename before anything is deleted.** Windows refuses to rename a
  folder while a file in its tree is open, with "access denied"
  ([python-dev, 2018](https://www.python.org/pipermail/python-dev/2018-July/154806.html);
  **(unverified** in Microsoft docs; test it, §7)). Today a file in use stops git halfway (#445).
  With the rename, nothing is deleted yet and the worktree stays whole: a better failure.
- **Where to put it.** rimraf avoids the parent folder for its per-entry moves: a parent "contains
  marked-for-deletion directory entries (which do not show up in readdir)" and "will often fail
  with EBUSY"
  ([`src/default-tmp.ts`](https://github.com/isaacs/rimraf/blob/main/src/default-tmp.ts)). Instead
  it uses `%TEMP%` when that is on the same drive, then `<root>\temp`, then the root.
  - With one rename per worktree, into a name nothing else uses, that risk is small **(derived)**.
  - **The catch with a sibling:** the parent may itself be inside a working tree, such as worktrees
    kept in the main checkout's folder. git would then list the aside folder as untracked until it
    is gone.
  - **The alternative:** a folder under the repository's common git dir, such as
    `.git/parterre-trash/<id>`. git ignores it there. Use it when it is on the worktree's volume
    (the rename fails with "not same device" otherwise), and fall back to a sibling with a
    recognisable name **(derived)**.

### Leftovers and late failures

- **Crash or quit.** The aside folder stays on disk.
  - VS Code and pnpm ignore background errors outright (§6).
  - Bazel's `AsynchronousTreeDeleter` has no clean-up of earlier runs' trash in that file
    ([source](https://github.com/bazelbuild/bazel/blob/master/src/main/java/com/google/devtools/build/lib/sandbox/AsynchronousTreeDeleter.java)).
  - remove_dir_all 0.5 set `FILE_FLAG_DELETE_ON_CLOSE` on what it moved, so that "Windows will
    always delete the file when the handle closes" if the process dies
    ([`src/fs.rs`, 0.5.3](https://docs.rs/crate/remove_dir_all/0.5.3/source/src/fs.rs)). That
    works only per file, so it doesn't fit a whole tree **(derived)**.

  For parterre, the robust form is to keep the aside folders in one known place per repository
  (or a list in parterre's state), and to resume deleting them at the next start or the next
  open of that repository **(derived)**.
- **Quitting while a delete runs.** Either wait, saying what is left, or quit and resume later.
  Resuming is safe, because the folder no longer belongs to any worktree **(derived)**.
- **Failures that come late.** A file in the aside folder that something opened after the rename
  (Explorer, an indexer, Defender) fails to delete after the user was told the worktree is gone.
  - Retry it, and retry again at the next start.
  - Report it only if it persists, as a folder left behind, the way #449 reports one **(derived)**.
- **Disk space** comes back as late as before; only the wait is shorter.

## 5. Threads, within the map's scope

#457 measured 2.0× (one worktree) and 2.6× (a group of 3) at N=16, with N=8 close behind, and
Defender as the limit. To do it safely, give each thread a folder handle and do what Rust std's walk
does:
- `NtOpenFile` relative to the parent, with `FILE_OPEN_REPARSE_POINT` and `OBJ_DONT_REPARSE`;
- delete by handle with POSIX semantics;
- never descend into a reparse point.

The `remove_dir_all` crate's `parallel` feature does this with rayon, per folder (§1). Robocopy
`/MIR /MT` is the same idea in another process, and it is undocumented on junctions in the
destination, so it isn't worth taking **(derived)**.

## 6. What other tools do

| Tool | What it does | Source |
|---|---|---|
| **git** (`worktree remove`) | Single-threaded walk; `unlink` by full path. git for Windows adds a `chmod` and retries with sleeps | `dir.c`, `builtin/worktree.c`, `compat/mingw.c` |
| **VS Code**, deleting from the explorer without trash | `rimraf(…, RimRafMode.MOVE)`: "first moves the file/folder into a temp directory and then deletes that without waiting for it". The move goes to `os.tmpdir()`, or a sibling for atomic deletes. A failed rename (another volume) falls back to a delete that is awaited. Background errors are ignored | [`src/vs/base/node/pfs.ts`](https://github.com/microsoft/vscode/blob/main/src/vs/base/node/pfs.ts), [`diskFileSystemProvider.ts`](https://github.com/microsoft/vscode/blob/main/src/vs/platform/files/node/diskFileSystemProvider.ts) |
| **VS Code's git extension**, deleting a worktree | Runs `git worktree remove [--force] <path>` and waits for it. On "contains modified or untracked files" it asks before `--force` | [`extensions/git/src/git.ts`](https://github.com/microsoft/vscode/blob/main/extensions/git/src/git.ts) |
| **rimraf** (npm) on Windows | Removes files, then folders in a second sweep. `EBUSY`/`EMFILE` back off (10 retries, ×1.2, at most 200 ms). On `ENOTEMPTY` it falls back to move-remove, renaming each entry to a temp name on the same drive and then deleting it. Async siblings run in parallel with `Promise.all`. Its own header: "move then remove" is "2-10 times slower, and just as unreliable" | [`src/rimraf-windows.ts`](https://github.com/isaacs/rimraf/blob/main/src/rimraf-windows.ts), [`src/rimraf-move-remove.ts`](https://github.com/isaacs/rimraf/blob/main/src/rimraf-move-remove.ts), [README](https://github.com/isaacs/rimraf/blob/main/README.md) |
| **pnpm** (`rename-overwrite`) | Renames the target aside to a sibling `<path>_<pid>_<random>`, moves the new one in, then deletes the old one without waiting (`rimraf(temp).catch(() => {})`) | [`rename-overwrite/index.js`](https://github.com/zkochan/packages/blob/main/rename-overwrite/index.js) |
| **Bazel**, sandbox trees | `AsynchronousTreeDeleter`: renames into a trash base, then deletes on one background thread. If the rename fails it deletes synchronously. When 256 trees are waiting, the caller deletes its own synchronously. `--expunge_async` expunges "in the background" | [source](https://github.com/bazelbuild/bazel/blob/master/src/main/java/com/google/devtools/build/lib/sandbox/AsynchronousTreeDeleter.java), [user manual](https://bazel.build/docs/user-manual) |
| **Rust std**, `remove_dir_all` | Handle-relative, POSIX delete, never follows reparse points, one thread | §1 |
| **`remove_dir_all` crate** 1.0 | The same, plus optional rayon threads. Version 0.5 renamed every entry before deleting it, because Windows deletes are "scheduled" | §1, §4 |

Other git clients (Fork, GitKraken, Sourcetree, Visual Studio, JetBrains IDEs) are closed source;
what they do when they delete a worktree isn't checked **(unverified)**. The one open-source git
client checked, VS Code's, waits for `git worktree remove`.

## 7. To measure on Trustfall-mini

These are the numbers that would settle the choice, with #457's workloads A and B:
1. **Rename aside:** the rename and `git worktree remove` on the moved-away path, for workload B.
   The expectation is well under 1 s.
2. **Rename with a file open:** a file under `node_modules` held open without `FILE_SHARE_DELETE`.
   Expected: access denied, and nothing changed.
3. **Defender's floor:** single-thread and N=16 deletes with real-time protection off, on the test
   machine only. This says what Dev Drive or an exclusion could ever give.
4. **What Defender scans during a delete:** `New-MpPerformanceRecording` (elevated) around a
   delete, then `Get-MpPerformanceReport -TopFiles`
   ([performance analyzer](https://learn.microsoft.com/en-us/defender-endpoint/tune-performance-defender-antivirus)).
   This shows whether opens for delete are scanned at all, or whether the cost lies elsewhere.
5. **Background delete:** the threaded delete running after the rename, to check that it doesn't
   slow parterre's reload and that a group of 3 overlaps well.

## Options

| Option | User's wait vs today | Admin | Safe for parterre | Used by |
|---|---|---|---|---|
| Per-path `DeleteFileW` (git) | 1× | No | Doesn't follow links (`lstat`, `mingw_rmdir` refuses symlinks) | git |
| Handle-relative POSIX delete, one thread | ≈1× | No | Yes: `OPEN_REPARSE_POINT`, `OBJ_DONT_REPARSE`, by handle | Rust std; parterre's `remove_left_behind` |
| `NtDeleteFile` / `DELETE_ON_CLOSE` | ≈1× | No | Only with `OPEN_REPARSE_POINT`; by path | – |
| **Handle-relative delete on 8–16 threads** | **2.0–2.6× (measured)** | No | Yes, as above | `remove_dir_all` crate (`parallel`), rimraf (async) |
| `robocopy /MIR /MT` from an empty folder | ≤ threads (unmeasured) | No | Undocumented on junctions in the destination | Folk advice |
| Dev Drive with performance mode | Unknown for deletes; up to 30% on builds | Yes, and a separate volume | Not parterre's to set up | Microsoft, for dev workloads |
| Defender exclusion (folder or process) | Unknown; at most the Defender share | Yes | A security gap; never parterre's to set | Admins |
| Removing a junction | O(1), but deletes no files | No (junction) | Removes the link only | – |
| Volume Shadow Copy | None, or slower | Yes | – | – |
| Delete at reboot | Empty folders only | Yes | – | – |
| **Rename aside, then delete in the background** | **About 10× shorter wait** (≈1 s vs 12.6 s, derived) | No | Yes: the rename doesn't follow links, the background walk is the safe one, and an open file stops it before anything is deleted | VS Code, pnpm, Bazel |

## Recommendation

- **Deleting itself can't be made 10× faster** on a user's ordinary volume without admin rights or
  weaker security. Defender's cost per opened file is the floor, and threads reach it at 8–16.
- **For the map's PR** (#455, #458): parterre deletes the worktree's files itself on 8–16 threads,
  with Rust std's handle-relative, reparse-point-safe walk. Then `git worktree remove` cleans up
  what is left. That gives the measured 2–2.6×.
- **For an order of magnitude in the user's wait:** rename the worktree aside and let
  `git worktree remove` drop the admin folder (git tests this path). Then delete the aside folder
  on those same threads in the background, resuming at the next start.
  - It also turns "a file in use" from a half-deleted worktree into a refusal up front.
  - The map puts deleting in the background out of scope, so it needs its own issue and decision:
    where the aside folder lives, quitting while it runs, and how a late failure is reported.
- **Measure §7 (1)–(4) on Trustfall-mini first.** Item 3 bounds what any Defender-side lever could
  give. Item 2 confirms the safety claim the rename-aside design rests on.
