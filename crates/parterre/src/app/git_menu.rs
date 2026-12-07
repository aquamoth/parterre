//! Fixed items acting on the selected node, greyed out rather than left out where they don't
//! apply. In each section what only looks comes first, then what changes, then what destroys.

use parterre_core::branches::{Action, Catalog};
use parterre_core::remote::PushState;
use parterre_core::text::capitalized;
use parterre_core::{Oid, RefKind, Repo};

use super::ParterreApp;
use super::branches::{self, Request, Target};
use super::compare_window::CompareRequest;
use super::menu_bar::{Command, Entry, Item, Submenu, Why, case, case_with};
use crate::keys::{self, Platform};

struct Ctx<'a> {
    p: Platform,
    node_name: Option<String>,
    /// The current branch, or HEAD.
    current: String,
    catalog: Option<&'a Catalog>,
    busy: bool,
}

impl Ctx<'_> {
    fn blocked(&self) -> Option<Why> {
        (self.busy || self.catalog.is_none()).then(|| Why::waiting(self.busy))
    }

    /// `template` in the menus' case, the selected node's name for `{x}` and the current branch
    /// for `{current}`; with no node selected, `without_node`.
    fn label(&self, template: &str, without_node: &str) -> String {
        self.label_on(template, without_node, &self.current)
    }

    /// [`Ctx::label`] with `branch` for `{current}`.
    fn label_on(&self, template: &str, without_node: &str, branch: &str) -> String {
        let (text, x) = match &self.node_name {
            Some(x) => (case(self.p, template), x.as_str()),
            None => (case(self.p, without_node), ""),
        };
        fill(&text, x, branch)
    }
}

/// In one pass, so that a name with braces stays as it is.
fn fill(text: &str, x: &str, current: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(after) = rest.strip_prefix("{x}") {
            out.push_str(x);
            rest = after;
        } else if let Some(after) = rest.strip_prefix("{current}") {
            out.push_str(current);
            rest = after;
        } else {
            out.push('{');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

fn grey(label: String, why: impl Into<Why>) -> Entry {
    Item::disabled(label, why).into()
}

/// One item for a single target, a submenu for several. Targets blocked for the same reason
/// grey the submenu.
fn targets(
    c: &Ctx,
    submenu_label: String,
    single_label: impl Fn(&str) -> String,
    none_label: String,
    why_none: &str,
    targets: Vec<Target>,
) -> Entry {
    let blocked = c.blocked();
    let item = |label: String, request: Request, reason: Option<String>| -> Entry {
        Item::new(label, Command::Git(request))
            .blocked(reason.map(Why::from).or_else(|| blocked.clone()))
            .into()
    };
    match targets.len() {
        0 => grey(none_label, blocked.unwrap_or_else(|| why_none.into())),
        1 => {
            let (name, request, reason) = targets.into_iter().next().expect("one");
            item(
                single_label(&name),
                request,
                reason.map(|r| capitalized(&r)),
            )
        }
        _ => {
            let same = targets
                .first()
                .and_then(|t| t.2.clone())
                .filter(|r| targets.iter().all(|t| t.2.as_ref() == Some(r)));
            let mut submenu = Submenu::new(
                submenu_label,
                targets
                    .into_iter()
                    .map(|(name, request, reason)| {
                        item(name, request, reason.map(|r| capitalized(&r)))
                    })
                    .collect(),
            );
            if let Some(why) = same.map(|r| Why::from(capitalized(&r))).or(blocked) {
                submenu.enabled = false;
                submenu.why_disabled = Some(why);
            }
            submenu.into()
        }
    }
}

impl ParterreApp {
    pub(super) fn git_menu(&self) -> Vec<Entry> {
        let p = Platform::CURRENT;
        let catalog = self.branches.catalog.as_deref();
        let scene = self.scene.as_ref();
        let group = &self.selection.nodes;
        let node = self.selection.current();
        let commit = node.zip(scene).map(|(n, s)| s.node_oid(n));
        let node_name = node.zip(scene).map(|(n, s)| node_label(s, n));
        let current = catalog
            .and_then(|c| c.current.clone())
            .unwrap_or_else(|| "HEAD".to_owned());
        let c = Ctx {
            p,
            node_name,
            current,
            catalog,
            busy: self.branches.busy(),
        };
        let mut worktree = worktree_section(&c, commit);
        let mut branch = branch_section(&c, self, commit);
        let mut integrate = integrate_section(&c, self, commit);
        let mut remote = self.remote_section(&c, commit);
        if group.len() > 1 {
            for section in [&mut worktree, &mut branch, &mut integrate, &mut remote] {
                grey_single_node_items(section);
            }
            if let (Some(scene), Some(catalog)) = (scene, catalog) {
                let oids: Vec<Oid> = group.iter().map(|&n| scene.node_oid(n)).collect();
                let (worktrees, branches) = group_deletions(&scene.repo, catalog, &oids, c.busy);
                for (section, all) in [(&mut worktree, worktrees), (&mut branch, branches)] {
                    if !all.is_empty() {
                        // In place of the section's Delete, its last entry.
                        section.pop();
                        section.extend(all);
                    }
                }
            }
        } else if let (Some(commit), Some(catalog), Some(repo)) = (commit, catalog, &self.repo) {
            branch.extend(all_locals(repo, catalog, commit, c.blocked()));
        }
        let mut entries = self.history(&c, group);
        for section in [worktree, branch, integrate, remote] {
            entries.push(Entry::Separator);
            entries.extend(section);
        }
        entries
    }

    fn history(&self, c: &Ctx, group: &[usize]) -> Vec<Entry> {
        let p = c.p;
        let mut entries = vec![Entry::Heading(case(p, "History"))];
        let log = Item::new(case(p, "Show log"), Command::ShowLog).key(keys::SHOW_LOG);
        let log = match group.len() {
            1 | 2 => log,
            _ => log.blocked(Some("Select one or two nodes")),
        };
        entries.push(log.into());
        let Some(scene) = &self.scene else {
            entries.push(grey(
                case(p, "Compare with HEAD"),
                "Open a repository first",
            ));
            entries.push(grey(
                case(p, "Compare with working tree"),
                "Open a repository first",
            ));
            return entries;
        };
        let oid = |n: usize| scene.node_oid(n);
        let head = scene.repo.head_commit().map(|h| scene.repo.commit(h).oid);
        let with_head = case(p, "Compare with HEAD");
        let compare = match *group {
            [a, b] => Item::new(
                case_with(
                    p,
                    "Compare {} with {}",
                    &[&node_label(scene, a), &node_label(scene, b)],
                ),
                Command::Compare(CompareRequest::Compare(oid(a), oid(b))),
            )
            .into(),
            [a] => match head {
                Some(h) if h != oid(a) => Item::new(
                    with_head,
                    Command::Compare(CompareRequest::Compare(oid(a), h)),
                )
                .into(),
                Some(_) => grey(with_head, "This is HEAD"),
                None => grey(with_head, "HEAD has no commit"),
            },
            _ => grey(with_head, "Select one or two nodes"),
        };
        entries.push(compare);
        let with_working_tree = case(p, "Compare with working tree");
        let working_tree = match *group {
            _ if !scene.repo.has_working_tree => {
                grey(with_working_tree, "A bare repository has no working tree")
            }
            [a] => Item::new(
                with_working_tree,
                Command::Compare(CompareRequest::WorkingTree(oid(a))),
            )
            .into(),
            _ => grey(with_working_tree, "Select one node"),
        };
        entries.push(working_tree);
        let upstreams = match *group {
            [n] if self.settings.graph.show_upstreams => crate::upstreams::compare_items(scene, n),
            _ => Vec::new(),
        };
        let compare_upstream = |label: String, pair: crate::upstreams::ComparePair| -> Entry {
            match pair {
                Ok((up, branch)) => {
                    Item::new(label, Command::Compare(CompareRequest::Compare(up, branch))).into()
                }
                Err(why) => grey(label, why),
            }
        };
        let entry = match upstreams.as_slice() {
            [] => grey(
                case(p, "Compare with upstream"),
                if self.settings.graph.show_upstreams {
                    "No branch here has an upstream"
                } else {
                    "Upstreams are off (Settings, Advanced)"
                },
            ),
            [(u, pair)] => {
                compare_upstream(case_with(p, "Compare with {}", &[u.short_name()]), *pair)
            }
            several => Submenu::new(
                case(p, "Compare with upstream"),
                several
                    .iter()
                    .map(|(u, pair)| compare_upstream(u.short_name().to_owned(), *pair))
                    .collect(),
            )
            .into(),
        };
        entries.push(entry);
        entries
    }

    fn remote_section(&self, c: &Ctx, commit: Option<Oid>) -> Vec<Entry> {
        let p = c.p;
        let mut entries = vec![Entry::Heading(case(p, "Remote"))];
        entries.push(
            Item::new(case(p, "Fetch"), Command::Fetch)
                .key(keys::fetch())
                .blocked(self.fetch_blocked())
                .into(),
        );
        // The current branch's, wherever the selection is.
        let pull_label = case_with(p, "Pull {}", &[&c.current]);
        let pull = c.catalog.and_then(|catalog| {
            let (branch, request) = super::remote::pull_at(catalog, catalog.head?)?;
            let stuck = catalog.stuck().map(|s| capitalized(&s.reason()));
            let upstream = branch.upstream.clone().unwrap_or_default();
            Some(
                Item::new(pull_label.clone(), Command::Git(request))
                    .tip(format!("From {upstream}"))
                    .blocked(stuck.map(Why::from).or_else(|| c.blocked()))
                    .into(),
            )
        });
        entries.push(pull.unwrap_or_else(|| {
            let why = c
                .blocked()
                .unwrap_or_else(|| "The current branch has no upstream".into());
            grey(pull_label, why)
        }));
        // Every branch on the node to every remote. A force push ends in "…": it asks first.
        let pushes: Vec<Target> = match (c.catalog, commit, &self.repo) {
            (Some(catalog), Some(commit), Some(repo)) => catalog
                .locals
                .iter()
                .filter(|b| b.tip == commit)
                .flat_map(|b| {
                    parterre_core::remote::push_targets(repo, catalog, &b.name)
                        .into_iter()
                        .map(|(push, state)| {
                            let name = format!("{} to {}", b.name, push.target());
                            let push = Request::Run(Action::Push(Box::new(push)));
                            match state {
                                PushState::Force => (format!("{name}…"), push, None),
                                PushState::UpToDate => (name, push, Some("Up to date".to_owned())),
                                PushState::New | PushState::Ahead => (name, push, None),
                            }
                        })
                        .collect::<Vec<_>>()
                })
                .collect(),
            _ => Vec::new(),
        };
        let why = match c.catalog {
            Some(catalog) if catalog.remote_names.is_empty() => "The repository has no remote",
            _ => "No local branch here",
        };
        entries.push(targets(
            c,
            case(p, "Push"),
            |name| case_with(p, "Push {}", &[name]),
            c.label("Push {x}", "Push"),
            why,
            pushes,
        ));
        entries
    }
}

fn worktree_section(c: &Ctx, commit: Option<Oid>) -> Vec<Entry> {
    let p = c.p;
    let mut entries = vec![Entry::Heading(case(p, "Worktree"))];
    let (Some(catalog), Some(commit)) = (c.catalog, commit) else {
        let why = c.blocked().unwrap_or_else(|| "Select a node".into());
        entries.push(grey(case(p, "Go to worktree"), why.clone()));
        entries.push(grey(
            c.label("Add worktree at {x}…", "Add worktree…"),
            why.clone(),
        ));
        entries.push(grey(case(p, "Delete worktree"), why));
        return entries;
    };
    entries.push(targets(
        c,
        case(p, "Go to worktree"),
        |name| case_with(p, "Go to worktree {}", &[name]),
        case(p, "Go to worktree"),
        "No other worktree is checked out here",
        branches::go_to_targets(catalog, commit),
    ));
    entries.push(
        Item::new(
            c.label("Add worktree at {x}…", "Add worktree…"),
            Command::Git(Request::AddWorktree { start: commit }),
        )
        .blocked(c.blocked())
        .into(),
    );
    entries.push(targets(
        c,
        case(p, "Delete worktree"),
        |name| case_with(p, "Delete worktree {}", &[name]),
        case(p, "Delete worktree"),
        "No other worktree is checked out here",
        branches::worktree_deletions(catalog, commit),
    ));
    entries
}

fn branch_section(c: &Ctx, app: &ParterreApp, commit: Option<Oid>) -> Vec<Entry> {
    let p = c.p;
    let mut entries = vec![Entry::Heading(case(p, "Branch"))];
    let (Some(catalog), Some(commit), Some(repo)) = (c.catalog, commit, &app.repo) else {
        let why = c.blocked().unwrap_or_else(|| "Select a node".into());
        for label in [
            c.label("Switch to {x}", "Switch to branch"),
            c.label("Set upstream of {x}…", "Set upstream…"),
            c.label("Create branch at {x}…", "Create branch…"),
            c.label("Reset {current} to {x}…", "Reset {current}…"),
            c.label("Delete {x}", "Delete"),
        ] {
            entries.push(grey(label, why.clone()));
        }
        return entries;
    };
    let refs = branches::refs_at(repo, commit, catalog);
    entries.push(targets(
        c,
        case(p, "Switch to"),
        |name| case_with(p, "Switch to {}", &[name]),
        c.label("Switch to {x}", "Switch to branch"),
        if catalog.has_working_tree {
            "Nothing to switch to here"
        } else {
            "This repository has no working tree"
        },
        branches::switch_targets(repo, commit, &refs, catalog),
    ));
    let upstreams: Vec<Target> = if catalog.remote_names.is_empty() {
        Vec::new()
    } else {
        catalog
            .locals
            .iter()
            .filter(|b| b.tip == commit)
            .map(|b| {
                let request = Request::SetUpstream {
                    branch: b.name.clone(),
                };
                (b.name.clone(), request, None)
            })
            .collect()
    };
    entries.push(targets(
        c,
        case(p, "Set upstream of"),
        |name| case_with(p, "Set upstream of {}…", &[name]),
        c.label("Set upstream of {x}…", "Set upstream…"),
        if catalog.remote_names.is_empty() {
            "The repository has no remote"
        } else {
            "No local branch here"
        },
        upstreams,
    ));
    entries.push(
        Item::new(
            c.label("Create branch at {x}…", "Create branch…"),
            Command::Git(Request::Create {
                start: commit,
                track: None,
                switch: false,
            }),
        )
        .blocked(c.blocked())
        .into(),
    );
    let reset = match (
        catalog.stuck(),
        parterre_core::reset::branch(catalog, commit),
    ) {
        (Some(stuck), _) => {
            let branch = branches::stuck_branch(catalog);
            let label = c.label_on("Reset {current} to {x}…", "Reset {current}…", &branch);
            grey(label, stuck.reason())
        }
        (None, Ok(branch)) => Item::new(
            c.label_on("Reset {current} to {x}…", "Reset {current}…", branch),
            Command::Git(Request::Reset {
                target: commit,
                mode: None,
            }),
        )
        .blocked(c.blocked())
        .into(),
        (None, Err(why)) => grey(c.label("Reset {current} to {x}…", "Reset {current}…"), why),
    };
    entries.push(reset);
    entries.push(delete_entry(c, app, commit));
    entries
}

fn delete_entry(c: &Ctx, app: &ParterreApp, commit: Oid) -> Entry {
    let p = c.p;
    let (Some(catalog), Some(repo)) = (c.catalog, &app.repo) else {
        return grey(
            c.label("Delete {x}", "Delete"),
            c.blocked().unwrap_or_else(|| "Select a node".into()),
        );
    };
    let mut found: Vec<Target> = branches::deletable_locals(repo, catalog, commit)
        .into_iter()
        .map(|b| {
            let name = b.name.clone();
            (name, Request::Run(Action::DeleteBranches(vec![b])), None)
        })
        .collect();
    let locals = found.len();
    found.extend(
        branches::deletable_remotes(repo, catalog, commit)
            .into_iter()
            .map(|b| {
                let name = b.name();
                (
                    name,
                    Request::Run(Action::DeleteRemoteBranches(vec![b])),
                    None,
                )
            }),
    );
    if found.len() > 1 {
        for (i, (name, _, _)) in found.iter_mut().enumerate() {
            let kind = if i < locals { "Local {}" } else { "Remote {}" };
            *name = case_with(p, kind, &[name]);
        }
    }
    let any_branch = repo.refs.iter().any(|r| {
        matches!(r.kind, RefKind::LocalBranch | RefKind::RemoteBranch)
            && repo.commit(r.target).oid == commit
    });
    targets(
        c,
        case(p, "Delete"),
        |name| case_with(p, "Delete {}", &[name]),
        c.label("Delete {x}", "Delete"),
        if any_branch {
            "The branch here is checked out"
        } else {
            "No branch here"
        },
        found,
    )
}

fn integrate_section(c: &Ctx, app: &ParterreApp, commit: Option<Oid>) -> Vec<Entry> {
    let p = c.p;
    let mut entries = vec![Entry::Heading(case(p, "Integrate"))];
    let merge_label = c.label("Merge {x} into {current}…", "Merge into {current}…");
    let merge_into_label = c.label("Merge {current} into {x}…", "Merge {current} into…");
    let pick_label = c.label(
        "Cherry-pick {x} onto {current}…",
        "Cherry-pick onto {current}…",
    );
    let rebase_label = c.label("Rebase {current} onto {x}", "Rebase {current}");
    let (Some(catalog), Some(commit), Some(repo)) = (c.catalog, commit, &app.repo) else {
        let why = c.blocked().unwrap_or_else(|| "Select a node".into());
        for label in [merge_label, merge_into_label, pick_label, rebase_label] {
            entries.push(grey(label, why.clone()));
        }
        return entries;
    };
    let refs = branches::refs_at(repo, commit, catalog);
    let nothing = "Nothing to do here";
    entries.push(match branches::merge_offer(repo, commit, &refs, catalog) {
        Some((branch, found)) => targets(
            c,
            case_with(p, "Merge into {}", &[&branch]),
            |name| case_with(p, "Merge {} into {}…", &[name, &branch]),
            merge_label,
            nothing,
            found,
        ),
        None => grey(merge_label, "Nothing here to merge"),
    });
    entries.push(
        match branches::merge_into_offer(repo, commit, &refs, catalog) {
            Some((source, found)) => targets(
                c,
                case_with(p, "Merge {} into", &[&source]),
                |name| case_with(p, "Merge {} into {}…", &[&source, name]),
                merge_into_label,
                "No local branch here lacks its commits",
                found,
            ),
            None => grey(merge_into_label, "No local branch here lacks its commits"),
        },
    );
    entries.push(
        match branches::cherry_pick_offer(repo, commit, &refs, catalog) {
            Some((name, branch, request)) => {
                let stuck = catalog.stuck().map(|s| capitalized(&s.reason()));
                Item::new(
                    case_with(p, "Cherry-pick {} onto {}…", &[&name, &branch]),
                    Command::Git(request),
                )
                .blocked(stuck.map(Why::from).or_else(|| c.blocked()))
                .into()
            }
            None => grey(pick_label, "No commit here to pick"),
        },
    );
    entries.push(match branches::rebase_offer(repo, commit, &refs, catalog) {
        Some((branch, found)) => targets(
            c,
            case_with(p, "Rebase {} onto", &[&branch]),
            |name| case_with(p, "Rebase {} onto {}", &[&branch, name]),
            rebase_label,
            nothing,
            found,
        ),
        None => grey(rebase_label, "Nothing to rebase onto here"),
    });
    entries
}

/// Fetch and Pull act on no node: they stay.
fn grey_single_node_items(section: &mut [Entry]) {
    let why = || Some(Why::from("Select one node"));
    for entry in section {
        match entry {
            Entry::Item(i) if matches!(i.command, Some(Command::Fetch)) || is_pull(i) => {}
            Entry::Item(i) => {
                i.enabled = false;
                i.why_disabled = why();
            }
            Entry::Submenu(s) => {
                s.enabled = false;
                s.why_disabled = why();
            }
            _ => {}
        }
    }
}

/// *Pull ‹current branch›*, greyed out or not.
pub(super) fn is_pull(item: &Item) -> bool {
    matches!(
        &item.command,
        Some(Command::Git(Request::Run(Action::Pull(_))))
    ) || item.label.starts_with(&case(Platform::CURRENT, "Pull "))
}

/// For deleting what `oids` have between them: (worktrees, branches). Nodes with none of a kind
/// add nothing to it.
fn group_deletions(
    repo: &Repo,
    catalog: &Catalog,
    oids: &[Oid],
    busy: bool,
) -> (Vec<Entry>, Vec<Entry>) {
    let blocked = busy.then_some(Why::GitBusy);
    let worktrees: Vec<&parterre_core::branches::Worktree> = oids
        .iter()
        .flat_map(|&o| branches::deletable_worktrees(catalog, o))
        .collect();
    // A locked one greys out the item, saying which.
    let locked = match worktrees.as_slice() {
        [one] => branches::locked(one),
        all => branches::any_locked(all),
    };
    let worktree = deletions(
        worktrees.iter().map(|w| w.label()).collect(),
        "Delete worktree {}",
        "worktrees",
        Action::DeleteWorktrees {
            paths: worktrees.iter().map(|w| w.path.clone()).collect(),
            branches: false,
        },
        locked.map(Why::from).or_else(|| blocked.clone()),
    );
    let locals: Vec<_> = oids
        .iter()
        .flat_map(|&o| branches::deletable_locals(repo, catalog, o))
        .collect();
    let remotes: Vec<_> = oids
        .iter()
        .flat_map(|&o| branches::deletable_remotes(repo, catalog, o))
        .collect();
    let branch = [
        deletions(
            locals.iter().map(|b| b.name.clone()).collect(),
            "Delete {}",
            "local branches",
            Action::DeleteBranches(locals),
            blocked.clone(),
        ),
        deletions(
            remotes.iter().map(|b| b.name()).collect(),
            "Delete {}",
            "remote branches",
            Action::DeleteRemoteBranches(remotes),
            blocked,
        ),
    ];
    (
        worktree.into_iter().collect(),
        branch.into_iter().flatten().collect(),
    )
}

/// Besides one each in its Delete, one item for all of a node's local branches, when it has
/// several.
fn all_locals(repo: &Repo, catalog: &Catalog, commit: Oid, blocked: Option<Why>) -> Option<Entry> {
    let locals = branches::deletable_locals(repo, catalog, commit);
    if locals.len() < 2 {
        return None;
    }
    deletions(
        locals.iter().map(|b| b.name.clone()).collect(),
        "Delete {}",
        "local branches",
        Action::DeleteBranches(locals),
        blocked,
    )
}

/// The item deleting `names` with `action`: labelled by `single` for one, *Delete 3 `many`*
/// naming them on hover for more, and none for none.
fn deletions(
    names: Vec<String>,
    single: &str,
    many: &str,
    action: Action,
    blocked: Option<Why>,
) -> Option<Entry> {
    let p = Platform::CURRENT;
    let item = match names.as_slice() {
        [] => return None,
        [name] => Item::new(
            case_with(p, single, &[name]),
            Command::Git(Request::Run(action)),
        ),
        _ => Item::new(
            case(p, &format!("Delete {} {many}", names.len())),
            Command::Git(Request::Run(action)),
        )
        .tip(names.join(", ")),
    };
    Some(item.blocked(blocked).into())
}

/// Its first local branch, else remote branch, tag or other ref, else its short hash.
fn node_label(scene: &crate::scene::Scene, node: usize) -> String {
    let n = &scene.graph.nodes[node];
    let repo = &scene.repo;
    n.refs
        .iter()
        .map(|&r| &repo.refs[r])
        .min_by_key(|r| match r.kind {
            RefKind::LocalBranch => 0,
            RefKind::RemoteBranch => 1,
            RefKind::Tag => 2,
            _ => 3,
        })
        .map(|r| r.name.clone())
        .unwrap_or_else(|| repo.commit(n.commit).oid.short(repo.abbrev_len))
}

#[cfg(test)]
mod tests {
    use super::{
        Command, Ctx, Entry, Item, all_locals, case, case_with, fill, grey_single_node_items,
        group_deletions,
    };
    use crate::app::branches::Request;
    use crate::app::tool_harness::{git, init, load};
    use crate::keys::Platform;
    use parterre_core::Oid;
    use parterre_core::branches::Action;

    fn label(entry: &Entry) -> String {
        match entry {
            Entry::Item(i) => i.label.clone(),
            Entry::Submenu(s) => s.label.clone(),
            _ => String::new(),
        }
    }

    fn tip(entry: &Entry) -> Option<String> {
        match entry {
            Entry::Item(i) => i.tip.clone(),
            _ => None,
        }
    }

    fn deleted(entry: &Entry) -> Vec<String> {
        match entry {
            Entry::Item(Item {
                command: Some(Command::Git(Request::Run(Action::DeleteBranches(branches)))),
                ..
            }) => branches.iter().map(|b| b.name.clone()).collect(),
            other => panic!("not a deletion of local branches: {}", label(other)),
        }
    }

    /// a, b, origin/r alone, x and y, and main (HEAD), a commit each.
    fn repository() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        init(p);
        git(p, &["commit", "-q", "--allow-empty", "-m", "a"]);
        git(p, &["branch", "a"]);
        git(p, &["commit", "-q", "--allow-empty", "-m", "b"]);
        git(p, &["branch", "b"]);
        git(p, &["commit", "-q", "--allow-empty", "-m", "r"]);
        git(
            p,
            &["remote", "add", "origin", "https://example.com/demo.git"],
        );
        git(p, &["update-ref", "refs/remotes/origin/r", "HEAD"]);
        git(p, &["commit", "-q", "--allow-empty", "-m", "x and y"]);
        git(p, &["branch", "x"]);
        git(p, &["branch", "y"]);
        git(p, &["commit", "-q", "--allow-empty", "-m", "tip"]);
        dir
    }

    fn remote_deleted(entry: &Entry) -> Vec<String> {
        match entry {
            Entry::Item(Item {
                command: Some(Command::Git(Request::Run(Action::DeleteRemoteBranches(branches)))),
                ..
            }) => branches.iter().map(|b| b.name()).collect(),
            other => panic!("not a deletion of remote branches: {}", label(other)),
        }
    }

    #[test]
    fn several_nodes_offer_to_delete_what_any_of_them_has() {
        let dir = repository();
        let others = tempfile::tempdir().unwrap();
        let p = dir.path();
        git(p, &["update-ref", "refs/remotes/origin/a", "a"]);
        git(p, &["update-ref", "refs/remotes/origin/b", "b"]);
        // A branch checked out in another worktree, at origin/r.
        let w = others.path().join("w");
        git(
            p,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "w",
                &w.to_string_lossy(),
                "origin/r",
            ],
        );
        let (repo, catalog) = load(p);
        let oid = |name: &str| repo.commit(repo.resolve(name).unwrap()).oid;
        let branches = |names: &[&str]| {
            let oids: Vec<Oid> = names.iter().map(|n| oid(n)).collect();
            group_deletions(&repo, &catalog, &oids, false).1
        };
        let labels = |names: &[&str]| branches(names).iter().map(label).collect::<Vec<_>>();
        let p = Platform::CURRENT;
        assert_eq!(
            labels(&["a", "b"]),
            [
                case(p, "Delete 2 local branches"),
                case(p, "Delete 2 remote branches")
            ]
        );
        // The current branch and one checked out in a worktree can't go: their nodes add no
        // local branch, as a remote branch's node doesn't.
        for with in ["HEAD", "origin/r"] {
            let found = branches(&[with, "a", "b"]);
            assert_eq!(label(&found[0]), case(p, "Delete 2 local branches"));
            assert_eq!(tip(&found[0]).as_deref(), Some("a, b"));
            assert_eq!(deleted(&found[0]), ["a", "b"]);
        }
        let found = branches(&["origin/r", "a", "b"]);
        assert_eq!(label(&found[1]), case(p, "Delete 3 remote branches"));
        assert_eq!(
            tip(&found[1]).as_deref(),
            Some("origin/r, origin/a, origin/b")
        );
        assert_eq!(
            remote_deleted(&found[1]),
            ["origin/r", "origin/a", "origin/b"]
        );
        // One between them is offered alone.
        let found = branches(&["HEAD", "a"]);
        assert_eq!(label(&found[0]), case_with(p, "Delete {}", &["a"]));
        assert_eq!(deleted(&found[0]), ["a"]);
        assert!(labels(&["HEAD"]).is_empty());
    }

    #[test]
    fn several_nodes_offer_to_delete_the_worktrees_any_of_them_has() {
        let dir = tempfile::tempdir().unwrap();
        let others = tempfile::tempdir().unwrap();
        let p = dir.path();
        init(p);
        for name in ["root", "base", "tip"] {
            git(p, &["commit", "-q", "--allow-empty", "-m", name]);
            git(p, &["tag", name]);
        }
        let folder = |name: &str| others.path().join(name).to_string_lossy().into_owned();
        git(
            p,
            &["worktree", "add", "-q", "--detach", &folder("a"), "base"],
        );
        git(
            p,
            &["worktree", "add", "-q", "--detach", &folder("b"), "tip"],
        );
        let worktrees = |names: &[&str]| {
            let (repo, catalog) = load(p);
            let oids: Vec<Oid> = names
                .iter()
                .map(|n| repo.commit(repo.resolve(n).unwrap()).oid)
                .collect();
            group_deletions(&repo, &catalog, &oids, false).0
        };
        let why = |entry: &Entry| match entry {
            Entry::Item(i) => i.why_disabled.as_ref().map(|w| w.text().to_owned()),
            _ => None,
        };
        let pl = Platform::CURRENT;
        // The open, main worktree at the tip is never among them; the root has none.
        let found = worktrees(&["root", "base", "tip"]);
        assert_eq!(label(&found[0]), case(pl, "Delete 2 worktrees"));
        assert_eq!(tip(&found[0]).as_deref(), Some("a, b"));
        assert_eq!(why(&found[0]), None);
        git(
            p,
            &["worktree", "lock", "--reason", "on a stick", &folder("a")],
        );
        // A locked one greys out the item for them all, saying which, and its own.
        let found = worktrees(&["base", "tip"]);
        assert_eq!(label(&found[0]), case(pl, "Delete 2 worktrees"));
        assert_eq!(why(&found[0]).as_deref(), Some("a is locked: on a stick"));
        let found = worktrees(&["root", "base"]);
        assert_eq!(
            label(&found[0]),
            case_with(pl, "Delete worktree {}", &["a"])
        );
        assert_eq!(why(&found[0]).as_deref(), Some("Locked: on a stick"));
    }

    #[test]
    fn a_node_with_several_local_branches_offers_one_item_for_them_all() {
        let dir = repository();
        let (repo, catalog) = load(dir.path());
        let oid = |name: &str| repo.commit(repo.resolve(name).unwrap()).oid;
        let all = all_locals(&repo, &catalog, oid("x"), None).unwrap();
        assert_eq!(
            label(&all),
            case(Platform::CURRENT, "Delete 2 local branches")
        );
        assert_eq!(tip(&all).as_deref(), Some("x, y"));
        assert_eq!(deleted(&all), ["x", "y"]);
        assert!(all_locals(&repo, &catalog, oid("a"), None).is_none());
    }

    fn ctx(p: Platform, node_name: Option<&str>) -> Ctx<'static> {
        Ctx {
            p,
            node_name: node_name.map(str::to_owned),
            current: "main".to_owned(),
            catalog: None,
            busy: false,
        }
    }

    #[test]
    fn several_nodes_grey_what_acts_on_one_but_fetch_and_pull() {
        let p = Platform::CURRENT;
        let mut section: Vec<Entry> = vec![
            Entry::Heading(case(p, "Remote")),
            Item::new(case(p, "Fetch"), Command::Fetch).into(),
            Item::new(case(p, "Pull main"), Command::ShowLog).into(),
            Item::new(case(p, "Push x to origin"), Command::ShowLog).into(),
        ];
        grey_single_node_items(&mut section);
        let enabled: Vec<bool> = section
            .iter()
            .filter_map(|e| match e {
                Entry::Item(i) => Some(i.enabled),
                _ => None,
            })
            .collect();
        assert_eq!(enabled, [true, true, false]);
    }

    #[test]
    fn names_go_in_after_the_case() {
        let mac = ctx(Platform::Mac, Some("feature/x"));
        assert_eq!(
            mac.label("Merge {x} into {current}…", "Merge into {current}…"),
            "Merge feature/x into main…"
        );
        assert_eq!(
            mac.label("Create branch at {x}…", "Create branch…"),
            "Create Branch at feature/x…"
        );
        let none = ctx(Platform::Mac, None);
        assert_eq!(
            none.label("Add worktree at {x}…", "Add worktree…"),
            "Add Worktree…"
        );
        let linux = ctx(Platform::Linux, Some("v1"));
        assert_eq!(
            linux.label_on("Reset {current} to {x}…", "Reset {current}…", "dev"),
            "Reset dev to v1…"
        );
    }

    #[test]
    fn a_name_with_braces_stays() {
        assert_eq!(fill("Push {x}", "a{current}b", "main"), "Push a{current}b");
        assert_eq!(fill("{y} {x}", "a", "b"), "{y} a");
    }
}
