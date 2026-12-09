//! What deleting worktrees would free, and the repository's size, in the status bar and a
//! worktree's tooltip (#438, #160).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eframe::egui;
use parterre_core::disk_usage::{self, Target};
use parterre_util::Cancel;

/// A size this young stays when only the refs changed: agents moving them keep reloading.
const FRESH: Duration = Duration::from_secs(60);

/// How long the space free on a disk stays: a statvfs, cheap, while builds fill the disk.
const FREE_FRESH: Duration = Duration::from_secs(10);

type Measured = Result<u64, String>;

/// A size, as last measured.
#[derive(Debug)]
struct Size {
    measured: Measured,
    at: Instant,
    /// Measured since it last had to be measured again.
    current: bool,
}

/// What to measure, the folders to leave out of it, and its walk's cancel.
type Job = (Target, Vec<PathBuf>, Cancel);

/// One thread that measures what it is handed, one at a time, until it is dropped.
#[derive(Debug)]
struct Worker {
    jobs: mpsc::Sender<Job>,
    done: mpsc::Receiver<(Target, Measured)>,
    /// What is being measured, and its walk's cancel.
    busy: Option<(Target, Cancel)>,
}

impl Worker {
    fn start(ctx: &egui::Context) -> Worker {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (outbox, done) = mpsc::channel();
        let ctx = ctx.clone();
        // Ends once its sender is dropped.
        std::thread::spawn(move || {
            while let Ok((target, skip, cancel)) = inbox.recv() {
                let measured =
                    disk_usage::measure(&target, &skip, &cancel).map_err(|e| e.to_string());
                if outbox.send((target, measured)).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        });
        Worker {
            jobs,
            done,
            busy: None,
        }
    }

    fn stop_walk(&mut self) {
        if let Some((_, cancel)) = &self.busy {
            cancel.cancel();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop_walk();
    }
}

/// Each measured once, and again after a reload by hand, or once older than [`FRESH`] after
/// the refs changed; the free space every [`FREE_FRESH`].
#[derive(Debug, Default)]
pub struct WorktreeSizes {
    sizes: HashMap<Target, Size>,
    worker: Option<Worker>,
}

impl WorktreeSizes {
    /// After a reload by hand: the sizes shown stay until each is measured again, and the walk
    /// under way stops, as files may have changed since it began.
    pub fn measure_again(&mut self) {
        for size in self.sizes.values_mut() {
            size.current = false;
        }
        self.worker = None;
    }

    /// After the refs changed: files may have come and gone with them, but a size measured in
    /// the last minute stays, and so does the walk under way.
    pub fn refs_changed(&mut self) {
        for size in self.sizes.values_mut() {
            size.current &= size.at.elapsed() < FRESH;
        }
    }

    /// What is shown, most wanted first: the first not current is measured next. The first
    /// `urgent` (the selection's and the hovered node's) are what the user looks at: a walk of
    /// anything else stops while one of them waits, and so does a walk of one no longer shown.
    /// Otherwise a walk runs to its end first, rather than start over later. `left_out`:
    /// [`disk_usage::left_out`] of the repository.
    pub fn want(
        &mut self,
        ctx: &egui::Context,
        shown: &[Target],
        urgent: usize,
        left_out: &[PathBuf],
    ) {
        self.receive();
        let urgent = &shown[..urgent.min(shown.len())];
        let waiting = |busy: &Target| urgent.iter().any(|t| t != busy && !self.is_current(t));
        let busy = self.worker.as_ref().and_then(|w| w.busy.as_ref());
        let stop = busy.is_some_and(|(busy, _)| {
            !shown.contains(busy) || (!urgent.contains(busy) && waiting(busy))
        });
        if stop && let Some(worker) = &mut self.worker {
            worker.stop_walk();
        }
        let next = shown.iter().find(|t| !self.is_current(t));
        let Some(next) = next else { return };
        let worker = self.worker.get_or_insert_with(|| Worker::start(ctx));
        if worker.busy.is_none() {
            let cancel = Cancel::new();
            let job = (next.clone(), left_out.to_vec(), cancel.clone());
            if worker.jobs.send(job).is_ok() {
                worker.busy = Some((next.clone(), cancel));
            }
        }
    }

    fn is_current(&self, target: &Target) -> bool {
        let fresh =
            |s: &Size| !matches!(target, Target::FreeSpace(_)) || s.at.elapsed() < FREE_FRESH;
        self.sizes
            .get(target)
            .is_some_and(|s| s.current && fresh(s))
    }

    /// The size last measured, if any, which stays while it is measured again.
    pub fn get(&self, target: &Target) -> Option<&Measured> {
        self.sizes.get(target).map(|s| &s.measured)
    }

    fn receive(&mut self) {
        let Some(worker) = &mut self.worker else {
            return;
        };
        let finished = match worker.done.try_recv() {
            Ok((dir, measured)) => {
                let (_, cancel) = worker.busy.take().expect("a walk was handed out");
                // A walk stopped for a worktree no longer shown says nothing of its size.
                (!cancel.is_cancelled()).then_some((dir, measured))
            }
            Err(mpsc::TryRecvError::Empty) => return,
            // Its thread is gone: the walk it had says so, rather than measuring forever.
            Err(mpsc::TryRecvError::Disconnected) => {
                let busy = worker.busy.take();
                self.worker = None;
                busy.map(|(dir, _)| (dir, Err("stopped unexpectedly".to_owned())))
            }
        };
        if let Some((dir, measured)) = finished {
            let (at, current) = (Instant::now(), true);
            let size = Size {
                measured,
                at,
                current,
            };
            self.sizes.insert(dir, size);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::*;

    /// A folder whose file `a` takes about `bytes`.
    fn folder(bytes: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("a"), bytes);
        dir
    }

    /// Bytes no file system makes smaller: random, as compressing ones would shrink a
    /// pattern.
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

    fn worktree(dir: &Path) -> Target {
        Target::Worktree(dir.to_owned())
    }

    fn is_current(sizes: &WorktreeSizes, target: &Target) -> bool {
        sizes.sizes.get(target).is_some_and(|s| s.current)
    }

    /// Asks for `shown` frame by frame until `target` is current.
    fn until_measured(
        sizes: &mut WorktreeSizes,
        ctx: &egui::Context,
        shown: &[Target],
        target: &Target,
    ) -> u64 {
        let start = Instant::now();
        loop {
            sizes.want(ctx, shown, 0, &[]);
            if is_current(sizes, target) {
                return sizes.get(target).cloned().unwrap().unwrap();
            }
            assert!(start.elapsed() < Duration::from_secs(20), "never measured");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Measured again after a reload by hand, the size measured before shows meanwhile.
    #[test]
    fn a_size_stays_while_it_is_measured_again() {
        let dir = folder(100_000);
        let target = worktree(dir.path());
        let shown = [target.clone()];
        let ctx = egui::Context::default();
        let mut sizes = WorktreeSizes::default();
        sizes.want(&ctx, &shown, 0, &[]);
        assert!(sizes.get(&target).is_none(), "measuring");
        let before = until_measured(&mut sizes, &ctx, &shown, &target);
        assert!(before >= 100_000, "{before}");
        write(&dir.path().join("b"), 500_000);
        sizes.measure_again();
        sizes.want(&ctx, &shown, 0, &[]);
        assert_eq!(sizes.get(&target), Some(&Ok(before)));
        let after = until_measured(&mut sizes, &ctx, &shown, &target);
        assert!(after >= before + 500_000, "{before} → {after}");
    }

    /// The walk under way when the repository is reloaded by hand can't stand for the size
    /// after it.
    #[test]
    fn a_walk_before_a_reload_is_not_the_size_after_it() {
        let dir = folder(100_000);
        let target = worktree(dir.path());
        let shown = [target.clone()];
        let ctx = egui::Context::default();
        let mut sizes = WorktreeSizes::default();
        sizes.want(&ctx, &shown, 0, &[]);
        // The walk ends before the reload, so only throwing it away gives the size after it.
        std::thread::sleep(Duration::from_millis(100));
        sizes.measure_again();
        write(&dir.path().join("b"), 500_000);
        let after = until_measured(&mut sizes, &ctx, &shown, &target);
        assert!(after >= 600_000, "{after}");
    }

    /// Agents moving refs reload the graph often: a size measured a moment ago stays, and one
    /// measured over a minute ago is measured again.
    #[test]
    fn a_fresh_size_stays_when_only_the_refs_changed() {
        let dir = folder(100);
        let target = worktree(dir.path());
        let shown = [target.clone()];
        let ctx = egui::Context::default();
        let mut sizes = WorktreeSizes::default();
        until_measured(&mut sizes, &ctx, &shown, &target);
        sizes.refs_changed();
        assert!(is_current(&sizes, &target));
        sizes.sizes.get_mut(&target).unwrap().at -= FRESH;
        sizes.refs_changed();
        assert!(!is_current(&sizes, &target));
    }

    /// Selecting one while the rest of the repository is walked stops that walk: what the user
    /// looks at comes first.
    #[test]
    fn a_selection_stops_a_walk_of_the_rest() {
        let big = tempfile::tempdir().unwrap();
        for i in 0..2000 {
            let folder = big.path().join(format!("{i}"));
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("f"), [1; 10]).unwrap();
        }
        let small = folder(100);
        let (big, small) = (worktree(big.path()), worktree(small.path()));
        let ctx = egui::Context::default();
        let mut sizes = WorktreeSizes::default();
        sizes.want(&ctx, std::slice::from_ref(&big), 0, &[]);
        let shown = [small.clone(), big.clone()];
        sizes.want(&ctx, &shown, 1, &[]);
        let worker = sizes.worker.as_ref().unwrap();
        // Done already, or stopped.
        assert!(
            worker
                .busy
                .as_ref()
                .is_none_or(|(t, cancel)| *t != big || cancel.is_cancelled())
        );
        until_measured(&mut sizes, &ctx, &shown, &small);
        // Then the rest is walked again, to its end.
        until_measured(&mut sizes, &ctx, &shown, &big);
    }

    /// Selected after A, B is measured first; a walk of one let go meanwhile says nothing.
    #[test]
    fn the_newest_selection_is_measured_first() {
        let (a, b, c) = (folder(100), folder(200_000), folder(300));
        let [a, b, c] = [&a, &b, &c].map(|d| worktree(d.path()));
        let ctx = egui::Context::default();
        let mut sizes = WorktreeSizes::default();
        sizes.want(&ctx, std::slice::from_ref(&c), 0, &[]);
        // C let go, A then B selected: C's walk, if not done yet, is stopped at once.
        let shown = [b.clone(), a.clone()];
        sizes.want(&ctx, &shown, 0, &[]);
        let worker = sizes.worker.as_ref().unwrap();
        assert!(
            worker
                .busy
                .as_ref()
                .is_none_or(|(t, cancel)| *t != c || cancel.is_cancelled())
        );
        assert!(until_measured(&mut sizes, &ctx, &shown, &b) >= 200_000);
        assert!(!is_current(&sizes, &a), "A waits for B");
        until_measured(&mut sizes, &ctx, &shown, &a);
        // Done before it was let go, or stopped and forgotten: never a cut-short size.
        assert!(
            sizes.get(&c).is_none_or(Result::is_ok),
            "{:?}",
            sizes.get(&c)
        );
    }
}
