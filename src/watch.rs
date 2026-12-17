//! Watches the repos' files for changes, without hearing about what git ignores (`node_modules`, build output).
//!
//! Which folders matter comes from `git::watch_dirs`. Linux watches each of them, since a recursive watch there means
//! one for every folder below it, ignored or not. macOS is the other way round: FSEvents watches a whole tree at no
//! cost and refuses more than 4096 separate folders, so there the scanned folder is watched once and events from
//! folders that don't matter are dropped here.

use crate::git;
use notify::event::{AccessKind, AccessMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher, WatcherKind};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, RwLock};

/// Work for the watcher thread (see `App::watch`).
pub enum Job {
    /// The folders searched for repos, so a new clone shows up.
    Search(Vec<PathBuf>),
    /// Re-read which folders of a repo to watch.
    Repo(PathBuf),
    /// Stop watching a repo (it was ignored).
    Forget(PathBuf),
}

pub enum Seen {
    Changed(Vec<PathBuf>),
    /// Events were dropped, so anything may have changed.
    Lost,
    /// The watcher stopped for good.
    Failed(String),
}

/// Starts watching; what to watch below `root` follows as jobs. A thread owns the watcher, so setting up the watches
/// never holds up the screen.
pub fn start(root: &Path, seen: impl Fn(Seen) + Clone + Send + 'static) -> notify::Result<mpsc::Sender<Job>> {
    let whole = (RecommendedWatcher::kind() == WatcherKind::Fsevent).then(|| Whole { root: root.to_path_buf(), folders: Arc::default() });
    let (tell, folders) = (seen.clone(), whole.as_ref().map(|w| w.folders.clone()));
    let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let mut e = match res {
            Ok(e) if !e.need_rescan() => e,
            _ => return tell(Seen::Lost),
        };
        // Reads (inotify reports git's own) change nothing.
        if matches!(e.kind, EventKind::Access(a) if a != AccessKind::Close(AccessMode::Write)) {
            return;
        }
        if let Some(f) = &folders {
            let f = f.read().unwrap();
            e.paths.retain(|p| matters(&f, p));
        }
        if !e.paths.is_empty() {
            tell(Seen::Changed(e.paths));
        }
    })?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        if let Err(e) = keep(watcher, rx, whole) {
            seen(Seen::Failed(e.to_string()));
        }
    });
    Ok(tx)
}

/// macOS: the folder watched as a whole, and which folders in it matter (see `fold`).
struct Whole {
    root: PathBuf,
    folders: Arc<RwLock<HashMap<PathBuf, bool>>>,
}

/// A path as macOS compares them: git can have a folder in another case than the disk.
fn fold(p: &Path) -> PathBuf {
    p.to_string_lossy().to_lowercase().into()
}

/// Whether a change to `p` can show in a repo: it is in one of the folders, or anywhere below a recursive one.
fn matters(folders: &HashMap<PathBuf, bool>, p: &Path) -> bool {
    let p = fold(p);
    // An accented name can be spelled in two ways, and git and the disk may disagree: better a check too many.
    !p.to_string_lossy().is_ascii()
        || p.ancestors().enumerate().any(|(up, dir)| folders.get(dir).is_some_and(|&recursive| recursive || up < 2))
}

/// The folders to watch as a whole: the scanned one, and whatever is outside it (the git folder of a worktree).
fn trees<'a>(root: &'a Path, folders: impl Iterator<Item = &'a PathBuf>) -> HashSet<PathBuf> {
    let mut outside: Vec<&Path> = folders.map(PathBuf::as_path).filter(|d| !d.starts_with(root)).collect();
    outside.sort();
    let mut out = vec![root];
    for d in outside {
        // Sorted, a folder comes right before what is in it.
        if !out.last().is_some_and(|last| d.starts_with(last)) {
            out.push(d);
        }
    }
    out.into_iter().map(Path::to_path_buf).collect()
}

/// Changes what is watched as jobs come in, folding a backlog of jobs into one pass.
fn keep(mut w: RecommendedWatcher, rx: mpsc::Receiver<Job>, whole: Option<Whole>) -> notify::Result<()> {
    let mut watches = Watches::default();
    let mut watched: HashSet<PathBuf> = HashSet::new();
    while let Ok(first) = rx.recv() {
        // inotify drops the watch on a folder that is deleted, and a checkout can bring it back, so there a repo's
        // folders are all watched again.
        let (mut remove, mut add) = watches.update(std::iter::once(first).chain(rx.try_iter()), git::watch_dirs, whole.is_none());
        if let Some(whole) = &whole {
            if !remove.is_empty() || !add.is_empty() {
                *whole.folders.write().unwrap() = watches.watching.iter().map(|(d, r)| (fold(d), *r)).collect();
            }
            let trees = trees(&whole.root, watches.watching.keys());
            remove = watched.difference(&trees).cloned().collect();
            add = trees.difference(&watched).map(|d| (d.clone(), true)).collect();
            watched = trees;
        }
        if remove.is_empty() && add.is_empty() {
            continue;
        }
        // All at once: FSEvents starts over with every change.
        let mut paths = w.paths_mut();
        for d in remove {
            let _ = paths.remove(&d);
        }
        for (d, recursive) in add {
            let mode = if recursive { RecursiveMode::Recursive } else { RecursiveMode::NonRecursive };
            // A folder that isn't there (deleted, but still tracked) is tried again with the repo's next job.
            if paths.add(&d, mode).is_err() {
                watches.watching.remove(&d);
                watched.remove(&d);
            }
        }
        paths.commit()?;
    }
    Ok(())
}

/// Which folders are wanted by whom, and which are watched; `true` marks one to watch recursively.
#[derive(Default)]
struct Watches {
    searched: Vec<PathBuf>,
    repos: HashMap<PathBuf, Vec<(PathBuf, bool)>>,
    watching: HashMap<PathBuf, bool>,
}

impl Watches {
    /// Takes in the jobs and returns the folders to stop watching and those to watch. A folder can be wanted more than
    /// once (linked worktrees share a git folder), and stays until nobody wants it. `again` also returns the folders
    /// of the jobs' repos that are watched already.
    fn update(
        &mut self,
        jobs: impl Iterator<Item = Job>,
        dirs: impl Fn(&Path) -> Vec<(PathBuf, bool)>,
        again: bool,
    ) -> (Vec<PathBuf>, Vec<(PathBuf, bool)>) {
        let mut read = HashSet::new();
        for job in jobs {
            match job {
                Job::Search(dirs) => self.searched = dirs,
                Job::Repo(p) => {
                    read.insert(p);
                }
                Job::Forget(p) => {
                    read.remove(&p);
                    self.repos.remove(&p);
                }
            }
        }
        let mut renew = HashSet::new();
        for p in read {
            let new = dirs(&p);
            if again {
                renew.extend(new.iter().map(|(d, _)| d.clone()));
            }
            self.repos.insert(p, new);
        }
        let mut wanted: HashMap<PathBuf, bool> = self.searched.iter().map(|d| (d.clone(), false)).collect();
        for (d, recursive) in self.repos.values().flatten() {
            *wanted.entry(d.clone()).or_default() |= recursive;
        }
        let remove = self.watching.iter().filter(|(d, r)| wanted.get(*d) != Some(r)).map(|(d, _)| d.clone()).collect();
        let add = wanted.iter().filter(|(d, r)| self.watching.get(*d) != Some(r) || renew.contains(*d)).map(|(d, r)| (d.clone(), *r)).collect();
        self.watching = wanted;
        (remove, add)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{git, tests::TestDir};
    use std::time::{Duration, Instant};

    #[test]
    fn only_differences_reach_the_watcher_and_shared_folders_stay() {
        let mut w = Watches::default();
        let repo = |n: &str| Job::Repo(n.into());
        // Two worktrees of one repo share its git folder.
        let dirs = |p: &Path| vec![(p.to_path_buf(), false), (p.join("src"), false), ("/git".into(), false), ("/git/refs".into(), true)];
        let mut go = |jobs: Vec<Job>, again| {
            let (mut r, a) = w.update(jobs.into_iter(), dirs, again);
            let mut a: Vec<PathBuf> = a.into_iter().map(|(d, _)| d).collect();
            r.sort();
            a.sort();
            (r, a)
        };
        let paths = |l: &[&str]| l.iter().map(PathBuf::from).collect::<Vec<_>>();
        let (removed, added) = go(vec![Job::Search(paths(&["/", "/a"])), repo("/a"), repo("/b"), repo("/a")], false);
        assert_eq!((removed, added), (vec![], paths(&["/", "/a", "/a/src", "/b", "/b/src", "/git", "/git/refs"])));
        assert_eq!(go(vec![repo("/a"), repo("/b")], false), (vec![], vec![]), "nothing changed, so the watcher is left alone");
        assert_eq!(go(vec![repo("/b")], true), (vec![], paths(&["/b", "/b/src", "/git", "/git/refs"])));
        assert_eq!(go(vec![Job::Forget("/a".into())], false), (paths(&["/a/src"]), vec![]), "the search and /b still want the rest");
        assert_eq!(go(vec![Job::Search(paths(&["/"]))], false), (paths(&["/a"]), vec![]));
        assert_eq!(go(vec![Job::Forget("/b".into())], false), (paths(&["/b", "/b/src", "/git", "/git/refs"]), vec![]));
    }

    #[test]
    fn macos_hears_only_about_folders_that_matter() {
        let folders = HashMap::from([("/code/app", false), ("/code/app/src", false), ("/code/app/.git/refs", true)].map(|(d, r)| (PathBuf::from(d), r)));
        let m = |p: &str| matters(&folders, Path::new(p));
        assert!(m("/code/app/README.md") && m("/code/app/Src/main.rs") && m("/code/app/.git/refs/heads/a/b"));
        assert!(m("/code/app/node_modules"), "the folder itself appearing can change git status");
        assert!(!m("/code/app/node_modules/x/index.js") && !m("/code/app/.git/objects/ab/cd") && !m("/code/other/file"));
        assert!(m("/code/app/Opl\u{e6}s/fil.txt"));
        let t = |d: &[&str]| {
            let d: Vec<PathBuf> = d.iter().map(PathBuf::from).collect();
            let mut t: Vec<PathBuf> = trees(Path::new("/code"), d.iter()).into_iter().collect();
            t.sort();
            t
        };
        assert_eq!(t(&["/code", "/code/app/src"]), [PathBuf::from("/code")]);
        assert_eq!(t(&["/git/refs", "/code/app", "/git", "/git2"]), ["/code", "/git", "/git2"].map(PathBuf::from));
    }

    /// A repo that is being watched, and what was seen in it.
    struct Live {
        root: PathBuf,
        jobs: mpsc::Sender<Job>,
        seen: mpsc::Receiver<PathBuf>,
        _dir: TestDir,
    }

    impl Live {
        fn new(files: &[String]) -> Self {
            let dir = TestDir::new();
            let root = dir.0.canonicalize().unwrap();
            git(&root, &["init", "--quiet", "--initial-branch=main"]).unwrap();
            let (tx, seen) = mpsc::channel();
            let jobs = start(&root, move |s| match s {
                Seen::Changed(paths) => paths.into_iter().for_each(|p| drop(tx.send(p))),
                Seen::Lost => {}
                Seen::Failed(e) => panic!("{e}"),
            })
            .unwrap();
            let live = Live { root, jobs, seen, _dir: dir };
            files.iter().for_each(|f| live.put(f, "0"));
            git(&live.root, &["add", "."]).unwrap();
            live
        }

        fn put(&self, f: &str, text: &str) {
            std::fs::create_dir_all(self.root.join(f).parent().unwrap()).unwrap();
            std::fs::write(self.root.join(f), text).unwrap();
        }

        fn job(&self) {
            self.jobs.send(Job::Repo(self.root.clone())).unwrap();
        }

        /// Writes to the file until that is noticed, since the watches are set up in the background.
        fn notices(&self, f: &str, within: Duration) -> bool {
            let deadline = Instant::now() + within;
            let mut n = 0;
            while Instant::now() < deadline {
                n += 1;
                self.put(f, &n.to_string());
                let step = Instant::now() + Duration::from_millis(300);
                while let Ok(p) = self.seen.recv_timeout(step.saturating_duration_since(Instant::now())) {
                    if p == self.root.join(f) {
                        return true;
                    }
                }
            }
            false
        }
    }

    const SOON: Duration = Duration::from_secs(10);

    #[test]
    fn changes_are_seen_in_new_and_restored_folders_but_not_in_ignored_ones() {
        let r = Live::new(&["src/a.txt", "gone/b.txt", ".gitignore"].map(String::from));
        r.put(".gitignore", "node_modules\n");
        r.put("node_modules/x/index.js", "0");
        // Tracked but missing: it must not keep the other folders from being watched.
        std::fs::remove_dir_all(r.root.join("gone")).unwrap();
        r.job();
        assert!(r.notices("src/a.txt", SOON));
        assert!(!r.notices("node_modules/x/index.js", Duration::from_secs(1)));
        // Back again: its repo's next job picks it up.
        r.put("gone/b.txt", "2");
        r.job();
        assert!(r.notices("gone/b.txt", SOON));
        // Deleted and restored while it is watched.
        std::fs::remove_dir_all(r.root.join("src")).unwrap();
        r.put("src/a.txt", "3");
        r.job();
        assert!(r.notices("src/a.txt", SOON));
        r.put("new/c.txt", "1");
        git(&r.root, &["add", "new"]).unwrap();
        r.job();
        assert!(r.notices("new/c.txt", SOON));
        assert!(r.notices("src/a.txt", SOON), "and the rest is still watched");
    }

    #[test]
    fn more_folders_than_macos_can_watch_one_by_one() {
        let files: Vec<String> = (0..4_200).map(|i| format!("d{i}/f")).collect();
        let r = Live::new(&files);
        r.job();
        assert!(r.notices("d0/f", SOON) && r.notices("d4199/f", SOON));
    }
}
