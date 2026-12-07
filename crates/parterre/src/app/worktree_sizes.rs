//! The selected worktrees' size on disk, in the status bar (#438).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use eframe::egui;
use parterre_core::disk_usage;
use parterre_util::Cancel;

type Measured = Result<u64, String>;

/// A worktree's size, as last measured.
#[derive(Debug)]
struct Size {
    measured: Measured,
    /// Measured since the last reload.
    current: bool,
}

/// A worktree to measure, the worktrees to leave out of it, and its walk's cancel.
type Job = (PathBuf, Vec<PathBuf>, Cancel);

/// One thread that measures the worktrees it is handed, one at a time, until it is dropped.
#[derive(Debug)]
struct Worker {
    jobs: mpsc::Sender<Job>,
    done: mpsc::Receiver<(PathBuf, Measured)>,
    /// The worktree being measured, and its walk's cancel.
    busy: Option<(PathBuf, Cancel)>,
}

impl Worker {
    fn start(ctx: &egui::Context) -> Worker {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (outbox, done) = mpsc::channel();
        let ctx = ctx.clone();
        // Ends once its sender is dropped.
        std::thread::spawn(move || {
            while let Ok((dir, skip, cancel)) = inbox.recv() {
                let measured =
                    disk_usage::size_on_disk(&dir, &skip, &cancel).map_err(|e| e.to_string());
                if outbox.send((dir, measured)).is_err() {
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

/// Each worktree measured once, and again after a reload.
#[derive(Debug, Default)]
pub struct WorktreeSizes {
    sizes: HashMap<PathBuf, Size>,
    worker: Option<Worker>,
}

impl WorktreeSizes {
    /// After a reload: the sizes shown stay until each is measured again, and the walk under way
    /// stops.
    pub fn measure_again(&mut self) {
        for size in self.sizes.values_mut() {
            size.current = false;
        }
        self.worker = None;
    }

    /// The worktrees shown, the newest selection first: the first not measured since the last
    /// reload is measured next, and a walk of one no longer shown stops. A walk of one still
    /// shown runs to its end first, rather than start over later. `all`: the repository's
    /// worktrees, so that those nested in one are left out of it.
    pub fn want(&mut self, ctx: &egui::Context, shown: &[PathBuf], all: &[PathBuf]) {
        self.receive();
        if let Some(worker) = &mut self.worker
            && worker
                .busy
                .as_ref()
                .is_some_and(|(p, _)| !shown.contains(p))
        {
            worker.stop_walk();
        }
        let next = shown
            .iter()
            .find(|p| !self.sizes.get(*p).is_some_and(|s| s.current));
        let Some(next) = next else { return };
        let worker = self.worker.get_or_insert_with(|| Worker::start(ctx));
        if worker.busy.is_none() {
            let cancel = Cancel::new();
            let job = (next.clone(), all.to_vec(), cancel.clone());
            if worker.jobs.send(job).is_ok() {
                worker.busy = Some((next.clone(), cancel));
            }
        }
    }

    /// The size last measured, if any, which stays while it is measured again.
    pub fn get(&self, path: &Path) -> Option<&Measured> {
        self.sizes.get(path).map(|s| &s.measured)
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
            let current = true;
            self.sizes.insert(dir, Size { measured, current });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn folder(bytes: usize) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), vec![0; bytes]).unwrap();
        dir
    }

    fn is_current(sizes: &WorktreeSizes, dir: &Path) -> bool {
        sizes.sizes.get(dir).is_some_and(|s| s.current)
    }

    /// Asks for `shown` frame by frame until `dir` is measured since the last reload.
    fn until_measured(
        sizes: &mut WorktreeSizes,
        ctx: &egui::Context,
        shown: &[PathBuf],
        dir: &Path,
    ) -> Measured {
        let start = Instant::now();
        loop {
            sizes.want(ctx, shown, &[]);
            if is_current(sizes, dir) {
                return sizes.get(dir).cloned().unwrap();
            }
            assert!(start.elapsed() < Duration::from_secs(20), "never measured");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Measured again after a reload, the size measured before shows meanwhile.
    #[test]
    fn a_size_stays_while_it_is_measured_again() {
        let dir = folder(100);
        let shown = [dir.path().to_owned()];
        let ctx = egui::Context::default();
        let mut sizes = WorktreeSizes::default();
        sizes.want(&ctx, &shown, &[]);
        assert!(sizes.get(dir.path()).is_none(), "measuring");
        assert_eq!(
            until_measured(&mut sizes, &ctx, &shown, dir.path()),
            Ok(100)
        );
        std::fs::write(dir.path().join("b"), [0; 50]).unwrap();
        sizes.measure_again();
        sizes.want(&ctx, &shown, &[]);
        assert_eq!(sizes.get(dir.path()), Some(&Ok(100)));
        assert_eq!(
            until_measured(&mut sizes, &ctx, &shown, dir.path()),
            Ok(150)
        );
    }

    /// The walk under way when the repository reloads can't stand for the size after it.
    #[test]
    fn a_walk_before_a_reload_is_not_the_size_after_it() {
        let dir = folder(100);
        let shown = [dir.path().to_owned()];
        let ctx = egui::Context::default();
        let mut sizes = WorktreeSizes::default();
        sizes.want(&ctx, &shown, &[]);
        // The walk ends before the reload, so only throwing it away gives the size after it.
        std::thread::sleep(Duration::from_millis(100));
        sizes.measure_again();
        std::fs::write(dir.path().join("b"), [0; 50]).unwrap();
        assert_eq!(
            until_measured(&mut sizes, &ctx, &shown, dir.path()),
            Ok(150)
        );
    }

    /// Selected after A, B is measured first; a walk of one let go meanwhile says nothing.
    #[test]
    fn the_newest_selection_is_measured_first() {
        let (a, b, c) = (folder(1), folder(2), folder(3));
        let [a, b, c] = [&a, &b, &c].map(|d| d.path().to_owned());
        let ctx = egui::Context::default();
        let mut sizes = WorktreeSizes::default();
        sizes.want(&ctx, std::slice::from_ref(&c), &[]);
        // C let go, A then B selected: C's walk, if not done yet, is stopped at once.
        let shown = [b.clone(), a.clone()];
        sizes.want(&ctx, &shown, &[]);
        let worker = sizes.worker.as_ref().unwrap();
        assert!(
            worker
                .busy
                .as_ref()
                .is_none_or(|(p, cancel)| *p != c || cancel.is_cancelled())
        );
        assert_eq!(until_measured(&mut sizes, &ctx, &shown, &b), Ok(2));
        assert!(!is_current(&sizes, &a), "A waits for B");
        assert_eq!(until_measured(&mut sizes, &ctx, &shown, &a), Ok(1));
        // Done before it was let go, or stopped and forgotten: never a cut-short size.
        assert!(
            sizes.get(&c).is_none_or(|m| *m == Ok(3)),
            "{:?}",
            sizes.get(&c)
        );
    }
}
