mod common;

use std::path::Path;

use common::{TestRepo, git_in};
use parterre_core::disk_usage::{self, Target};
use parterre_core::git::load_repo;
use parterre_core::revgraph::{self, GraphOptions};
use parterre_core::{RefKind, Repo};
use parterre_util::Cancel;

/// main: A - B, with `topic` (one commit past B) checked out in `wt-topic`, a detached
/// worktree at A with a commit of its own (`detached-only`), and `gone` (one commit past B)
/// in a worktree whose folder was deleted.
fn with_worktrees() -> (TestRepo, tempfile::TempDir) {
    let mut r = TestRepo::new();
    r.commit("A");
    r.commit("B");
    let others = tempfile::tempdir().expect("tempdir");
    let at = |name: &str| others.path().join(name).to_string_lossy().into_owned();
    r.git(&["worktree", "add", "-q", "-b", "topic", &at("wt-topic")]);
    let commit = ["commit", "-q", "--allow-empty", "-m"];
    git_in(
        &others.path().join("wt-topic"),
        &[&commit[..], &["topic-only"]].concat(),
    );
    r.git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        &at("wt-detached"),
        "HEAD~1",
    ]);
    let detached = others.path().join("wt-detached");
    git_in(&detached, &[&commit[..], &["detached-only"]].concat());
    r.git(&["worktree", "add", "-q", "-b", "gone", &at("wt-gone")]);
    git_in(
        &others.path().join("wt-gone"),
        &[&commit[..], &["gone-only"]].concat(),
    );
    std::fs::remove_dir_all(others.path().join("wt-gone")).expect("delete a worktree");
    (r, others)
}

fn subjects_with_worktrees(repo: &Repo, options: &GraphOptions) -> Vec<(String, Vec<String>)> {
    let g = revgraph::build(repo, options);
    let mut out: Vec<(String, Vec<String>)> = g
        .nodes
        .iter()
        .map(|n| {
            let names = n.worktrees.iter().map(|&k| repo.worktrees[k].name());
            (repo.commit(n.commit).subject.clone(), names.collect())
        })
        .collect();
    out.sort();
    out
}

#[test]
fn worktrees_are_listed_with_their_heads() {
    let (r, _others) = with_worktrees();
    let repo = load_repo(r.path()).expect("load");
    let names: Vec<String> = repo.worktrees.iter().map(|w| w.name()).collect();
    // The main worktree first, then by path.
    assert_eq!(names[1..], ["wt-detached", "wt-gone", "wt-topic"]);
    let [main, detached, gone, topic] = &repo.worktrees[..] else {
        panic!("four worktrees: {names:?}");
    };
    assert!(main.open && !detached.open && !topic.open);
    assert_eq!(main.branch.as_deref(), Some("refs/heads/main"));
    assert_eq!(topic.branch.as_deref(), Some("refs/heads/topic"));
    assert_eq!(detached.branch, None);
    // The walk reaches the detached HEAD, though no ref does.
    let head = detached.head.expect("detached head in the snapshot");
    assert_eq!(repo.commit(head).subject, "detached-only");
    assert!(gone.missing && !topic.missing && !main.missing);
}

#[test]
fn menus_call_a_worktree_by_its_branch_and_a_detached_one_by_its_folder() {
    let (r, _others) = with_worktrees();
    let repo = load_repo(r.path()).expect("load");
    let labels: Vec<String> = repo.worktrees.iter().map(|w| w.label()).collect();
    assert_eq!(labels, ["main", "wt-detached", "gone", "topic"]);
    let catalog = parterre_core::branches::Catalog::load(r.path()).expect("catalogue");
    let mut labels: Vec<String> = catalog.worktrees.iter().map(|w| w.label()).collect();
    labels.sort();
    assert_eq!(labels, ["gone", "main", "topic", "wt-detached"]);
}

#[test]
fn a_locked_worktree_whose_folder_is_gone_is_missing() {
    let (r, others) = with_worktrees();
    let path = others
        .path()
        .join("wt-locked")
        .to_string_lossy()
        .into_owned();
    r.git(&["worktree", "add", "-q", "--detach", &path]);
    r.git(&["worktree", "lock", &path]);
    std::fs::remove_dir_all(&path).expect("delete a worktree");
    let repo = load_repo(r.path()).expect("load");
    let locked = repo.worktrees.iter().find(|w| w.name() == "wt-locked");
    let locked = locked.expect("listed");
    // git doesn't call a locked worktree prunable, gone or not.
    assert!(locked.locked && locked.missing);
}

#[test]
fn shown_worktrees_start_history_and_escape_the_hide_list() {
    let (r, _others) = with_worktrees();
    let repo = load_repo(r.path()).expect("load");
    let hiding = GraphOptions {
        hide_branches: "topic, gone".into(),
        show_pull_requests: false,
        ..GraphOptions::default()
    };
    let plain = |s: &str| (s.to_owned(), Vec::<String>::new());
    // Off: the hidden branches and the detached commit are left out, as before.
    assert_eq!(
        subjects_with_worktrees(&repo, &hiding),
        vec![plain("A"), plain("B")]
    );
    let g = revgraph::build(&repo, &hiding);
    let labels: Vec<&str> = g
        .nodes
        .iter()
        .flat_map(|n| n.refs.iter().map(|&i| repo.refs[i].name.as_str()))
        .collect();
    assert_eq!(labels, ["main"]);

    let shown = GraphOptions {
        show_worktrees: true,
        show_local_branches: false,
        ..hiding.clone()
    };
    assert_eq!(
        subjects_with_worktrees(&repo, &shown),
        vec![
            plain("A"),
            plain("B"),
            ("detached-only".to_owned(), vec!["wt-detached".to_owned()]),
            plain("gone-only"),
            plain("topic-only"),
        ]
    );
    let g = revgraph::build(&repo, &shown);
    let mut labels: Vec<&str> = g
        .nodes
        .iter()
        .flat_map(|n| n.refs.iter().map(|&i| repo.refs[i].name.as_str()))
        .collect();
    labels.sort();
    // The current branch, and the branches other worktrees have checked out, gone or not.
    assert_eq!(labels, ["gone", "main", "topic"]);
    assert!(
        g.nodes
            .iter()
            .flat_map(|n| &n.refs)
            .all(|&i| repo.refs[i].kind == RefKind::LocalBranch)
    );

    // "Current branch only" still means only HEAD's history.
    let current = GraphOptions {
        current_branch_only: true,
        ..shown
    };
    let subjects: Vec<String> = subjects_with_worktrees(&repo, &current)
        .into_iter()
        .map(|(s, _)| s)
        .collect();
    assert_eq!(subjects, ["A", "B"]);
}

#[test]
fn worktree_changes_count_as_changed_refs() {
    let (r, others) = with_worktrees();
    let before = load_repo(r.path()).expect("load");
    assert!(before.same_refs(&load_repo(r.path()).expect("load")));
    let topic = others
        .path()
        .join("wt-topic")
        .to_string_lossy()
        .into_owned();
    r.git(&["worktree", "lock", &topic]);
    let locked = load_repo(r.path()).expect("load");
    assert!(!before.same_refs(&locked), "locked");
    git_in(
        &others.path().join("wt-detached"),
        &["checkout", "-q", "--detach", "main"],
    );
    assert!(
        !locked.same_refs(&load_repo(r.path()).expect("load")),
        "checked out"
    );
}

/// What the layout gets to see from the worktree in `folder`, with worktrees shown: the
/// subject of the commit it starts from, and every node's subject and label names. The names
/// are sorted, as the open worktree's go first.
fn layout_view(folder: &Path) -> (Option<String>, Vec<(String, Vec<String>)>) {
    let repo = load_repo(folder).expect("load");
    let options = GraphOptions {
        show_worktrees: true,
        ..GraphOptions::default()
    };
    let g = revgraph::build(&repo, &options);
    let anchor = g
        .layout_anchor(&repo)
        .map(|n| repo.commit(g.nodes[n as usize].commit).subject.clone());
    let mut nodes: Vec<(String, Vec<String>)> = g
        .nodes
        .iter()
        .map(|n| {
            let labels = repo.labels(&n.refs, &n.worktrees, true);
            let mut names: Vec<String> = labels.into_iter().map(|l| repo.label_name(l)).collect();
            names.sort();
            (repo.commit(n.commit).subject.clone(), names)
        })
        .collect();
    nodes.sort();
    (anchor, nodes)
}

#[test]
fn every_worktree_sees_the_same_columns_and_labels() {
    let (r, others) = with_worktrees();
    let folders = [
        r.path().to_owned(),
        others.path().join("wt-topic"),
        others.path().join("wt-detached"),
    ];
    let views = || -> Vec<_> { folders.iter().map(|f| layout_view(f)).collect() };
    let same_from_everywhere = |expected: &str| {
        let views = views();
        assert_eq!(views[0].0.as_deref(), Some(expected), "{views:#?}");
        assert!(views.iter().all(|v| *v == views[0]), "{views:#?}");
    };
    // Without origin/HEAD, the main worktree's HEAD. The detached worktree is called by its
    // name when it is open too, not HEAD.
    same_from_everywhere("B");
    let (_, nodes) = &views()[2];
    assert!(nodes.contains(&("detached-only".into(), vec!["wt-detached".into()])));

    // The local branch named like the default branch, before the remote branch.
    r.git(&["update-ref", "refs/remotes/origin/main", "main~1"]);
    r.git(&["update-ref", "refs/remotes/origin/topic", "topic"]);
    let set_head = |to: &str| r.git(&["symbolic-ref", "refs/remotes/origin/HEAD", to]);
    set_head("refs/remotes/origin/main");
    same_from_everywhere("B");
    assert_eq!(
        load_repo(r.path()).expect("load").default_branch.as_deref(),
        Some("refs/remotes/origin/main")
    );
    r.git(&["branch", "-q", "-m", "main", "trunk"]);
    same_from_everywhere("A");
    set_head("refs/remotes/origin/topic");
    same_from_everywhere("topic-only");
}

#[test]
fn moving_origin_head_counts_as_changed_refs() {
    let (r, _others) = with_worktrees();
    r.git(&["update-ref", "refs/remotes/origin/main", "main"]);
    r.git(&["update-ref", "refs/remotes/origin/topic", "topic"]);
    r.git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
    ]);
    let before = load_repo(r.path()).expect("load");
    r.git(&[
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/topic",
    ]);
    assert!(!before.same_refs(&load_repo(r.path()).expect("load")));
}

/// The main worktree's size is its checkout, not the history in its `.git` (#466), and a
/// worktree nested in it is left out.
#[test]
fn a_main_worktrees_size_leaves_out_its_git_folder_and_nested_worktrees() {
    let mut r = TestRepo::new();
    // History the worktree no longer has: 2 MB that only `.git` holds, which zlib can't shrink.
    let mut x = 0x9E37_79B9_7F4A_7C15_u64;
    let history: Vec<u8> = (0..2_000_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    r.write("old.bin", &history);
    r.commit_all("A");
    std::fs::remove_file(r.path().join("old.bin")).unwrap();
    r.write("a.txt", &[b'a'; 1000]);
    r.commit_all("B");
    r.git(&["worktree", "add", "-q", "-b", "topic", "nested"]);
    r.write("nested/big.bin", &history);
    r.write("untracked.bin", &[7; 5000]);
    let repo = r.load();
    let left_out = disk_usage::left_out(&repo);
    let main = Target::Worktree(r.path().to_owned());
    let size = disk_usage::measure(&main, &left_out, &Cancel::new()).unwrap();
    assert!((6000..512 * 1024).contains(&size), "{size}");
    let git = Target::GitFolder(repo.common_dir().to_owned());
    let git = disk_usage::measure(&git, &left_out, &Cancel::new()).unwrap();
    assert!(git >= 1_000_000, "{git}");
}
