mod common;

use std::path::{Path, PathBuf};

use common::{TestRepo, done, execute, failed, git_fails, git_in, oid, read_text, rev, warning};
use parterre_core::Oid;
use parterre_core::branches::{
    Action, AddWorktree, At, Branches, Catalog, Checkout, GitOperation, Outcome, Progress, Warning,
};

/// A repository with one file committed, and a folder outside it for worktrees.
fn repository() -> (TestRepo, tempfile::TempDir, Oid) {
    let mut r = TestRepo::new();
    r.write("file", b"base\n");
    let base = oid(&r.commit_all("base"));
    (r, tempfile::tempdir().unwrap(), base)
}

/// Adds a worktree `name` in `others` with git itself. `args` follow its folder: options
/// (`-b topic`, `--detach`) and the commit to check out, as git takes them in any order.
fn worktree(r: &TestRepo, others: &Path, name: &str, args: &[&str]) -> PathBuf {
    let path = others.join(name);
    let folder = path.to_string_lossy().into_owned();
    let mut command = vec!["worktree", "add", "-q", folder.as_str()];
    command.extend(args);
    r.git(&command);
    path
}

/// An empty commit in the worktree at `path`.
fn commit_in(path: &Path, message: &str) -> Oid {
    git_in(path, &["commit", "-q", "--allow-empty", "-m", message]);
    oid(&git_in(path, &["rev-parse", "HEAD"]))
}

/// A worktree `rebasing` in `others`, its branch `side` stopped on a conflict rebasing onto
/// `main`; returns its folder and `side`'s commit.
fn stopped_rebase(r: &mut TestRepo, others: &Path) -> (PathBuf, String) {
    r.git(&["branch", "side"]);
    r.write("file", b"main\n");
    r.commit_all("main change");
    let wt = worktree(r, others, "rebasing", &["side"]);
    std::fs::write(wt.join("file"), "side\n").unwrap();
    git_in(&wt, &["commit", "-qam", "side change"]);
    let side = git_in(&wt, &["rev-parse", "HEAD"]);
    git_fails(&wt, &["rebase", "main"]);
    (wt, side)
}

/// A submodule in the worktree at `path`, committed: git then refuses `worktree remove` without
/// `--force`, though nothing parterre counts as lost work is there.
fn add_submodule(path: &Path) -> TestRepo {
    let sub = TestRepo::new();
    sub.git(&["commit", "-q", "--allow-empty", "-m", "sub"]);
    git_in(
        path,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub.path().to_string_lossy(),
            "sub",
        ],
    );
    git_in(path, &["commit", "-qm", "add a submodule"]);
    sub
}

/// Keeps parterre from moving the worktree at `path` aside (#464), which it never does to one
/// with a `.gitmodules`: git deletes it in place, and what it leaves is parterre's to explain.
/// The file is untracked, so the deletion is forced, as the files these tests add make it.
fn deleted_in_place(path: &Path) {
    std::fs::write(path.join(".gitmodules"), "").unwrap();
}

/// `r`'s trash, emptied in the background: whether it is gone within a few seconds.
fn trash_emptied(r: &TestRepo) -> bool {
    let trash = r.path().join(".git").join("parterre-trash");
    (0..200).any(|_| {
        let gone = !trash.exists();
        if !gone {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        gone
    })
}

/// Holds `r`'s trash as its emptier does, so that what a deletion moves there stays to be
/// looked at: moved aside, and not deleted in place.
fn trash_held(r: &TestRepo) -> std::fs::File {
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(r.path().join(".git").join("parterre-trash.lock"))
        .unwrap();
    lock.lock().unwrap();
    lock
}

/// The one entry in `r`'s trash, `held` by [`trash_held`], that the worktree `name` was moved
/// to; then, let go of, the trash emptied.
fn moved_aside(r: &TestRepo, held: std::fs::File, name: &str, each: impl Fn(&Path)) {
    let common = r.path().join(".git");
    let entries: Vec<PathBuf> = std::fs::read_dir(common.join("parterre-trash"))
        .expect("a trash")
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    let entry = std::fs::canonicalize(&entries[0]).unwrap();
    let file_name = entry.file_name().unwrap().to_string_lossy().into_owned();
    assert!(file_name.starts_with(&format!("{name}-")), "{file_name}");
    each(&entry);
    drop(held);
    // A git another test starts meanwhile may hold a copy of the lock a moment, until it runs:
    // emptied again until the trash is gone.
    let trash = common.join("parterre-trash");
    let emptied = (0..200).any(|_| {
        parterre_core::trash::empty_now(&common);
        let gone = !trash.exists();
        if !gone {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        gone
    });
    assert!(emptied, "the trash is emptied");
}

/// The worktree's path as the catalogue lists it, as the menus pass it on.
fn listed(r: &TestRepo, name: &str) -> PathBuf {
    Catalog::load(r.path())
        .unwrap()
        .worktrees
        .into_iter()
        .find(|w| w.name() == name)
        .unwrap_or_else(|| panic!("no worktree {name}"))
        .path
}

fn deletion(r: &TestRepo, name: &str) -> Action {
    deletions(r, &[name])
}

fn deletions(r: &TestRepo, names: &[&str]) -> Action {
    Action::DeleteWorktrees {
        paths: names.iter().map(|n| listed(r, n)).collect(),
        branches: false,
    }
}

fn with_branches(action: Action) -> Action {
    match action {
        Action::DeleteWorktrees { paths, .. } => Action::DeleteWorktrees {
            paths,
            branches: true,
        },
        other => panic!("not a worktree deletion: {other:?}"),
    }
}

fn branch_exists(r: &TestRepo, name: &str) -> bool {
    !r.git(&["branch", "--list", name]).is_empty()
}

fn registered(r: &TestRepo, name: &str) -> bool {
    Catalog::load(r.path())
        .unwrap()
        .worktrees
        .iter()
        .any(|w| w.name() == name)
}

fn add(start: Oid, path: PathBuf, checkout: Checkout) -> Action {
    Action::AddWorktree(AddWorktree {
        start,
        path,
        checkout,
    })
}

#[test]
fn the_catalogue_lists_every_worktree_with_its_state() {
    let (r, others, _) = repository();
    let locked = worktree(&r, others.path(), "locked", &["-b", "l"]);
    r.git(&[
        "worktree",
        "lock",
        "--reason",
        "on a USB stick",
        &locked.to_string_lossy(),
    ]);
    let busy = worktree(&r, others.path(), "busy", &["-b", "b"]);
    std::fs::write(busy.join("file"), "busy\n").unwrap();
    git_in(&busy, &["commit", "-qam", "busy"]);
    git_in(&busy, &["bisect", "start"]);
    let gone = worktree(&r, others.path(), "gone", &["--detach"]);
    std::fs::remove_dir_all(&gone).unwrap();
    let catalog = Catalog::load(r.path()).unwrap();
    let by = |name: &str| catalog.worktrees.iter().find(|w| w.name() == name).unwrap();
    let main = &catalog.worktrees[0];
    assert!(main.main && main.open);
    assert_eq!(main.branch.as_deref(), Some("main"));
    assert_eq!(by("locked").locked.as_deref(), Some("on a USB stick"));
    assert!(!by("locked").main && !by("locked").open);
    assert_eq!(by("busy").in_progress, Some(GitOperation::Bisect));
    assert!(by("gone").missing);
    assert_eq!(by("gone").branch, None);
}

#[test]
fn a_rebase_stopped_on_a_conflict_is_an_operation_in_progress() {
    let (mut r, others, _) = repository();
    stopped_rebase(&mut r, others.path());
    let catalog = Catalog::load(r.path()).unwrap();
    let w = catalog
        .worktrees
        .iter()
        .find(|w| w.name() == "rebasing")
        .unwrap();
    assert_eq!(w.in_progress, Some(GitOperation::Rebase));
    // The branch being rebased still counts as checked out there.
    assert!(catalog.occupied.contains_key("side"));
    let rebasing = w.rebasing.clone().expect("the stopped rebase");
    assert_eq!(rebasing.branch.as_deref(), Some("side"));
    assert_eq!(rebasing.onto, Some(rev(&r, "main")));
    assert_eq!((rebasing.done, rebasing.total), (1, 1));
}

#[test]
fn deleting_a_worktree_with_a_rebase_in_progress_warns_then_ends_it() {
    let (mut r, others, _) = repository();
    let (wt, side) = stopped_rebase(&mut r, others.path());
    // The conflicted file is lost work, so it asks first.
    let w = warning(execute(&r, deletion(&r, "rebasing"), None));
    assert!(
        w.deletions[0].files.iter().any(|f| f == "file"),
        "{:?}",
        w.deletions[0].files
    );
    assert!(wt.join("file").exists());
    done(execute(&r, deletion(&r, "rebasing"), Some(&w)));
    assert!(!wt.exists());
    // The rebase is gone with it, and the branch is where it was, free again.
    assert_eq!(r.git(&["rev-parse", "side"]), side);
    let catalog = Catalog::load(r.path()).unwrap();
    assert!(!catalog.occupied.contains_key("side"));
    assert!(catalog.worktrees.iter().all(|w| w.in_progress.is_none()));
}

#[test]
fn adding_a_worktree_with_a_new_branch_starts_it_at_the_commit() {
    let (mut r, others, base) = repository();
    r.commit("later");
    let path = others.path().join("topic");
    let action = add(
        base,
        path.clone(),
        Checkout::New {
            name: "topic".into(),
            track: None,
        },
    );
    done(execute(&r, action, None));
    assert_eq!(git_in(&path, &["branch", "--show-current"]), "topic");
    assert_eq!(git_in(&path, &["rev-parse", "HEAD"]), base.to_hex());
    assert_eq!(read_text(&path.join("file")), "base\n");
    assert!(!r.git(&["config", "--list"]).contains("branch.topic."));
    assert_eq!(r.git(&["branch", "--show-current"]), "main");
}

#[test]
fn a_new_branch_can_track_a_fetched_or_future_upstream() {
    let (r, others, base) = repository();
    r.git(&["remote", "add", "origin", "https://example.invalid/r"]);
    r.git(&["update-ref", "refs/remotes/origin/fetched", &base.to_hex()]);
    let fetched = others.path().join("fetched");
    done(execute(
        &r,
        add(
            base,
            fetched.clone(),
            Checkout::New {
                name: "fetched".into(),
                track: Some("origin/fetched".into()),
            },
        ),
        None,
    ));
    assert_eq!(
        git_in(&fetched, &["rev-parse", "--abbrev-ref", "@{upstream}"]),
        "origin/fetched"
    );
    done(execute(
        &r,
        add(
            base,
            others.path().join("future"),
            Checkout::New {
                name: "future".into(),
                track: Some("origin/not-yet".into()),
            },
        ),
        None,
    ));
    assert_eq!(r.git(&["config", "branch.future.remote"]), "origin");
    assert_eq!(
        r.git(&["config", "branch.future.merge"]),
        "refs/heads/not-yet"
    );
}

#[test]
fn adding_a_worktree_for_an_existing_free_branch_checks_it_out_there() {
    let (r, others, base) = repository();
    r.git(&["branch", "free"]);
    let path = others.path().join("free");
    done(execute(
        &r,
        add(base, path.clone(), Checkout::Existing("free".into())),
        None,
    ));
    assert_eq!(git_in(&path, &["branch", "--show-current"]), "free");
}

#[test]
fn an_existing_branch_that_moved_or_is_checked_out_is_refused_before_git_runs() {
    let (mut r, others, base) = repository();
    r.git(&["branch", "moved"]);
    worktree(&r, others.path(), "holder", &["-b", "held"]);
    r.checkout("moved");
    r.commit("moved on");
    r.checkout("main");
    for (branch, path) in [("moved", "a"), ("held", "b"), ("main", "c")] {
        let path = others.path().join(path);
        let out = execute(
            &r,
            add(base, path.clone(), Checkout::Existing(branch.into())),
            None,
        );
        match out {
            Outcome::Failed { report, .. } => assert!(report.steps.is_empty(), "{branch}"),
            other => panic!("{branch}: {other:?}"),
        }
        assert!(!path.exists(), "{branch}");
    }
}

#[test]
fn adding_a_detached_worktree_checks_out_the_commit() {
    let (mut r, others, base) = repository();
    r.commit("later");
    let path = others.path().join("inspect");
    done(execute(
        &r,
        add(base, path.clone(), Checkout::Detached),
        None,
    ));
    assert_eq!(git_in(&path, &["rev-parse", "HEAD"]), base.to_hex());
    assert_eq!(git_in(&path, &["branch", "--show-current"]), "");
}

#[test]
fn a_folder_with_something_in_it_is_never_used() {
    let (r, others, base) = repository();
    let path = others.path().join("taken");
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("keep.txt"), "mine").unwrap();
    let error = failed(execute(
        &r,
        add(
            base,
            path.clone(),
            Checkout::New {
                name: "x".into(),
                track: None,
            },
        ),
        None,
    ));
    assert!(error.contains("already exists"), "{error}");
    assert_eq!(std::fs::read(path.join("keep.txt")).unwrap(), b"mine");
    assert!(r.git(&["branch", "--list", "x"]).is_empty());
}

#[test]
fn an_empty_folder_is_used() {
    let (r, others, base) = repository();
    let path = others.path().join("empty");
    std::fs::create_dir(&path).unwrap();
    done(execute(
        &r,
        add(base, path.clone(), Checkout::Detached),
        None,
    ));
    assert!(path.join("file").exists());
}

#[test]
fn an_invalid_or_taken_branch_name_is_refused() {
    let (r, others, base) = repository();
    for name in ["bad..name", "main"] {
        let path = others.path().join("x");
        let out = execute(
            &r,
            add(
                base,
                path.clone(),
                Checkout::New {
                    name: name.into(),
                    track: None,
                },
            ),
            None,
        );
        assert!(matches!(out, Outcome::Failed { .. }), "{name}: {out:?}");
        assert!(!path.exists());
    }
}

#[test]
fn the_commands_shown_are_the_ones_run() {
    let (r, others, base) = repository();
    let catalog = Catalog::load(r.path()).unwrap();
    let path = others.path().join("w");
    let p = path.to_string_lossy().into_owned();
    let commands =
        |checkout| Branches::commands(&catalog, &add(base, path.clone(), checkout)).unwrap();
    assert_eq!(
        commands(Checkout::Detached),
        vec![vec![
            "worktree",
            "add",
            "--detach",
            "--",
            &p,
            &base.to_hex()
        ]]
    );
    assert_eq!(
        commands(Checkout::Existing("main".into())),
        vec![vec!["worktree", "add", "--", &p, "main"]]
    );
    assert_eq!(
        commands(Checkout::New {
            name: "n".into(),
            track: None
        }),
        vec![vec![
            "worktree",
            "add",
            "--no-track",
            "-b",
            "n",
            "--",
            &p,
            &base.to_hex()
        ]]
    );
}

#[test]
fn a_worktree_that_loses_nothing_is_confirmed_then_deleted_keeping_its_branch() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "clean", &["-b", "clean"]);
    let action = deletion(&r, "clean");
    let confirm = warning(execute(&r, action.clone(), None));
    assert!(confirm.is_confirmation());
    assert!(path.exists(), "asking deletes nothing");
    assert!(!confirm.changed);
    assert_eq!(confirm.commands[0][..2], ["worktree", "remove"]);
    assert!(!confirm.commands[0].contains(&"--force".to_owned()));
    done(execute(&r, action, Some(&confirm)));
    assert!(!path.exists());
    assert!(!registered(&r, "clean"));
    assert_eq!(r.git(&["branch", "--list", "clean"]), "clean");
}

/// The folder is moved aside, git finds it gone, and its files go in the background (#464).
#[test]
fn a_worktree_is_moved_aside_and_its_files_deleted_after() {
    let (mut r, others, _) = repository();
    r.write(".gitignore", b"node_modules/\n");
    r.commit_all("ignore");
    let path = worktree(&r, others.path(), "big", &["-b", "big"]);
    for p in 0..20 {
        let lib = path.join(format!("node_modules/p{p}/lib"));
        std::fs::create_dir_all(&lib).unwrap();
        for f in 0..20 {
            std::fs::write(lib.join(format!("f{f}.js")), "x").unwrap();
        }
    }
    let action = deletion(&r, "big");
    let confirm = warning(execute(&r, action.clone(), None));
    assert!(confirm.is_confirmation());
    // Linux tells where a file still open now is: in the trash, moved there and not deleted in
    // place. Elsewhere one open would keep the folder where it is.
    #[cfg(target_os = "linux")]
    let open = std::fs::File::open(path.join("file")).unwrap();
    let held = trash_held(&r);
    let report = done(execute(&r, action, Some(&confirm)));
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let at = std::fs::read_link(format!("/proc/self/fd/{}", open.as_raw_fd())).unwrap();
        assert!(
            at.to_string_lossy().contains("parterre-trash"),
            "{}",
            at.display()
        );
    }
    assert!(!path.exists() && !registered(&r, "big"));
    let removed = report
        .steps
        .iter()
        .find(|s| {
            s.args
                .starts_with(&["worktree".to_owned(), "remove".to_owned()])
        })
        .expect("git worktree remove ran");
    assert!(removed.success, "{}", removed.output);
    assert!(report.attention.is_none());
    moved_aside(&r, held, "big", |entry| {
        assert!(entry.join("node_modules/p19/lib/f19.js").is_file());
    });
}

/// A repository checked in as a gitlink, with no `.gitmodules`, is a submodule to git, which
/// refuses to delete it without `--force`. Moved aside, git wouldn't know: it stays.
#[test]
fn a_repository_inside_without_gitmodules_is_left_to_git() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "w", &["-b", "w"]);
    let nested = TestRepo::new();
    nested.git(&["commit", "-q", "--allow-empty", "-m", "nested"]);
    let inside = path.join("nested");
    std::fs::rename(nested.path(), &inside).unwrap();
    git_in(&path, &["add", "nested"]);
    git_in(&path, &["commit", "-qm", "a gitlink"]);
    let action = deletion(&r, "w");
    let confirm = warning(execute(&r, action.clone(), None));
    assert!(
        confirm.is_confirmation(),
        "{:?}",
        confirm.deletions[0].files
    );
    match execute(&r, action, Some(&confirm)) {
        Outcome::Warning(again) => assert!(again.deletions[0].refusal.is_some()),
        other => panic!("{other:?}"),
    }
    assert!(inside.join(".git").exists() && registered(&r, "w"));
}

/// What a quit left in the trash goes when the repository is opened.
#[test]
fn the_trash_a_quit_left_is_emptied_when_the_repository_is_opened() {
    let (r, _others, _) = repository();
    // Halfway deleted when parterre quit: renamed as git had let go of it.
    let left = r.path().join(".git/parterre-trash/gone-1-2.gone/sub");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join("file"), "x").unwrap();
    let repo = parterre_core::git::load_repo(r.path()).unwrap();
    parterre_core::trash::empty_in_background(repo.common_dir());
    assert!(trash_emptied(&r));
}

/// A folder moved aside goes back when git keeps the worktree after all: here it can't delete
/// the administrative folder.
#[cfg(unix)]
#[test]
fn a_worktree_git_keeps_gets_its_folder_back() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "kept", &["-b", "kept"]);
    let action = deletion(&r, "kept");
    let confirm = warning(execute(&r, action.clone(), None));
    let admin = r.path().join(".git/worktrees/kept");
    let Some(_read_only) = ReadOnly::make(&admin) else {
        return;
    };
    let outcome = execute(&r, action, Some(&confirm));
    assert!(!matches!(outcome, Outcome::Done(_)), "{outcome:?}");
    assert!(path.join("file").exists() && registered(&r, "kept"));
    assert!(git_in(&path, &["status", "--porcelain"]).is_empty());
}

/// What changed after the confirmation is asked about, and the folder stays where it is.
#[test]
fn a_file_added_after_the_confirmation_keeps_the_worktree_where_it_is() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "w", &["-b", "w"]);
    let action = deletion(&r, "w");
    let confirm = warning(execute(&r, action.clone(), None));
    assert!(confirm.is_confirmation());
    std::fs::write(path.join("new"), "not lost\n").unwrap();
    let again = warning(execute(&r, action, Some(&confirm)));
    assert_eq!(again.deletions[0].files, ["new"]);
    assert!(path.join("new").exists() && registered(&r, "w"));
}

/// Windows moves no folder a program is in. Whatever is, a terminal or a compiler's server
/// nobody wants once its worktree goes, is named in the question and killed (#464, #465).
#[cfg(windows)]
#[test]
fn a_program_in_the_worktree_is_named_in_the_question_then_killed() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "busy", &["-b", "busy"]);
    let action = deletion(&r, "busy");
    let mut shell = std::process::Command::new("cmd")
        .args(["/d", "/c", "echo ready& pause"])
        .current_dir(&path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(shell.stdout.as_mut().unwrap()),
        &mut ready,
    )
    .unwrap();
    assert_eq!(ready.trim(), "ready");
    let confirm = warning(execute(&r, action.clone(), None));
    assert!(confirm.is_confirmation(), "a program loses no work");
    let named: Vec<u32> = confirm.deletions[0].programs.iter().map(|p| p.id).collect();
    assert_eq!(named, [shell.id()], "{:?}", confirm.deletions[0].programs);
    assert_eq!(confirm.deletions[0].programs[0].name, "cmd.exe");
    let held = trash_held(&r);
    let report = done(execute(&r, action, Some(&confirm)));
    let status = shell.wait().unwrap();
    assert!(!status.success(), "killed");
    assert!(!path.exists() && !registered(&r, "busy"));
    let attention = report.attention.expect("the killed are named");
    let shell = format!("busy: cmd.exe ({})", shell.id());
    assert!(attention.message.contains(&shell), "{}", attention.message);
    moved_aside(&r, held, "busy", |entry| {
        assert!(entry.join("file").is_file())
    });
}

/// A program with only a file open in the worktree isn't looked for by the question: a look
/// holds a copy of its handle a moment, and a file closed meanwhile isn't renamed until the copy
/// is, as git renames each object it writes. The deletion kills it all the same, and says so
/// (#465).
#[cfg(windows)]
#[test]
fn a_program_with_a_file_open_in_the_worktree_is_killed_but_not_named_in_the_question() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "writing", &["-b", "writing"]);
    let action = deletion(&r, "writing");
    // In the worktree only by the file it writes, untracked: the question asks about it.
    let log = path.join("log").display().to_string().replace('\'', "''");
    let open = format!(
        "$f = [IO.File]::Open('{log}', 'Create', 'Write', 'None'); 'ready'; [Console]::In.ReadLine()"
    );
    let mut writer = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &open])
        .current_dir(others.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(writer.stdout.as_mut().unwrap()),
        &mut ready,
    )
    .unwrap();
    assert_eq!(ready.trim(), "ready");
    let confirm = warning(execute(&r, action.clone(), None));
    assert!(
        confirm.deletions[0].programs.is_empty(),
        "{:?}",
        confirm.deletions[0].programs
    );
    let report = done(execute(&r, action, Some(&confirm)));
    assert!(!writer.wait().unwrap().success(), "killed");
    assert!(!path.exists() && !registered(&r, "writing"));
    let attention = report.attention.expect("the killed are named");
    let writer = format!("writing: powershell.exe ({})", writer.id());
    assert!(attention.message.contains(&writer), "{}", attention.message);
}

/// A program holding a worktree whose changes were approved may write more while it is waited
/// for and killed: what it wrote isn't deleted unasked, and the question is asked again (#465).
#[cfg(windows)]
#[test]
fn files_written_by_a_holder_meanwhile_stop_a_forced_deletion() {
    use std::io::Write as _;

    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "busy", &["-b", "busy"]);
    let action = deletion(&r, "busy");
    let quoted = |p: PathBuf| p.display().to_string().replace('\'', "''");
    let (log, late) = (quoted(path.join("log")), quoted(path.join("late")));
    let common = quoted(r.path().join(".git"));
    // Holds `log`, and once the deletion was let through and tries to move the worktree aside,
    // which makes the trash first, writes a file after another into it.
    let open = format!(
        "$f = [IO.File]::Open('{log}', 'Create', 'Write', 'None'); 'ready'; \
         [void][Console]::In.ReadLine(); \
         $w = New-Object IO.FileSystemWatcher '{common}', 'parterre-trash'; 'watching'; \
         [void]$w.WaitForChanged('Created', 60000); \
         for ($i = 0; ; $i++) {{ Set-Content -Path ('{late}-' + $i) -Value $i; Start-Sleep -Milliseconds 50 }}"
    );
    let mut writer = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &open])
        .current_dir(others.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = std::io::BufReader::new(writer.stdout.take().unwrap());
    let mut line = || {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut said, &mut line).unwrap();
        line.trim().to_owned()
    };
    assert_eq!(line(), "ready");
    let confirm = warning(execute(&r, action.clone(), None));
    assert_eq!(confirm.deletions[0].files, ["log"]);
    writeln!(writer.stdin.as_mut().unwrap(), "go").unwrap();
    assert_eq!(line(), "watching");
    let again = warning(execute(&r, action, Some(&confirm)));
    let _ = writer.kill();
    let _ = writer.wait();
    assert!(path.join("late-0").exists() && registered(&r, "busy"));
    assert!(
        again.deletions[0]
            .files
            .iter()
            .any(|f| f.starts_with("late-")),
        "{:?}",
        again.deletions[0].files
    );
}

/// A file named `NUL` goes with the rest of a worktree moved aside: by the path that names it
/// and not the device (#449, #464).
#[cfg(windows)]
#[test]
fn a_file_named_nul_goes_with_a_worktree_moved_aside() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "reserved", &["-b", "reserved"]);
    reserved_name_file(&path);
    let action = deletion(&r, "reserved");
    let approval = warning(execute(&r, action.clone(), None));
    let held = trash_held(&r);
    done(execute(&r, action, Some(&approval)));
    assert!(!path.exists() && !registered(&r, "reserved"));
    moved_aside(&r, held, "reserved", |entry| {
        assert!(
            std::fs::symlink_metadata(entry.join("NUL"))
                .unwrap()
                .is_file()
        );
    });
}

/// Windows deletes no file a program holds open, and git, having let go of the worktree, stops
/// there and says only "Invalid argument" (#445). The file and the program holding it are named,
/// and parterre deletes nothing more (#449): `zz`, which Windows lists after it, is kept.
#[cfg(windows)]
#[test]
fn a_folder_left_behind_names_the_file_in_use_and_the_program_holding_it() {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;

    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "busy", &["-b", "busy"]);
    std::fs::write(path.join("zz"), "after the file in use\n").unwrap();
    let action = deletion(&r, "busy");
    let confirm = warning(execute(&r, action.clone(), None));
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path.join("file"))
        .unwrap();
    let error = failed(execute(&r, action, Some(&confirm)));
    drop(held);
    assert!(!registered(&r, "busy"));
    assert!(error.contains("left behind"), "{error}");
    assert!(error.contains("file is in use by"), "{error}");
    let process = format!("process {}", std::process::id());
    assert!(error.contains(&process), "{error}");
    assert!(!error.contains("Invalid argument"), "{error}");
    assert!(path.join("file").exists() && path.join("zz").exists());
}

/// A file named `NUL` in the worktree at `path`, which Windows' own calls take for the null
/// device: only the `\\?\` form of the path names the file.
#[cfg(windows)]
fn reserved_name_file(path: &Path) -> PathBuf {
    let nul = std::fs::canonicalize(path).unwrap().join("NUL");
    assert!(
        nul.as_os_str().to_string_lossy().starts_with(r"\\?\"),
        "{}",
        nul.display()
    );
    std::fs::write(&nul, "a file, not the device\n").unwrap();
    assert!(std::fs::symlink_metadata(&nul).unwrap().is_file());
    nul
}

/// That git's own `worktree remove`, the `n`th the report has, failed: what parterre then
/// does is what's tested.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn git_left_it(report: &parterre_core::branches::Report, n: usize) {
    let step = report
        .steps
        .iter()
        .filter(|s| {
            s.args
                .starts_with(&["worktree".to_owned(), "remove".to_owned()])
        })
        .nth(n)
        .expect("git worktree remove ran");
    assert!(
        !step.success,
        "this git deleted the whole folder itself, so the test no longer reaches parterre's own \
         deletion (#449): {:?}",
        step.args
    );
}

/// Git deletes no file named `NUL`, and leaves the worktree's folder with it in, after letting
/// go of the worktree (#449). Parterre finishes deleting it, and only it.
#[cfg(windows)]
#[test]
fn a_file_named_nul_is_deleted_with_its_worktree() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "reserved", &["-b", "reserved"]);
    let beside = worktree(&r, others.path(), "beside", &["-b", "beside"]);
    reserved_name_file(&path);
    deleted_in_place(&path);
    let action = deletion(&r, "reserved");
    let approval = warning(execute(&r, action.clone(), None));
    let report = done(execute(&r, action, Some(&approval)));
    git_left_it(&report, 0);
    assert!(!path.exists());
    assert!(!registered(&r, "reserved"));
    assert!(beside.join("file").exists() && registered(&r, "beside"));
}

/// The worktrees after one that had a `NUL` file are deleted too, with their branches (#449).
#[cfg(windows)]
#[test]
fn worktrees_after_one_with_a_file_named_nul_are_deleted_too() {
    let (r, others, _) = repository();
    let first = worktree(&r, others.path(), "first", &["-b", "first"]);
    let second = worktree(&r, others.path(), "second", &["-b", "second"]);
    reserved_name_file(&first);
    deleted_in_place(&first);
    let action = with_branches(deletions(&r, &["first", "second"]));
    let approval = warning(execute(&r, action.clone(), None));
    let report = done(execute(&r, action, Some(&approval)));
    git_left_it(&report, 0);
    assert!(!first.exists() && !second.exists());
    assert!(!registered(&r, "first") && !registered(&r, "second"));
    assert!(!branch_exists(&r, "first") && !branch_exists(&r, "second"));
}

/// A worktree git still has inside the folder left behind keeps parterre from deleting the
/// folder, and it says why (#449). Git itself goes on past `NUL` and deletes what it can,
/// the inner worktree's files too; only `NUL` and the folders holding it stay.
#[cfg(windows)]
#[test]
fn a_folder_left_behind_holding_another_worktree_is_kept_whole() {
    let (r, others, _) = repository();
    let outer = worktree(&r, others.path(), "outer", &["-b", "outer"]);
    worktree(&r, &outer, "zz", &["-b", "zz"]);
    let nul = reserved_name_file(&outer);
    let action = deletion(&r, "outer");
    let approval = warning(execute(&r, action.clone(), None));
    let (error, report) = common::failed_with_report(execute(&r, action, Some(&approval)));
    git_left_it(&report, 0);
    assert!(!registered(&r, "outer"));
    assert!(error.contains("which git still has"), "{error}");
    assert!(std::fs::symlink_metadata(&nul).is_ok() && registered(&r, "zz"));
}

/// `folder` made read-only until dropped; on Unix only, where that stops a deletion in it.
#[cfg(unix)]
struct ReadOnly(PathBuf);

#[cfg(unix)]
impl ReadOnly {
    /// None for root, who deletes from a read-only folder all the same.
    fn make(folder: &Path) -> Option<ReadOnly> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o555)).unwrap();
        let guard = ReadOnly(folder.to_owned());
        if std::fs::write(folder.join("probe"), "x").is_ok() {
            eprintln!("skipped: root deletes from a read-only folder all the same");
            return None;
        }
        Some(guard)
    }
}

#[cfg(unix)]
impl Drop for ReadOnly {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// A folder git left behind that parterre can't delete either is explained as before, and
/// nothing after it is deleted (#445, #449).
#[cfg(unix)]
#[test]
fn a_folder_left_behind_that_cannot_be_deleted_is_still_explained() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "stuck", &["-b", "stuck"]);
    let next = worktree(&r, others.path(), "next", &["-b", "next"]);
    deleted_in_place(&path);
    let sub = path.join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("kept"), "x").unwrap();
    let action = deletions(&r, &["stuck", "next"]);
    let approval = warning(execute(&r, action.clone(), None));
    let Some(_read_only) = ReadOnly::make(&sub) else {
        return;
    };
    let error = failed(execute(&r, action, Some(&approval)));
    assert!(!registered(&r, "stuck"));
    assert!(error.contains("left behind"), "{error}");
    assert!(error.contains("Delete it yourself"), "{error}");
    assert!(sub.join("kept").exists());
    assert!(next.exists() && registered(&r, "next"));
}

/// A failure partway through still deletes the branches of the worktrees already gone, then
/// says what failed; the failing one keeps its branch (#450).
#[cfg(unix)]
#[test]
fn a_failure_partway_still_deletes_the_branches_of_the_worktrees_gone() {
    let (r, others, _) = repository();
    let first = worktree(&r, others.path(), "first", &["-b", "first"]);
    let path = worktree(&r, others.path(), "stuck", &["-b", "stuck"]);
    deleted_in_place(&path);
    let sub = path.join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("kept"), "x").unwrap();
    let action = with_branches(deletions(&r, &["first", "stuck"]));
    let approval = warning(execute(&r, action.clone(), None));
    let Some(_read_only) = ReadOnly::make(&sub) else {
        return;
    };
    let error = failed(execute(&r, action, Some(&approval)));
    assert!(error.contains("left behind"), "{error}");
    assert!(!error.contains("Branches kept"), "{error}");
    assert!(!first.exists() && !registered(&r, "first"));
    assert!(!branch_exists(&r, "first"));
    assert!(branch_exists(&r, "stuck"));
}

/// A worktree git still has inside the folder left behind is named, and nothing more is
/// deleted: not "Delete it yourself", which would delete it too (#449).
#[cfg(unix)]
#[test]
fn a_folder_left_behind_holding_another_worktree_is_kept_and_says_why() {
    let (r, others, _) = repository();
    let outer = worktree(&r, others.path(), "outer", &["-b", "outer"]);
    let inner = worktree(&r, &outer, "inner", &["-b", "inner"]);
    let action = deletion(&r, "outer");
    let approval = warning(execute(&r, action.clone(), None));
    let Some(_read_only) = ReadOnly::make(&inner) else {
        return;
    };
    let error = failed(execute(&r, action, Some(&approval)));
    assert!(!registered(&r, "outer"));
    assert!(error.contains("which git still has"), "{error}");
    assert!(error.contains("inner"), "{error}");
    assert!(!error.contains("Delete it yourself"), "{error}");
    assert!(inner.join("file").exists() && registered(&r, "inner"));
}

/// A tree in `folder` deeper than the longest path the system takes: git names each entry by
/// its whole path and can't delete it, the standard library deletes by handle and can.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn too_deep(folder: &Path) {
    const PATH_MAX: usize = if cfg!(target_os = "linux") {
        4096
    } else {
        1024
    };
    let name = "d".repeat(100);
    let half: PathBuf = std::iter::repeat_n(name.as_str(), PATH_MAX / 2 / 101 + 1).collect();
    // Each half is made where its whole path is short enough, then moved below the other.
    let below = folder.join("below").join(&half);
    std::fs::create_dir_all(&below).unwrap();
    let top = folder.join("top");
    std::fs::create_dir_all(top.join(&half)).unwrap();
    std::fs::write(top.join(&half).join("file"), "deep\n").unwrap();
    std::fs::rename(&top, below.join("top")).unwrap();
}

/// The worktrees after one whose folder git left behind and parterre deleted go too, with
/// their branches: the `NUL` test's twin where git leaves a folder for another reason (#449).
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn worktrees_after_one_too_deep_for_git_are_deleted_too() {
    let (r, others, _) = repository();
    let first = worktree(&r, others.path(), "first", &["-b", "first"]);
    let second = worktree(&r, others.path(), "second", &["-b", "second"]);
    too_deep(&first);
    deleted_in_place(&first);
    let action = with_branches(deletions(&r, &["first", "second"]));
    let approval = warning(execute(&r, action.clone(), None));
    let report = done(execute(&r, action, Some(&approval)));
    git_left_it(&report, 0);
    assert!(!first.exists() && !second.exists());
    assert!(!registered(&r, "first") && !registered(&r, "second"));
    assert!(!branch_exists(&r, "first") && !branch_exists(&r, "second"));
}

#[test]
fn changed_staged_and_untracked_files_are_listed_and_only_then_forced() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "dirty", &["-b", "dirty"]);
    std::fs::write(path.join("file"), "changed\n").unwrap();
    std::fs::write(path.join("staged"), "staged\n").unwrap();
    git_in(&path, &["add", "staged"]);
    std::fs::create_dir(path.join("dir")).unwrap();
    std::fs::write(path.join("dir/loose"), "untracked\n").unwrap();
    let action = deletion(&r, "dirty");
    let w = warning(execute(&r, action.clone(), None));
    assert_eq!(w.deletions[0].files, ["dir/loose", "file", "staged"]);
    assert!(w.commits.is_empty());
    assert!(!w.is_confirmation());
    assert!(w.commands[0].contains(&"--force".to_owned()));
    assert!(path.join("file").exists());
    done(execute(&r, action, Some(&w)));
    assert!(!path.exists());
}

#[test]
fn ignored_files_are_never_lost_work() {
    let (mut r, others, _) = repository();
    r.write(".gitignore", b"build/\n.env\n");
    r.commit_all("ignore");
    let path = worktree(&r, others.path(), "ignoring", &["-b", "ignoring"]);
    std::fs::create_dir(path.join("build")).unwrap();
    std::fs::write(path.join("build/out.o"), "x").unwrap();
    std::fs::write(path.join(".env"), "SECRET=1").unwrap();
    let action = deletion(&r, "ignoring");
    let confirm = warning(execute(&r, action.clone(), None));
    assert!(
        confirm.is_confirmation(),
        "{:?}",
        confirm.deletions[0].files
    );
    done(execute(&r, action, Some(&confirm)));
    assert!(!path.exists());
}

#[test]
fn a_detached_head_with_commits_nothing_else_reaches_is_a_warning() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "detached", &["--detach"]);
    let only = commit_in(&path, "only here");
    let action = deletion(&r, "detached");
    let w = warning(execute(&r, action.clone(), None));
    assert_eq!(w.commits, [only]);
    // Shown in the graph on screen, which loads every worktree's HEAD: none is loaded (#354).
    assert!(w.repo.is_none());
    assert!(w.deletions[0].files.is_empty());
    // Git itself would delete a clean detached worktree without a word: nothing to force.
    assert!(!w.commands[0].contains(&"--force".to_owned()));
    done(execute(&r, action, Some(&w)));
    assert!(!path.exists());
}

#[test]
fn a_detached_head_that_a_branch_or_tag_reaches_loses_nothing() {
    let (mut r, others, _) = repository();
    let path = worktree(&r, others.path(), "detached", &["--detach"]);
    git_in(&path, &["commit", "-q", "--allow-empty", "-m", "tagged"]);
    git_in(&path, &["tag", "kept"]);
    assert!(warning(execute(&r, deletion(&r, "detached"), None)).is_confirmation());
    r.commit("main moves on");
    let behind = worktree(&r, others.path(), "behind", &["--detach", "HEAD~1"]);
    assert!(behind.exists());
    assert!(warning(execute(&r, deletion(&r, "behind"), None)).is_confirmation());
}

#[test]
fn another_worktree_at_the_same_detached_commit_keeps_it() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "one", &["--detach"]);
    let shared = commit_in(&path, "shared");
    worktree(&r, others.path(), "two", &["--detach", &shared.to_hex()]);
    assert!(warning(execute(&r, deletion(&r, "one"), None)).is_confirmation());
}

#[test]
fn an_approval_is_void_once_more_would_be_lost() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "w", &["-b", "w"]);
    let action = deletion(&r, "w");
    let confirm = warning(execute(&r, action.clone(), None));
    assert!(confirm.is_confirmation());
    std::fs::write(path.join("new"), "written after the confirmation").unwrap();
    let w = warning(execute(&r, action.clone(), Some(&confirm)));
    assert_eq!(w.deletions[0].files, ["new"]);
    assert!(path.join("new").exists());
    std::fs::write(path.join("newer"), "and more").unwrap();
    let again = warning(execute(&r, action.clone(), Some(&w)));
    assert_eq!(again.deletions[0].files, ["new", "newer"]);
    assert!(path.join("newer").exists());
    done(execute(&r, action, Some(&again)));
    assert!(!path.exists());
}

#[test]
fn an_approval_is_void_once_the_detached_head_moves() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "d", &["--detach"]);
    git_in(&path, &["commit", "-q", "--allow-empty", "-m", "first"]);
    let action = deletion(&r, "d");
    let w = warning(execute(&r, action.clone(), None));
    git_in(&path, &["commit", "-q", "--allow-empty", "-m", "second"]);
    let again = warning(execute(&r, action, Some(&w)));
    assert_eq!(again.commits.len(), 2);
    assert!(path.exists());
}

#[test]
fn the_main_open_and_locked_worktrees_are_never_deleted() {
    let (r, others, _) = repository();
    let linked = worktree(&r, others.path(), "linked", &["-b", "linked"]);
    // From the linked worktree, the main one isn't the open one.
    let main = Catalog::load(&linked).unwrap().main;
    let error = failed(execute(
        &linked,
        Action::DeleteWorktrees {
            paths: vec![main],
            branches: false,
        },
        None,
    ));
    assert!(error.contains("main worktree"), "{error}");
    let open = Catalog::load(&linked).unwrap().root;
    let error = failed(execute(
        &linked,
        Action::DeleteWorktrees {
            paths: vec![open],
            branches: false,
        },
        None,
    ));
    assert!(error.contains("open worktree"), "{error}");
    r.git(&["worktree", "lock", &linked.to_string_lossy()]);
    let error = failed(execute(&r, deletion(&r, "linked"), None));
    assert!(error.contains("locked"), "{error}");
    assert!(linked.exists());
}

#[test]
fn a_worktree_whose_folder_is_gone_is_confirmed_and_forgotten() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "gone", &["-b", "gone"]);
    std::fs::remove_dir_all(&path).unwrap();
    let action = deletion(&r, "gone");
    let confirm = warning(execute(&r, action.clone(), None));
    assert!(confirm.is_confirmation());
    done(execute(&r, action, Some(&confirm)));
    assert!(!registered(&r, "gone"));
    assert_eq!(r.git(&["branch", "--list", "gone"]), "gone");
}

#[test]
fn a_gone_detached_worktree_still_warns_about_its_commits() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "gone", &["--detach"]);
    git_in(&path, &["commit", "-q", "--allow-empty", "-m", "only here"]);
    std::fs::remove_dir_all(&path).unwrap();
    let w = warning(execute(&r, deletion(&r, "gone"), None));
    assert_eq!(w.commits.len(), 1);
    assert!(w.deletions[0].files.is_empty());
}

#[test]
fn a_worktree_that_moved_away_is_not_deleted_by_a_stale_request() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "w", &["-b", "w"]);
    let action = deletion(&r, "w");
    let confirm = warning(execute(&r, action.clone(), None));
    let moved = others.path().join("moved");
    r.git(&[
        "worktree",
        "move",
        &path.to_string_lossy(),
        &moved.to_string_lossy(),
    ]);
    let error = failed(execute(&r, action, Some(&confirm)));
    assert!(error.contains("no longer there"), "{error}");
    assert!(moved.join("file").exists());
}

#[test]
fn when_git_refuses_anyway_parterre_asks_again_before_forcing() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "w", &["-b", "w"]);
    let _sub = add_submodule(&path);
    let action = deletion(&r, "w");
    let fresh = warning(execute(&r, action.clone(), None));
    assert!(fresh.is_confirmation(), "{:?}", fresh.deletions[0].files);
    match execute(&r, action.clone(), Some(&fresh)) {
        Outcome::Warning(again) => {
            assert!(again.deletions[0].refusal.is_some());
            assert!(!again.is_confirmation());
            assert!(again.commands[0].contains(&"--force".to_owned()));
            assert!(path.exists());
            done(execute(&r, action, Some(&again)));
            assert!(!path.exists());
        }
        // Git versions that remove such worktrees without --force.
        Outcome::Done(_) => assert!(!path.exists()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn several_worktrees_are_asked_about_once_each_with_its_own_loss() {
    let (r, others, _) = repository();
    let clean = worktree(&r, others.path(), "clean", &["-b", "clean"]);
    let dirty = worktree(&r, others.path(), "dirty", &["-b", "dirty"]);
    std::fs::write(dirty.join("file"), "changed\n").unwrap();
    let detached = worktree(&r, others.path(), "detached", &["--detach"]);
    let only = commit_in(&detached, "only here");
    let action = deletions(&r, &["clean", "dirty", "detached"]);
    let w = warning(execute(&r, action.clone(), None));
    assert!(!w.is_confirmation());
    let names: Vec<_> = w.deletions.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(names, ["clean", "dirty", "detached"]);
    assert!(w.deletions[0].files.is_empty() && w.deletions[0].commits.is_empty());
    assert_eq!(w.deletions[1].files, ["file"]);
    assert_eq!(w.deletions[2].commits, [only]);
    assert_eq!(w.commits, [only]);
    let forced: Vec<bool> = w
        .commands
        .iter()
        .map(|c| c.contains(&"--force".to_owned()))
        .collect();
    assert_eq!(forced, [false, true, false]);
    assert!(clean.exists() && dirty.exists() && detached.exists());
    done(execute(&r, action, Some(&w)));
    assert!(!clean.exists() && !dirty.exists() && !detached.exists());
    assert_eq!(
        r.git(&["branch", "--list", "clean", "dirty"]),
        "clean\n  dirty"
    );
}

/// A group shows which of it is going (#456): nothing while asking, then each in turn.
#[test]
fn a_group_says_which_worktree_it_is_deleting() {
    let (r, others, _) = repository();
    // Branches named apart from their folders: the folder is what it names.
    for name in ["a", "b", "c"] {
        worktree(&r, others.path(), name, &["-b", &format!("topic-{name}")]);
    }
    let action = deletions(&r, &["a", "b", "c"]);
    let progress = Progress::default();
    let branches = Branches::new(r.path()).with_progress(progress.clone());
    let cancel = Default::default();
    let confirm = warning(branches.execute(action.clone(), None, &cancel));
    assert_eq!(progress.get(), None, "asking deletes nothing");
    done(branches.execute(action, Some(&confirm), &cancel));
    let at = |n, name: &str| At {
        n,
        of: 3,
        name: name.to_owned(),
    };
    assert_eq!(progress.get(), Some(at(3, "c")));
}

/// A failure stops the group where it is, and the position says where (#456).
#[cfg(unix)]
#[test]
fn a_group_that_fails_partway_says_where_it_stopped() {
    let (r, others, _) = repository();
    // Branches named apart from their folders: the folder is what it names.
    for name in ["a", "b", "c"] {
        worktree(&r, others.path(), name, &["-b", &format!("topic-{name}")]);
    }
    deleted_in_place(&others.path().join("b"));
    let sub = others.path().join("b").join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("kept"), "x").unwrap();
    let action = deletions(&r, &["a", "b", "c"]);
    let progress = Progress::default();
    let branches = Branches::new(r.path()).with_progress(progress.clone());
    let cancel = Default::default();
    let approval = warning(branches.execute(action.clone(), None, &cancel));
    let Some(_read_only) = ReadOnly::make(&sub) else {
        return;
    };
    failed(branches.execute(action, Some(&approval), &cancel));
    let at = progress.get().expect("it started");
    assert_eq!((at.n, at.of, at.name.as_str()), (2, 3, "b"));
    assert!(others.path().join("c").exists(), "the rest is left");
}

#[test]
fn detached_worktrees_deleted_together_lose_the_commits_they_share() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "one", &["--detach"]);
    let shared = commit_in(&path, "shared");
    worktree(&r, others.path(), "two", &["--detach", &shared.to_hex()]);
    let w = warning(execute(&r, deletions(&r, &["one", "two"]), None));
    assert_eq!(w.commits, [shared]);
    assert_eq!(w.deletions[0].commits, [shared]);
    assert_eq!(w.deletions[1].commits, [shared]);
}

#[test]
fn one_worktree_that_cannot_go_stops_them_all_before_anything_is_deleted() {
    let (r, others, _) = repository();
    let free = worktree(&r, others.path(), "free", &["-b", "free"]);
    let locked = worktree(&r, others.path(), "locked", &["-b", "locked"]);
    r.git(&["worktree", "lock", &locked.to_string_lossy()]);
    let error = failed(execute(&r, deletions(&r, &["free", "locked"]), None));
    assert!(error.contains("locked"), "{error}");
    let error = failed(execute(&r, deletions(&r, &["free", "free"]), None));
    assert!(error.contains("twice"), "{error}");
    assert!(free.exists() && locked.exists());
}

#[test]
fn the_worktrees_git_refuses_are_asked_about_again_and_the_rest_deleted() {
    let (r, others, _) = repository();
    let plain = worktree(&r, others.path(), "plain", &["-b", "plain"]);
    let path = worktree(&r, others.path(), "w", &["-b", "w"]);
    let _sub = add_submodule(&path);
    let action = deletions(&r, &["w", "plain"]);
    let fresh = warning(execute(&r, action.clone(), None));
    assert!(fresh.is_confirmation());
    match execute(&r, action, Some(&fresh)) {
        Outcome::Warning(again) => {
            assert!(!plain.exists(), "the one git agreed to went");
            assert!(again.changed);
            assert_eq!(again.action, deletion(&r, "w"));
            assert_eq!(again.deletions.len(), 1);
            assert!(again.deletions[0].refusal.is_some());
            done(execute(&r, again.action.clone(), Some(&again)));
            assert!(!path.exists());
        }
        // Git versions that remove such worktrees without --force.
        Outcome::Done(_) => assert!(!path.exists() && !plain.exists()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_branch_that_loses_nothing_goes_with_its_worktree_after_the_same_confirmation() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "clean", &["-b", "clean"]);
    let mut confirm = warning(execute(&r, deletion(&r, "clean"), None));
    let branch = confirm.deletions[0].branch.clone().expect("its branch");
    assert_eq!((branch.name.as_str(), branch.commits.len()), ("clean", 0));
    assert!(!confirm.deletes_branches());
    confirm.set_deletes_branches(true);
    assert!(confirm.is_confirmation());
    assert_eq!(confirm.action, with_branches(deletion(&r, "clean")));
    assert_eq!(confirm.commands.len(), 2);
    assert_eq!(confirm.commands[1], ["branch", "-d", "--", "clean"]);
    done(execute(&r, confirm.action.clone(), Some(&confirm)));
    assert!(!path.exists());
    assert!(!branch_exists(&r, "clean"));
}

#[test]
fn a_branch_with_commits_only_it_has_turns_the_confirmation_into_a_warning() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "w", &["-b", "topic"]);
    let only = commit_in(&path, "only on topic");
    let mut w = warning(execute(&r, deletion(&r, "w"), None));
    // Kept, the branch keeps its commit.
    assert!(w.is_confirmation() && w.commits.is_empty());
    assert_eq!(w.deletions[0].branch.as_ref().unwrap().commits, [only]);
    w.set_deletes_branches(true);
    assert!(!w.is_confirmation());
    assert_eq!(w.commits, [only]);
    assert_eq!(w.commands[1], ["branch", "-D", "--", "topic"]);
    w.set_deletes_branches(false);
    assert!(w.is_confirmation() && w.commits.is_empty());
    assert_eq!(w.commands.len(), 1);
    w.set_deletes_branches(true);
    done(execute(&r, w.action.clone(), Some(&w)));
    assert!(!path.exists());
    assert!(!branch_exists(&r, "topic"));
}

#[test]
fn approving_the_worktree_alone_never_deletes_its_branch() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "w", &["-b", "topic"]);
    git_in(
        &path,
        &["commit", "-q", "--allow-empty", "-m", "only on topic"],
    );
    let confirm = warning(execute(&r, deletion(&r, "w"), None));
    let asked = warning(execute(
        &r,
        with_branches(deletion(&r, "w")),
        Some(&confirm),
    ));
    assert!(!asked.is_confirmation());
    assert!(path.exists() && branch_exists(&r, "topic"));
    // And the approval with the branch is for that, not the worktree alone.
    let mut both = confirm.clone();
    both.set_deletes_branches(true);
    let again = warning(execute(&r, deletion(&r, "w"), Some(&both)));
    assert!(again.is_confirmation());
    assert!(path.exists() && branch_exists(&r, "topic"));
}

#[test]
fn a_branch_that_moved_since_the_approval_is_asked_about_again() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "w", &["-b", "topic"]);
    let mut w = warning(execute(&r, deletion(&r, "w"), None));
    w.set_deletes_branches(true);
    assert!(w.is_confirmation());
    let after = commit_in(&path, "after");
    let again = warning(execute(&r, w.action.clone(), Some(&w)));
    assert_eq!(again.commits, [after]);
    assert!(again.deletes_branches());
    assert!(path.exists() && branch_exists(&r, "topic"));
}

#[test]
fn a_branch_git_d_refuses_but_that_loses_nothing_goes_without_asking_again() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "w", &["-b", "topic"]);
    git_in(&path, &["commit", "-q", "--allow-empty", "-m", "tagged"]);
    // A tag keeps the commit, but `branch -d` only asks HEAD and the upstream.
    git_in(&path, &["tag", "kept"]);
    let mut w = warning(execute(&r, deletion(&r, "w"), None));
    w.set_deletes_branches(true);
    assert!(w.is_confirmation(), "{:?}", w.commits);
    done(execute(&r, w.action.clone(), Some(&w)));
    assert!(!path.exists());
    assert!(!branch_exists(&r, "topic"));
    assert!(!r.git(&["tag", "--list", "kept"]).is_empty());
}

#[test]
fn branches_deleted_together_lose_the_commits_they_share() {
    let (r, others, _) = repository();
    let one = worktree(&r, others.path(), "one", &["-b", "one"]);
    let shared = commit_in(&one, "shared");
    worktree(&r, others.path(), "two", &["-b", "two", &shared.to_hex()]);
    let mut w = warning(execute(&r, deletions(&r, &["one", "two"]), None));
    // Each alone is kept by the other.
    let lost = |w: &Warning, i: usize| w.deletions[i].branch.as_ref().unwrap().commits.clone();
    assert_eq!((lost(&w, 0), lost(&w, 1)), (vec![shared], vec![shared]));
    w.set_deletes_branches(true);
    assert_eq!(w.commits, [shared]);
    assert_eq!(w.commands[2], ["branch", "-D", "--", "one", "two"]);
    done(execute(&r, w.action.clone(), Some(&w)));
    assert!(!branch_exists(&r, "one") && !branch_exists(&r, "two"));
}

#[test]
fn a_detached_worktree_has_no_branch_to_delete() {
    let (r, others, _) = repository();
    let path = worktree(&r, others.path(), "d", &["--detach"]);
    let mut w = warning(execute(&r, deletion(&r, "d"), None));
    assert!(w.deletions[0].branch.is_none());
    w.set_deletes_branches(true);
    assert_eq!(w.commands.len(), 1, "no branch step");
    done(execute(&r, w.action.clone(), Some(&w)));
    assert!(!path.exists());
    assert_eq!(r.git(&["branch", "--format=%(refname:short)"]), "main");
}

#[test]
fn the_branch_a_worktree_is_rebasing_is_never_deleted_with_it() {
    let (mut r, others, _) = repository();
    let (wt, side) = stopped_rebase(&mut r, others.path());
    let mut w = warning(execute(&r, deletion(&r, "rebasing"), None));
    assert!(w.deletions[0].branch.is_none());
    // Even asked to, it leaves the branch where it was.
    w.set_deletes_branches(true);
    assert_eq!(w.commands.len(), 1, "no branch step");
    done(execute(&r, w.action.clone(), Some(&w)));
    assert!(!wt.exists());
    assert_eq!(r.git(&["rev-parse", "side"]), side);
}

#[test]
fn a_worktree_git_refuses_keeps_its_branch_and_the_others_go() {
    let (r, others, _) = repository();
    let plain = worktree(&r, others.path(), "plain", &["-b", "plain"]);
    let path = worktree(&r, others.path(), "w", &["-b", "w"]);
    let _sub = add_submodule(&path);
    let mut fresh = warning(execute(&r, deletions(&r, &["w", "plain"]), None));
    fresh.set_deletes_branches(true);
    match execute(&r, fresh.action.clone(), Some(&fresh)) {
        Outcome::Warning(again) => {
            assert!(!plain.exists() && !branch_exists(&r, "plain"));
            assert!(path.exists() && branch_exists(&r, "w"));
            assert_eq!(again.action, with_branches(deletion(&r, "w")));
            assert!(again.deletions[0].refusal.is_some());
            done(execute(&r, again.action.clone(), Some(&again)));
            assert!(!path.exists() && !branch_exists(&r, "w"));
        }
        // Git versions that remove such worktrees without --force.
        Outcome::Done(_) => {
            assert!(!path.exists() && !plain.exists());
            assert!(!branch_exists(&r, "w") && !branch_exists(&r, "plain"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn switching_to_a_commit_detaches_head_there() {
    let (mut r, _others, base) = repository();
    r.commit("later");
    done(execute(&r, Action::Detach(base), None));
    assert_eq!(r.git(&["rev-parse", "HEAD"]), base.to_hex());
    assert_eq!(r.git(&["branch", "--show-current"]), "");
    // Already there: nothing runs.
    match execute(&r, Action::Detach(base), None) {
        Outcome::Done(report) => assert!(report.steps.is_empty()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn detaching_keeps_changes_git_can_carry_and_refuses_the_rest() {
    let (mut r, _others, base) = repository();
    r.write("file", b"later\n");
    r.commit_all("later");
    r.write("file", b"uncommitted\n");
    r.write("loose", b"untracked\n");
    let out = execute(&r, Action::Detach(base), None);
    assert!(matches!(out, Outcome::Failed { .. }), "{out:?}");
    assert_eq!(r.git(&["branch", "--show-current"]), "main");
    assert_eq!(
        std::fs::read(r.path().join("file")).unwrap(),
        b"uncommitted\n"
    );
    assert_eq!(
        std::fs::read(r.path().join("loose")).unwrap(),
        b"untracked\n"
    );
}

#[test]
fn detaching_away_from_a_detached_head_with_lost_commits_warns_first() {
    let (mut r, _others, base) = repository();
    r.git(&["switch", "-q", "--detach"]);
    let only = oid(&r.commit("only on the detached HEAD"));
    let w = warning(execute(&r, Action::Detach(base), None));
    assert_eq!(w.commits, [only]);
    assert_eq!(r.git(&["rev-parse", "HEAD"]), only.to_hex());
    done(execute(&r, Action::Detach(base), Some(&w)));
    assert_eq!(r.git(&["rev-parse", "HEAD"]), base.to_hex());
}

#[test]
fn detaching_forward_from_a_detached_head_loses_nothing() {
    let (mut r, _others, base) = repository();
    let later = oid(&r.commit("later"));
    r.git(&["switch", "-q", "--detach", &base.to_hex()]);
    r.git(&["branch", "-f", "main", &base.to_hex()]);
    // `later` is now reachable only from where we're going.
    done(execute(&r, Action::Detach(later), None));
    assert_eq!(r.git(&["rev-parse", "HEAD"]), later.to_hex());
}

#[test]
fn a_commit_that_is_gone_is_refused() {
    let (r, _others, _) = repository();
    let error = failed(execute(
        &r,
        Action::Detach(oid("1234567890123456789012345678901234567890")),
        None,
    ));
    assert!(error.contains("no longer in the repository"), "{error}");
}

#[test]
fn a_root_inside_a_working_tree_is_noticed_until_excluded_there() {
    use parterre_core::worktree_folder::{exclude, inside_repository};
    let (mut r, others, _) = repository();
    assert_eq!(inside_repository(&others.path().join("w/fix")), None);
    // Inside this repository's working tree, before the folder exists.
    let folder = r.path().join("trees").join("fix");
    let inside = inside_repository(&folder).expect("inside the repository");
    assert_eq!(inside.pattern, "/trees/");
    exclude(&inside).unwrap();
    assert_eq!(inside_repository(&folder), None);
    // Excluding twice adds the line once.
    exclude(&inside).unwrap();
    let excludes = std::fs::read_to_string(r.path().join(".git/info/exclude")).unwrap();
    assert_eq!(excludes.matches("/trees/").count(), 1);
    // Ignored by .gitignore: nothing to say.
    r.write(".gitignore", b"/ignored/\n");
    r.commit_all("ignore");
    assert_eq!(inside_repository(&r.path().join("ignored/fix")), None);
    let other = TestRepo::new();
    let inside = inside_repository(&other.path().join("sub/fix")).expect("inside the other");
    assert_eq!(inside.pattern, "/sub/");
}
