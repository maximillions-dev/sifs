//! Keeps the index current: every path the file system reports changed is
//! brought up to date as it now is (see crawl::refresh). Rechecking the path
//! rather than trusting the event kind is what makes renames, moves and
//! FSEvents' coalesced events come out right.

use super::crawl;
use super::db::Index;
use super::ignore::Rules;
use anyhow::Result;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

/// A running watcher. Dropping it stops watching.
pub struct Watch {
    watcher: RecommendedWatcher,
    roots: Arc<Mutex<Vec<String>>>,
    applying: Applying,
}

/// Set from the moment the watcher takes a batch of changes until it has
/// applied them all and told on_change: meanwhile the index is half
/// changed (a rename's old row gone, its new one not written yet).
#[derive(Clone, Default)]
pub struct Applying(Arc<AtomicBool>);

impl Applying {
    pub fn idle(&self) -> bool {
        !self.0.load(Ordering::SeqCst)
    }

    fn batch(&self) -> Batch<'_> {
        self.0.store(true, Ordering::SeqCst);
        Batch(self)
    }
}

/// Clears the mark however the batch ends, a panic included.
struct Batch<'a>(&'a Applying);

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        self.0 .0.store(false, Ordering::SeqCst);
    }
}

impl Watch {
    /// Starts watching roots, applying changes to the index at db_path.
    /// on_change is called after each batch of changes is applied. A root
    /// that can't be watched (inotify's limit, say) is logged and the rest
    /// are watched.
    pub fn start(
        db_path: PathBuf,
        roots: Vec<String>,
        rules: Arc<Mutex<Rules>>,
        on_change: impl Fn(usize) + Send + 'static,
    ) -> Result<Watch> {
        let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
        let mut watcher = notify::recommended_watcher(tx)?;
        for root in &roots {
            if let Err(e) = watcher.watch(Path::new(root), RecursiveMode::Recursive) {
                log::warn!("watching {root}: {e}; its changes are missed until SIFS starts again");
            }
        }
        let roots = Arc::new(Mutex::new(roots));
        let applying = Applying::default();
        let (shared, marked) = (roots.clone(), applying.clone());
        std::thread::Builder::new().name("sifs-watch".into()).spawn(move || {
            let mut index = match Index::open(&db_path) {
                Ok(index) => index,
                Err(e) => {
                    log::error!("watcher cannot open the index: {e:#}");
                    return;
                }
            };
            let refresh = |path: &Path, roots: &[String], rules: &Rules| crawl::refresh(&mut index, path, roots, rules);
            follow(&rx, &marked, &shared, &rules, refresh, on_change);
        })?;
        Ok(Watch { watcher, roots, applying })
    }

    /// The mark of a batch being applied.
    pub fn applying(&self) -> Applying {
        self.applying.clone()
    }

    /// Watches root. If that fails part way, what was watched still counts.
    pub fn add_root(&mut self, root: &str) -> Result<()> {
        self.roots.lock().unwrap().push(root.to_string());
        self.watcher.watch(Path::new(root), RecursiveMode::Recursive)?;
        Ok(())
    }

    pub fn remove_root(&mut self, root: &str) -> Result<()> {
        self.roots.lock().unwrap().retain(|r| r != root);
        let _ = self.watcher.unwatch(Path::new(root));
        Ok(())
    }
}

/// Applies each batch of changes rx brings with refresh, then tells
/// on_change how many paths were applied, until rx closes.
pub(crate) fn follow(
    rx: &mpsc::Receiver<notify::Result<notify::Event>>,
    applying: &Applying,
    roots: &Mutex<Vec<String>>,
    rules: &Mutex<Rules>,
    mut refresh: impl FnMut(&Path, &[String], &Rules) -> Result<()>,
    on_change: impl Fn(usize),
) {
    while let Ok(first) = rx.recv() {
        let _batch = applying.batch();
        // Take everything already queued, so a burst is one batch.
        let mut paths: Vec<PathBuf> = Vec::new();
        for event in std::iter::once(first).chain(rx.try_iter()) {
            match event {
                Ok(event) => paths.extend(event.paths),
                Err(e) => log::warn!("watch error: {e}"),
            }
        }
        paths.sort();
        paths.dedup();
        let roots = roots.lock().unwrap().clone();
        let rules = rules.lock().unwrap();
        let mut applied = 0;
        for path in &paths {
            match refresh(path, &roots, &rules) {
                Ok(()) => applied += 1,
                Err(e) => log::warn!("refresh {}: {e:#}", path.display()),
            }
        }
        drop(rules);
        on_change(applied);
    }
}
