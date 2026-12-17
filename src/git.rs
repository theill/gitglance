use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Default, PartialEq)]
pub struct FileChange {
    pub code: String,
    pub path: String,
    /// A submodule: git's `S<c><m><u>` field (commit changed, tracked changes, untracked files inside it).
    pub submodule: Option<String>,
    pub added: Option<u32>,
    pub removed: Option<u32>,
}

#[derive(Clone, Default, PartialEq)]
pub struct Status {
    pub branch: String,
    pub upstream: Option<String>,
    /// Upstream is configured and still exists, so ahead/behind are meaningful.
    pub tracking: bool,
    pub ahead: u32,
    pub behind: u32,
    pub has_remote: bool,
    pub initial: bool,
    pub files: Vec<FileChange>,
    pub staged: u32,
    pub unstaged: u32,
    pub untracked: u32,
    pub conflicts: u32,
    pub insertions: u32,
    pub deletions: u32,
    pub stashes: u32,
    pub unpushed_count: u32,
    pub unpushed: Vec<String>,
    /// Upstream commits you are behind on, newest first, as `hash<TAB>age<TAB>subject` (at most `INCOMING_MAX`).
    pub incoming: Vec<String>,
    pub last_commit_ts: Option<i64>,
    pub last_commit_subject: String,
}

impl Status {
    pub fn dirty(&self) -> bool {
        !self.files.is_empty()
    }

    pub fn needs_attention(&self) -> bool {
        self.dirty() || self.unpushed_count > 0 || self.behind > 0
    }

    fn add(&mut self, xy: &str, sub: &str, path: &str) {
        let b = xy.as_bytes();
        if b.first() != Some(&b'.') {
            self.staged += 1;
        }
        if b.get(1) != Some(&b'.') {
            self.unstaged += 1;
        }
        self.files.push(FileChange {
            code: xy.replace('.', " "),
            path: path.to_string(),
            submodule: sub.starts_with('S').then(|| sub.to_string()),
            ..Default::default()
        });
    }
}

/// Runs git without taking optional locks, so it never fights with agents committing in the background.
pub fn git(repo: &Path, args: &[&str]) -> Result<String, String> {
    run(repo, args, None)
}

fn run(repo: &Path, args: &[&str], input: Option<&str>) -> Result<String, String> {
    // A repo's own config could otherwise make a passive scan run programs (fsmonitor hook, textconv filters).
    let mut child = Command::new("git")
        .args(["-c", "core.fsmonitor=false"])
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=10")
        .env("LC_ALL", "C")
        .env("GIT_EDITOR", "true")
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    if let (Some(text), Some(mut stdin)) = (input, child.stdin.take()) {
        use std::io::Write;
        let _ = stdin.write_all(text.as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        // Hooks and "nothing to commit" report on stdout, so fall back to it.
        let err = String::from_utf8_lossy(&out.stderr);
        let err = if err.trim().is_empty() { String::from_utf8_lossy(&out.stdout) } else { err };
        Err(err.lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" · "))
    }
}

/// Throws away the uncommitted changes to one file: a tracked file goes back to its last commit (staged and
/// unstaged edits alike), a new file is deleted, and a submodule goes back to the commit the repo records.
/// Renames and conflicts are left for the terminal. Fails unless the file is clean afterwards.
pub fn discard(repo: &Path, f: &FileChange) -> Result<String, String> {
    let done = match &f.submodule {
        Some(sub) => discard_submodule(repo, &f.path, sub)?,
        None => discard_file(repo, f)?,
    };
    if status(repo)?.files.iter().any(|c| c.path == f.path) {
        return Err(format!("git ran, but {} still shows as changed", f.path));
    }
    Ok(done)
}

/// Checks the submodule out at the commit the repo records (`git submodule update`), fetching it if need be. Refuses
/// when that could lose work: changes inside the submodule, or a checked-out commit that no branch or tag holds.
fn discard_submodule(repo: &Path, path: &str, sub: &str) -> Result<String, String> {
    if sub.contains(['M', 'U']) {
        return Err(format!("{path} has changes inside it; discard those in the submodule first"));
    }
    let inner = repo.join(path);
    if inner.join(".git").exists() && git(&inner, &["for-each-ref", "--count=1", "--contains", "HEAD"])?.trim().is_empty() {
        let at = git(&inner, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
        return Err(format!("{path} is at {}, which is on no branch; discarding would lose it", at.trim()));
    }
    git(repo, &["restore", "--source=HEAD", "--staged", "--", path])?;
    git(repo, &["submodule", "update", "--init", "--", path])?;
    let at = git(&inner, &["rev-parse", "--short", "HEAD"]).unwrap_or_default();
    Ok(format!("checked out {path} at {}, the commit this repo records", at.trim()))
}

fn discard_file(repo: &Path, f: &FileChange) -> Result<String, String> {
    let index = f.code.chars().next().unwrap_or(' ');
    match (f.code.as_str(), index) {
        ("??", _) => git(repo, &["clean", "-f", "-d", "--", &f.path]).map(|_| format!("deleted {}", f.path)),
        ("UU", _) => Err(format!("{} has a merge conflict; resolve it in the terminal", f.path)),
        (_, 'R' | 'C') => Err(format!("{} was renamed; discard it in the terminal", f.path)),
        // Added to the index but not in the last commit: nothing to go back to, so it goes.
        (_, 'A') => git(repo, &["rm", "-f", "-q", "--", &f.path]).map(|_| format!("deleted {}", f.path)),
        _ => git(repo, &["restore", "--source=HEAD", "--staged", "--worktree", "--", &f.path])
            .map(|_| format!("discarded changes to {}", f.path)),
    }
}

/// New files that `commit_all` leaves out because they look like secrets (a `.env` or key that is not gitignored).
pub fn secret_new_files(repo: &Path) -> Vec<String> {
    untracked_files(repo).into_iter().filter(|f| looks_secret(f)).collect()
}

/// Stages everything except new secret-looking files (`.gitignore` still applies) and commits.
/// Returns the short hash and the files that were held back.
pub fn commit_all(repo: &Path, message: &str) -> Result<(String, Vec<String>), String> {
    let held_back = secret_new_files(repo);
    let excludes: Vec<String> = held_back.iter().map(|f| format!(":(exclude,literal){f}")).collect();
    let mut args = vec!["add", "-A", "--", "."];
    args.extend(excludes.iter().map(String::as_str));
    git(repo, &args)?;
    run(repo, &["commit", "--quiet", "--file=-"], Some(message))?;
    Ok((git(repo, &["rev-parse", "--short", "HEAD"])?.trim().to_string(), held_back))
}

/// Brings in commits from the upstream. Fast-forward only, or a rebase of local commits when the branch has
/// diverged. A rebase that hits a conflict is aborted, so the repo is never left half-rebased.
pub fn pull(repo: &Path, rebase: bool) -> Result<(), String> {
    let mode = if rebase { "--rebase" } else { "--ff-only" };
    match git(repo, &["pull", "--quiet", mode, "--autostash"]) {
        Ok(_) => Ok(()),
        Err(_) if rebase && rebase_in_progress(repo) => {
            let _ = git(repo, &["rebase", "--abort"]);
            Err(format!(
                "the rebase hit a conflict, so it was undone and nothing changed. Resolve it by hand: cd {} && git pull --rebase",
                repo.display()
            ))
        }
        Err(e) => Err(e),
    }
}

fn rebase_in_progress(repo: &Path) -> bool {
    ["rebase-merge", "rebase-apply"].iter().any(|dir| git_path_exists(repo, dir))
}

/// Pushes the current branch, setting an upstream on first push.
pub fn push(repo: &Path, s: &Status) -> Result<String, String> {
    if s.branch == "(detached)" {
        return Err("detached HEAD, nothing to push".into());
    }
    if s.tracking {
        git(repo, &["push", "--quiet"])?;
        return Ok(format!("pushed to {}", s.upstream.as_deref().unwrap_or("upstream")));
    }
    let remotes = git(repo, &["remote"])?;
    let remote = if remotes.lines().any(|r| r == "origin") {
        "origin"
    } else {
        remotes.lines().next().ok_or("no remote to push to")?
    };
    git(repo, &["push", "--quiet", "--set-upstream", remote, "HEAD"])?;
    Ok(format!("pushed {} to {remote}", s.branch))
}

/// The repos below `root`, and the folders that were looked through to find them: a new repo can only turn up in
/// one of those, so watching them is enough to notice a clone.
pub fn discover_searching(root: &Path, depth: usize) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut out, mut searched) = (Vec::new(), Vec::new());
    if is_repo(root) {
        out.push(root.to_path_buf());
    }
    walk(root, depth, &mut out, &mut searched);
    (out, searched)
}

/// The folders to watch so that every change `git status` can see shows up, without watching what git ignores
/// (`node_modules`, build output, caches): each folder holding a tracked file, non-recursively, plus the git folder
/// (HEAD, index) and its refs. A file in a new untracked folder doesn't change `git status` (it lists the folder),
/// and once it is added the index changes, which re-checks the repo and picks the folder up here.
/// `true` marks a folder to watch recursively.
pub fn watch_dirs(repo: &Path) -> Vec<(PathBuf, bool)> {
    let mut dirs = std::collections::BTreeSet::new();
    dirs.insert(repo.to_path_buf());
    for f in git(repo, &["ls-files", "-z"]).unwrap_or_default().split('\0') {
        let mut p = Path::new(f);
        while let Some(parent) = p.parent().filter(|p| !p.as_os_str().is_empty()) {
            if !dirs.insert(repo.join(parent)) {
                break;
            }
            p = parent;
        }
    }
    let mut out: Vec<(PathBuf, bool)> = dirs.into_iter().map(|d| (d, false)).collect();
    if let Ok(g) = git(repo, &["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"]) {
        let mut lines = g.lines().map(PathBuf::from);
        if let (Some(git_dir), Some(common)) = (lines.next(), lines.next()) {
            if git_dir != common {
                out.push((git_dir, false));
            }
            out.push((common.join("refs"), true));
            out.push((common, false));
        }
    }
    out
}

/// A stray or empty `.git` folder doesn't make a repo; a real one has a HEAD, and a linked worktree's `.git` is a `gitdir:` file.
fn is_repo(p: &Path) -> bool {
    let dot = p.join(".git");
    if dot.is_dir() {
        dot.join("HEAD").is_file()
    } else {
        std::fs::read_to_string(&dot).is_ok_and(|s| s.starts_with("gitdir:"))
    }
}

/// Where a linked worktree keeps its HEAD, index and refs: its own folder in the main repo's `.git`, and that `.git`.
/// Empty for an ordinary repo, whose `.git` is inside it, and for a `.git` file that doesn't point at that layout
/// (`<main>/.git/worktrees/<name>`), so a hand-made one can't get `/` or the home folder watched.
pub fn linked_git_dirs(repo: &Path) -> Vec<PathBuf> {
    let Ok(s) = std::fs::read_to_string(repo.join(".git")) else { return Vec::new() };
    let Some(gitdir) = s.trim().strip_prefix("gitdir:").and_then(|g| repo.join(g.trim()).canonicalize().ok()) else {
        return Vec::new();
    };
    let Some(worktrees) = gitdir.parent().filter(|p| p.file_name().is_some_and(|n| n == "worktrees")) else {
        return Vec::new();
    };
    let Some(common) = worktrees.parent() else { return Vec::new() };
    let commondir = std::fs::read_to_string(gitdir.join("commondir")).ok().and_then(|c| gitdir.join(c.trim()).canonicalize().ok());
    if commondir.as_deref() != Some(common) || !gitdir.join("HEAD").is_file() || !common.join("HEAD").is_file() {
        return Vec::new();
    }
    vec![gitdir.clone(), common.to_path_buf()]
}

fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>, searched: &mut Vec<PathBuf>) {
    if depth == 0 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    searched.push(dir.to_path_buf());
    let mut dirs: Vec<PathBuf> = rd
        .filter_map(|e| e.ok())
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            !n.starts_with('.') && n != "node_modules"
        })
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()));
    for d in dirs {
        if is_repo(&d) {
            out.push(d);
        } else {
            walk(&d, depth - 1, out, searched);
        }
    }
}

pub fn status(repo: &Path) -> Result<Status, String> {
    let raw = git(repo, &["status", "--porcelain=v2", "--branch", "--show-stash", "-z"])?;
    let mut s = Status::default();
    let mut recs = raw.split('\0');
    while let Some(rec) = recs.next() {
        if let Some(h) = rec.strip_prefix("# ") {
            if let Some(v) = h.strip_prefix("branch.head ") {
                s.branch = v.to_string();
            } else if let Some(v) = h.strip_prefix("branch.upstream ") {
                s.upstream = Some(v.to_string());
            } else if let Some(v) = h.strip_prefix("branch.ab ") {
                s.tracking = true;
                for part in v.split(' ') {
                    if let Some(n) = part.strip_prefix('+') {
                        s.ahead = n.parse().unwrap_or(0);
                    } else if let Some(n) = part.strip_prefix('-') {
                        s.behind = n.parse().unwrap_or(0);
                    }
                }
            } else if h == "branch.oid (initial)" {
                s.initial = true;
            } else if let Some(v) = h.strip_prefix("stash ") {
                s.stashes = v.parse().unwrap_or(0);
            }
            continue;
        }
        match rec.chars().next() {
            Some('1') => {
                let f: Vec<&str> = rec.splitn(9, ' ').collect();
                if f.len() == 9 {
                    s.add(f[1], f[2], f[8]);
                }
            }
            Some('2') => {
                let f: Vec<&str> = rec.splitn(10, ' ').collect();
                recs.next(); // original path of the rename
                if f.len() == 10 {
                    s.add(f[1], f[2], f[9]);
                }
            }
            Some('u') => {
                let f: Vec<&str> = rec.splitn(11, ' ').collect();
                if f.len() == 11 {
                    s.conflicts += 1;
                    s.files.push(FileChange { code: "UU".into(), path: f[10].into(), ..Default::default() });
                }
            }
            Some('?') => {
                s.untracked += 1;
                s.files.push(FileChange { code: "??".into(), path: rec[2..].into(), ..Default::default() });
            }
            _ => {}
        }
    }

    if s.staged + s.unstaged + s.conflicts > 0 {
        let numstat = if s.initial {
            git(repo, &["diff", "--cached", "--numstat"]).unwrap_or_default()
                + &git(repo, &["diff", "--numstat"]).unwrap_or_default()
        } else {
            git(repo, &["diff", "HEAD", "--numstat"]).unwrap_or_default()
        };
        for line in numstat.lines() {
            let mut p = line.splitn(3, '\t');
            let (Some(a), Some(d), Some(path)) = (p.next(), p.next(), p.next()) else { continue };
            let (a, d) = (a.parse::<u32>().ok(), d.parse::<u32>().ok());
            s.insertions += a.unwrap_or(0);
            s.deletions += d.unwrap_or(0);
            if let Some(f) = s.files.iter_mut().find(|f| f.path == path) {
                f.added = Some(f.added.unwrap_or(0) + a.unwrap_or(0));
                f.removed = Some(f.removed.unwrap_or(0) + d.unwrap_or(0));
            }
        }
    }

    if !s.initial {
        if let Ok(out) = git(repo, &["log", "-1", "--format=%ct%x09%s"]) {
            if let Some((ts, subject)) = out.trim_end().split_once('\t') {
                s.last_commit_ts = ts.parse().ok();
                s.last_commit_subject = subject.to_string();
            }
        }
        let range: Option<&[&str]> = if s.tracking {
            s.has_remote = true;
            (s.ahead > 0).then_some(&["@{u}..HEAD"][..])
        } else {
            s.has_remote = git(repo, &["remote"]).map(|r| !r.trim().is_empty()).unwrap_or(false);
            s.has_remote.then_some(&["HEAD", "--not", "--remotes"][..])
        };
        if s.tracking && s.behind > 0 {
            let max = format!("--max-count={INCOMING_MAX}");
            if let Ok(out) = git(repo, &["log", &max, "--format=%h%x09%ct%x09%s", "HEAD..@{u}"]) {
                s.incoming = out.lines().map(String::from).collect();
            }
        }
        if let Some(range) = range {
            let mut args = vec!["log", "--format=%h %s"];
            args.extend_from_slice(range);
            if let Ok(out) = git(repo, &args) {
                let lines: Vec<String> = out.lines().map(String::from).collect();
                s.unpushed_count = lines.len() as u32;
                s.unpushed = lines.into_iter().take(30).collect();
            }
        }
    }
    Ok(s)
}

/// How many incoming commits the detail page lists; `d` shows them all.
pub const INCOMING_MAX: usize = 50;

/// One commit in the recent-commits view.
#[derive(Clone)]
pub struct LogCommit {
    pub hash: String,
    pub short: String,
    /// Committer time, so a commit that was just rebased or cherry-picked counts as new.
    pub ts: i64,
    pub author: String,
    /// The branch it was reached from: `develop`, `origin/main`, or `HEAD` when detached.
    pub branch: String,
    pub subject: String,
    pub size: Size,
    /// On a local branch but on no remote branch yet. Never set in a repo without a remote, where nothing is pushed.
    pub unpushed: bool,
    /// When a re-check first saw it; `None` for commits that were already there on the first scan.
    pub arrived: Option<std::time::Instant>,
}

/// How big a commit is: files changed, lines added and removed.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Size {
    pub files: u32,
    pub added: u32,
    pub removed: u32,
}

/// How far back the recent-commits view reads; shorter periods are cut from this in memory.
pub const RECENT_DAYS: u32 = 7;
/// A cap per repo, so a repo with a flood of commits can't slow every re-check down.
const RECENT_MAX: usize = 300;

/// Commits from the last `RECENT_DAYS` days on any local or remote branch, newest first, merges left out.
///
/// Local and remote-only commits are read separately, because git names a commit after the first ref that reaches
/// it: read together, a pushed commit at the tip of `origin/main` would be called `origin/main` even when it is on
/// the `main` you have checked out, as soon as you have local commits on top of it.
pub fn recent(repo: &Path) -> Result<Vec<LogCommit>, String> {
    let since = format!("--since={RECENT_DAYS}.days.ago");
    let read = |revs: &[&str]| -> Result<Vec<LogCommit>, String> {
        let max = format!("--max-count={RECENT_MAX}");
        let mut args = vec!["log", "--no-merges", "--date-order", "--source", &since, &max];
        args.push("--format=%H%x09%h%x09%ct%x09%aN%x09%S%x09%s");
        args.extend_from_slice(revs);
        Ok(git(repo, &args)?.lines().filter_map(parse_log_line).collect())
    };
    let mut log = read(&["--branches", "HEAD"])?;
    let has_remote = git(repo, &["remote"]).is_ok_and(|r| !r.trim().is_empty());
    if has_remote {
        let local = git(repo, &["rev-list", &since, "--branches", "HEAD", "--not", "--remotes"]).unwrap_or_default();
        let local: std::collections::HashSet<&str> = local.lines().collect();
        for c in &mut log {
            c.unpushed = local.contains(c.hash.as_str());
        }
        // Commits only a remote has: a teammate's branch, or ones you haven't pulled yet.
        log.extend(read(&["--exclude=*/HEAD", "--remotes", "--not", "--branches", "HEAD"]).unwrap_or_default());
        // A stable sort keeps git's order among commits made in the same second, so a parent never shows above its child.
        log.sort_by_key(|c| std::cmp::Reverse(c.ts));
        log.truncate(RECENT_MAX);
    }
    let sizes = sizes(repo, log.iter().map(|c| c.hash.as_str()));
    for c in &mut log {
        c.size = sizes.get(&c.hash).copied().unwrap_or_default();
    }
    Ok(log)
}

/// One `%H %h %ct %aN %S %s` line (tab-separated) of `recent`'s log.
fn parse_log_line(line: &str) -> Option<LogCommit> {
    let mut p = line.splitn(6, '\t');
    let (hash, short, ts, author, source) = (p.next()?, p.next()?, p.next()?, p.next()?, p.next()?);
    let branch = source.strip_prefix("refs/heads/").or_else(|| source.strip_prefix("refs/remotes/")).unwrap_or(source);
    Some(LogCommit {
        hash: hash.into(),
        short: short.into(),
        ts: ts.parse().ok()?,
        author: author.into(),
        branch: branch.into(),
        subject: p.next().unwrap_or_default().into(),
        size: Size::default(),
        unpushed: false,
        arrived: None,
    })
}

/// Commit sizes by hash. A commit never changes, so each one is diffed once per run and remembered.
fn sizes<'a>(repo: &Path, hashes: impl Iterator<Item = &'a str>) -> std::collections::HashMap<String, Size> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static KNOWN: OnceLock<Mutex<HashMap<String, Size>>> = OnceLock::new();
    let known = KNOWN.get_or_init(Default::default);
    let hashes: Vec<&str> = hashes.collect();
    let missing: Vec<&str> = {
        let k = known.lock().unwrap();
        hashes.iter().copied().filter(|h| !k.contains_key(*h)).collect()
    };
    if !missing.is_empty() {
        let mut args = vec!["log", "--no-walk=unsorted", "--no-ext-diff", "--no-textconv", "--shortstat", "--format=%x01%H"];
        args.extend(&missing);
        if let Ok(out) = git(repo, &args) {
            let mut k = known.lock().unwrap();
            let mut current: Option<&str> = None;
            for line in out.lines() {
                if let Some(h) = line.strip_prefix('\u{1}') {
                    // A commit with no changes has no stat line, so it is recorded as empty right away.
                    k.insert(h.to_string(), Size::default());
                    current = Some(h);
                } else if let (Some(h), true) = (current, line.contains("changed")) {
                    k.insert(h.to_string(), parse_shortstat(line));
                }
            }
        }
    }
    let k = known.lock().unwrap();
    hashes.iter().filter_map(|h| Some((h.to_string(), *k.get(*h)?))).collect()
}

/// `" 3 files changed, 10 insertions(+), 2 deletions(-)"`
fn parse_shortstat(line: &str) -> Size {
    let mut s = Size::default();
    for part in line.split(',') {
        let n: u32 = part.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0);
        if part.contains("changed") {
            s.files = n;
        } else if part.contains("insertion") {
            s.added = n;
        } else if part.contains("deletion") {
            s.removed = n;
        }
    }
    s
}

pub fn fetch(repo: &Path) -> Result<String, String> {
    git(repo, &["fetch", "--all", "--prune", "--quiet"])
}

pub enum SyncOutcome {
    /// Fast-forwarded over this many commits.
    Pulled(u32),
    /// Pushed this many local commits to the upstream.
    Pushed(u32),
    UpToDate,
    /// Nothing to sync (no commits, no remote, detached HEAD or no upstream); not a problem.
    Skipped,
    /// Something in the repo stopped the sync and needs a look.
    Blocked(String),
}

/// Fetch, then fast-forward a branch that is behind or push one that is ahead, without committing edits or rebasing unattended.
/// `agent` says one is in the middle of a task here, so its files are left as they are: no pull.
pub fn sync(repo: &Path, agent: bool) -> Result<SyncOutcome, String> {
    let s = status(repo)?;
    if s.initial {
        return Ok(SyncOutcome::Skipped);
    }
    if !s.has_remote {
        return Ok(SyncOutcome::Skipped);
    }
    if s.branch == "(detached)" {
        return Ok(SyncOutcome::Skipped);
    }
    let in_progress = ["rebase-merge", "rebase-apply", "MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "sequencer"]
        .iter()
        .any(|name| git_path_exists(repo, name));
    if s.conflicts > 0 || in_progress {
        return Ok(SyncOutcome::Blocked("resolve the current Git operation or conflicts first".into()));
    }
    fetch(repo).map_err(|e| format!("fetch failed: {e}"))?;
    // The dashboard's ahead/behind counts can be stale until the fetch completes.
    let s = status(repo)?;
    if !s.tracking && s.upstream.is_some() {
        return Ok(SyncOutcome::Blocked("upstream no longer exists; choose an upstream first".into()));
    }
    if !s.tracking {
        return Ok(SyncOutcome::Skipped);
    }
    if s.ahead > 0 && s.behind > 0 {
        return Ok(SyncOutcome::Blocked("branch has diverged; use u to rebase, then sync again".into()));
    }
    if s.behind > 0 && s.dirty() {
        return Ok(SyncOutcome::Blocked("commit or stash local changes before pulling".into()));
    }
    if s.behind > 0 && agent {
        return Ok(SyncOutcome::Blocked("an agent is in the middle of a task here; u pulls anyway".into()));
    }
    if s.behind > 0 {
        // Integrate the upstream we just fetched. No second fetch or automatic stash is needed.
        git(repo, &["merge", "--ff-only", "--quiet", "@{u}"]).map_err(|e| format!("fast-forward failed: {e}"))?;
        return Ok(SyncOutcome::Pulled(s.behind));
    }
    if s.ahead > 0 {
        // Only commits are pushed; uncommitted edits stay in the working tree.
        push(repo, &s).map_err(|e| format!("push failed: {e}"))?;
        return Ok(SyncOutcome::Pushed(s.ahead));
    }
    Ok(SyncOutcome::UpToDate)
}

fn git_path_exists(repo: &Path, name: &str) -> bool {
    git(repo, &["rev-parse", "--git-path", name])
        .map(|p| {
            let p = PathBuf::from(p.trim());
            if p.is_relative() { repo.join(p) } else { p }.exists()
        })
        .unwrap_or(false)
}

const LOG_PATCH: [&str; 7] =
    ["log", "--no-color", "--no-ext-diff", "--no-textconv", "--stat", "--patch", "--format=fuller"];

/// Commits on this branch that the remote doesn't have yet, with their patches.
pub fn unpushed_log(repo: &Path, s: &Status) -> String {
    if s.unpushed_count == 0 {
        return String::new();
    }
    let mut a = LOG_PATCH.to_vec();
    if s.tracking {
        a.push("@{u}..HEAD");
    } else {
        a.extend_from_slice(&["HEAD", "--not", "--remotes"]);
    }
    git(repo, &a).unwrap_or_default()
}

/// Commits on the upstream that `u` would pull in.
pub fn incoming_log(repo: &Path, s: &Status) -> String {
    if !s.tracking || s.behind == 0 {
        return String::new();
    }
    let mut a = LOG_PATCH.to_vec();
    a.push("HEAD..@{u}");
    git(repo, &a).unwrap_or_default()
}

pub fn show(repo: &Path, hash: &str) -> String {
    git(repo, &["show", "--no-color", "--no-ext-diff", "--no-textconv", "--stat", "--patch", "--format=fuller", hash])
        .unwrap_or_else(|e| format!("git show failed: {e}"))
}

/// The diff of one changed file; for an untracked file, its contents.
pub fn file_diff(repo: &Path, initial: bool, f: &FileChange) -> String {
    if f.code == "??" {
        if f.path.ends_with('/') {
            let files = git(repo, &["ls-files", "--others", "--exclude-standard", "--", &f.path]).unwrap_or_default();
            let list: String = files.lines().map(|l| format!("?? {l}\n")).collect();
            return format!("### New folder {} (untracked)\n\n{list}", f.path);
        }
        return match std::fs::read(repo.join(&f.path)) {
            Ok(b) if b.iter().take(8000).any(|&c| c == 0) => {
                format!("### New file {} (untracked, binary, {} bytes)", f.path, b.len())
            }
            Ok(b) => {
                let body: String = String::from_utf8_lossy(&b).lines().map(|l| format!("+{l}\n")).collect();
                format!("### New file {} (untracked)\n\n{body}", f.path)
            }
            Err(e) => format!("Could not read {}: {e}", f.path),
        };
    }
    let run = |base: &[&str]| {
        let mut a = vec!["diff", "--no-color", "--no-ext-diff", "--no-textconv"];
        a.extend_from_slice(base);
        a.extend_from_slice(&["--", &f.path]);
        git(repo, &a).unwrap_or_default()
    };
    let d = if initial { run(&["--cached"]) + &run(&[]) } else { run(&["HEAD"]) };
    if d.trim().is_empty() {
        "No line changes (a mode change, or a submodule)".into()
    } else {
        d
    }
}

/// Lockfiles and minified output only add noise to an AI summary. Secrets are not handled here but by
/// `without_secret_files`, so one rule (`looks_secret`) decides for tracked and untracked files alike.
const NOISE: [&str; 6] = [
    ":(exclude)*package-lock.json",
    ":(exclude)*.lock",
    ":(exclude)*pnpm-lock.yaml",
    ":(exclude)*Package.resolved",
    ":(exclude)*.min.js",
    ":(exclude)*.map",
];

/// Staged and unstaged changes to tracked files.
pub fn diff(repo: &Path, initial: bool, skip_noise: bool) -> String {
    let run = |base: &[&str]| {
        let mut a: Vec<&str> = vec!["diff", "--no-color", "--no-ext-diff", "--no-textconv"];
        a.extend_from_slice(base);
        if skip_noise {
            a.extend_from_slice(&["--", "."]);
            a.extend_from_slice(&NOISE);
        }
        git(repo, &a).unwrap_or_default()
    };
    if initial {
        run(&["--cached"]) + &run(&[])
    } else {
        run(&["HEAD"])
    }
}

/// Drops every file section of a unified diff whose old or new path looks secret, so renames and
/// mixed-case names are caught too. Returns the filtered diff and how many files were dropped.
pub fn without_secret_files(diff: &str) -> (String, usize) {
    let mut out = String::with_capacity(diff.len());
    let (mut skipping, mut dropped) = (false, 0);
    for line in diff.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            skipping = diff_paths(rest.trim_end()).iter().any(|p| looks_secret(p));
            dropped += skipping as usize;
        }
        if !skipping {
            out.push_str(line);
        }
    }
    (out, dropped)
}

/// Both paths from the rest of a `diff --git a/<old> b/<new>` header. Ambiguous splits (paths containing
/// " b/") yield every candidate, so a secret can't hide behind an odd name.
fn diff_paths(rest: &str) -> Vec<String> {
    let rest = rest.replace('"', "");
    let mut paths = vec![rest.clone()];
    for (i, _) in rest.match_indices(" b/") {
        paths.push(rest[..i].trim_start_matches("a/").to_string());
        paths.push(rest[i + 3..].to_string());
    }
    paths
}

/// Files whose contents must never go into an AI prompt; only their names are listed.
pub fn looks_secret(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    name == ".env"
        || name.starts_with(".env.")
        || name.contains("id_rsa")
        || name.contains("id_ed25519")
        || name.contains("credentials")
        || name.contains("secret")
        || [".pem", ".key", ".p8", ".p12", ".keystore", ".mobileprovision"].iter().any(|ext| name.ends_with(ext))
}

pub fn untracked_files(repo: &Path) -> Vec<String> {
    git(repo, &["ls-files", "--others", "--exclude-standard", "-z"])
        .unwrap_or_default()
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// How many days and weeks the activity graphs cover.
pub const DAYS: usize = 42;
pub const WEEKS: usize = 24;

#[derive(Clone, Default)]
pub struct Author {
    pub name: String,
    pub commits: u32,
    pub added: u32,
    pub removed: u32,
}

/// Commit activity across all branches (merges left out), for the detail page.
#[derive(Clone, Default)]
pub struct Activity {
    pub total_commits: u32,
    pub first_commit_ts: Option<i64>,
    /// Today as days since 1970-01-01, in local time.
    pub today: i64,
    /// Commits per day, oldest first; the last one is today.
    pub days: Vec<u32>,
    /// Commits per week (weeks start on Monday), oldest first; the last one is this week.
    pub weeks: Vec<u32>,
    /// Authors over the `WEEKS` window, most commits first.
    pub authors: Vec<Author>,
}

pub fn activity(repo: &Path) -> Result<Activity, String> {
    let today = local_today();
    let this_monday = today - weekday(today);
    let first_day = this_monday - 7 * (WEEKS as i64 - 1);
    let since = format!("--since={}.days.ago", today - first_day + 1);
    let log = git(
        repo,
        &[
            "log",
            "--exclude=refs/stash",
            "--all",
            "--no-merges",
            &since,
            "--date=format-local:%Y-%m-%d",
            "--format=%x01%ad%x09%aN",
            "--shortstat",
        ],
    )?;
    let mut a = Activity { today, days: vec![0; DAYS], weeks: vec![0; WEEKS], ..Default::default() };
    let mut authors: Vec<Author> = Vec::new();
    let mut current: Option<usize> = None;
    for line in log.lines() {
        if let Some(rest) = line.strip_prefix('\u{1}') {
            current = None;
            let Some((date, name)) = rest.split_once('\t') else { continue };
            let Some(day) = parse_day(date) else { continue };
            if day < first_day || day > today {
                continue;
            }
            let back = (today - day) as usize;
            if back < DAYS {
                a.days[DAYS - 1 - back] += 1;
            }
            let weeks_back = ((this_monday - (day - weekday(day))) / 7) as usize;
            if weeks_back < WEEKS {
                a.weeks[WEEKS - 1 - weeks_back] += 1;
            }
            let i = match authors.iter().position(|x| x.name == name) {
                Some(i) => i,
                None => {
                    authors.push(Author { name: name.to_string(), ..Default::default() });
                    authors.len() - 1
                }
            };
            authors[i].commits += 1;
            current = Some(i);
        } else if let (Some(i), true) = (current, line.contains("changed")) {
            // " 3 files changed, 10 insertions(+), 2 deletions(-)"
            for part in line.split(',') {
                let n: u32 = part.split_whitespace().next().and_then(|n| n.parse().ok()).unwrap_or(0);
                if part.contains("insertion") {
                    authors[i].added += n;
                } else if part.contains("deletion") {
                    authors[i].removed += n;
                }
            }
        }
    }
    authors.sort_by(|x, y| y.commits.cmp(&x.commits).then_with(|| x.name.cmp(&y.name)));
    a.authors = authors;
    a.total_commits = git(repo, &["rev-list", "--count", "--no-merges", "--exclude=refs/stash", "--all"])
        .ok()
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or(0);
    a.first_commit_ts = git(repo, &["log", "--exclude=refs/stash", "--all", "--max-parents=0", "--format=%ct"])
        .ok()
        .and_then(|out| out.lines().filter_map(|l| l.trim().parse().ok()).min());
    Ok(a)
}

/// The local time zone's offset from UTC in seconds, from `date +%z` (`+0200`); 0 if that isn't available.
pub fn utc_offset() -> i64 {
    let out = Command::new("date").arg("+%z").stderr(Stdio::null()).output().ok();
    let z = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let (sign, hhmm) = match z.split_at_checked(1) {
        Some(("-", rest)) => (-1, rest),
        Some(("+", rest)) => (1, rest),
        _ => return 0,
    };
    match (hhmm.get(..2).and_then(|h| h.parse::<i64>().ok()), hhmm.get(2..4).and_then(|m| m.parse::<i64>().ok())) {
        (Some(h), Some(m)) => sign * (h * 3_600 + m * 60),
        _ => 0,
    }
}

/// Today's local date as days since 1970-01-01, from `date`; UTC if that isn't available.
fn local_today() -> i64 {
    Command::new("date")
        .arg("+%Y-%m-%d")
        .stderr(Stdio::null())
        .output()
        .ok()
        .and_then(|o| parse_day(String::from_utf8_lossy(&o.stdout).trim()))
        .unwrap_or_else(|| {
            let secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            secs.div_euclid(86_400)
        })
}

fn parse_day(s: &str) -> Option<i64> {
    let mut p = s.splitn(3, '-').map(|n| n.parse::<i64>().ok());
    Some(days_from_civil(p.next()??, p.next()??, p.next()??))
}

/// Monday is 0. 1970-01-01 was a Thursday.
pub fn weekday(day: i64) -> i64 {
    (day + 3).rem_euclid(7)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The (year, month, day) for days since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 }, m, d)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub struct TestDir(pub PathBuf);

    impl TestDir {
        pub fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!("gitglance-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn setup() -> (TestDir, PathBuf, PathBuf, PathBuf) {
        let dir = TestDir::new();
        let remote = dir.0.join("remote.git");
        git(&dir.0, &["init", "--bare", "--initial-branch=main", remote.to_str().unwrap()]).unwrap();
        let local = dir.0.join("local");
        let peer = dir.0.join("peer");
        git(&dir.0, &["clone", remote.to_str().unwrap(), local.to_str().unwrap()]).unwrap();
        commit(&local, "base", "base");
        git(&local, &["push", "--set-upstream", "origin", "main"]).unwrap();
        git(&dir.0, &["clone", remote.to_str().unwrap(), peer.to_str().unwrap()]).unwrap();
        (dir, remote, local, peer)
    }

    fn commit(repo: &Path, file: &str, content: &str) {
        std::fs::write(repo.join(file), content).unwrap();
        git(repo, &["add", "--", file]).unwrap();
        git(repo, &["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "-m", content]).unwrap();
    }

    fn head(repo: &Path) -> String {
        git(repo, &["rev-parse", "HEAD"]).unwrap()
    }

    #[test]
    fn discard_restores_tracked_files_and_deletes_new_ones() {
        let (_dir, _, local, _) = setup();
        commit(&local, "kept", "original\n");
        std::fs::write(local.join("kept"), "tweaked\n").unwrap();
        std::fs::write(local.join("base"), "staged edit").unwrap();
        git(&local, &["add", "base"]).unwrap();
        std::fs::write(local.join("base"), "staged, then edited again").unwrap();
        std::fs::write(local.join("scratch"), "new").unwrap();
        std::fs::create_dir(local.join("tmp")).unwrap();
        std::fs::write(local.join("tmp/a"), "new").unwrap();
        std::fs::write(local.join("added"), "new").unwrap();
        git(&local, &["add", "added"]).unwrap();
        let s = status(&local).unwrap();
        assert_eq!(s.files.len(), 5);
        for f in &s.files {
            discard(&local, f).unwrap_or_else(|e| panic!("{}: {e}", f.path));
        }
        assert!(status(&local).unwrap().files.is_empty(), "everything is back to the last commit");
        assert_eq!(std::fs::read_to_string(local.join("kept")).unwrap(), "original\n");
        assert_eq!(std::fs::read_to_string(local.join("base")).unwrap(), "base");
        assert!(!local.join("scratch").exists() && !local.join("tmp").exists() && !local.join("added").exists());

        git(&local, &["mv", "kept", "moved"]).unwrap();
        let s = status(&local).unwrap();
        assert!(discard(&local, &s.files[0]).is_err(), "renames are left alone");
    }

    #[test]
    fn linked_git_dirs_follow_real_worktrees_only() {
        let (dir, _, local, _) = setup();
        assert!(linked_git_dirs(&local).is_empty(), "an ordinary repo keeps its git folder inside");
        let wt = dir.0.join("wt");
        git(&local, &["worktree", "add", "-b", "wt", wt.to_str().unwrap()]).unwrap();
        let common = local.join(".git").canonicalize().unwrap();
        assert_eq!(linked_git_dirs(&wt), vec![common.join("worktrees/wt"), common]);
        let fake = dir.0.join("fake");
        std::fs::create_dir(&fake).unwrap();
        std::fs::write(fake.join(".git"), "gitdir: /\n").unwrap();
        assert!(linked_git_dirs(&fake).is_empty(), "a hand-made .git file must not get / watched");
    }

    #[test]
    fn sync_fetches_before_fast_forwarding_and_is_idempotent() {
        let (_dir, _, local, peer) = setup();
        commit(&peer, "incoming", "incoming");
        git(&peer, &["push"]).unwrap();
        assert_eq!(status(&local).unwrap().behind, 0, "counts are stale before fetch");
        assert!(matches!(sync(&local, true).unwrap(), SyncOutcome::Blocked(m) if m.contains("agent")));
        assert!(matches!(sync(&local, false).unwrap(), SyncOutcome::Pulled(1)));
        assert_eq!(head(&local), head(&peer));
        assert!(matches!(sync(&local, false).unwrap(), SyncOutcome::UpToDate));
    }

    #[test]
    fn sync_pushes_local_commits_but_leaves_staged_and_untracked_edits_uncommitted() {
        let (_dir, remote, local, _) = setup();
        commit(&local, "outgoing", "outgoing");
        commit(&local, "outgoing2", "outgoing2");
        std::fs::write(local.join("base"), "uncommitted").unwrap();
        git(&local, &["add", "base"]).unwrap();
        std::fs::write(local.join("untracked"), "untracked").unwrap();
        let before = git(&local, &["status", "--porcelain"]).unwrap();
        let local_head = head(&local);
        assert!(matches!(sync(&local, false).unwrap(), SyncOutcome::Pushed(2)));
        assert_eq!(head(&remote), local_head);
        assert_eq!(head(&local), local_head);
        assert_eq!(git(&local, &["status", "--porcelain"]).unwrap(), before);
        assert_eq!(std::fs::read_to_string(local.join("base")).unwrap(), "uncommitted");
        assert!(matches!(sync(&local, false).unwrap(), SyncOutcome::UpToDate));
    }

    #[test]
    fn sync_reports_push_failures() {
        let (dir, remote, local, _) = setup();
        let remote_head = head(&remote);
        commit(&local, "outgoing", "outgoing");
        git(&local, &["remote", "set-url", "--push", "origin", dir.0.join("missing.git").to_str().unwrap()]).unwrap();
        assert!(sync(&local, false).err().unwrap().contains("push failed"));
        assert_eq!(head(&remote), remote_head);
    }

    #[test]
    fn sync_skips_diverged_branches_without_rewriting_commits() {
        let (_dir, remote, local, peer) = setup();
        commit(&local, "outgoing", "outgoing");
        commit(&peer, "incoming", "incoming");
        git(&peer, &["push"]).unwrap();
        let (local_head, remote_head) = (head(&local), head(&remote));
        assert!(matches!(sync(&local, false).unwrap(), SyncOutcome::Blocked(m) if m.contains("diverged")));
        assert_eq!(head(&local), local_head);
        assert_eq!(head(&remote), remote_head);
        assert!(!rebase_in_progress(&local));
    }

    #[test]
    fn sync_skips_dirty_incoming_repos_and_preserves_edits() {
        let (_dir, _, local, peer) = setup();
        commit(&peer, "base", "remote edit");
        git(&peer, &["push"]).unwrap();
        std::fs::write(local.join("base"), "local edit").unwrap();
        let before = head(&local);
        assert!(matches!(sync(&local, false).unwrap(), SyncOutcome::Blocked(m) if m.contains("local changes")));
        assert_eq!(head(&local), before);
        assert_eq!(std::fs::read_to_string(local.join("base")).unwrap(), "local edit");
        assert_eq!(status(&local).unwrap().stashes, 0);
    }

    #[test]
    fn sync_skips_branches_without_an_upstream_and_deleted_upstreams() {
        let (_dir, remote, local, peer) = setup();
        git(&local, &["checkout", "-b", "feature"]).unwrap();
        commit(&local, "feature", "feature");
        assert!(matches!(sync(&local, false).unwrap(), SyncOutcome::Skipped));
        assert!(status(&local).unwrap().upstream.is_none());
        assert!(git(&remote, &["rev-parse", "--verify", "refs/heads/feature"]).is_err());
        git(&local, &["push", "--set-upstream", "origin", "feature"]).unwrap();
        git(&peer, &["push", "origin", "--delete", "feature"]).unwrap();
        assert!(matches!(sync(&local, false).unwrap(), SyncOutcome::Blocked(m) if m.contains("upstream no longer exists")));
        assert!(git(&remote, &["rev-parse", "--verify", "refs/heads/feature"]).is_err());
    }

    #[test]
    fn sync_reports_fetch_failures() {
        let (dir, _, local, _) = setup();
        commit(&local, "outgoing", "outgoing");
        git(&local, &["remote", "set-url", "origin", dir.0.join("missing.git").to_str().unwrap()]).unwrap();
        assert!(sync(&local, false).err().unwrap().contains("fetch failed"));
    }

    #[test]
    fn sync_skips_detached_and_in_progress_repos() {
        let (_dir, _, local, _) = setup();
        git(&local, &["checkout", "--detach"]).unwrap();
        assert!(matches!(sync(&local, false).unwrap(), SyncOutcome::Skipped));
        git(&local, &["checkout", "main"]).unwrap();
        std::fs::create_dir(local.join(".git/rebase-merge")).unwrap();
        assert!(matches!(sync(&local, false).unwrap(), SyncOutcome::Blocked(m) if m.contains("current Git operation")));
    }

    #[test]
    fn discard_puts_a_submodule_back_on_the_recorded_commit_unless_work_would_be_lost() {
        let (dir, _, local, _) = setup();
        let lib = dir.0.join("lib");
        git(&dir.0, &["init", "--quiet", "--initial-branch=main", lib.to_str().unwrap()]).unwrap();
        commit(&lib, "f", "one");
        commit(&lib, "f", "two");
        git(&local, &["-c", "protocol.file.allow=always", "submodule", "add", "--quiet", lib.to_str().unwrap(), "lib"]).unwrap();
        commit(&local, "base", "with lib");
        let recorded = head(&local.join("lib")).trim().to_string();
        let changed = || status(&local).unwrap().files.into_iter().find(|f| f.path == "lib");
        assert!(changed().is_none());

        // An older commit that a branch still holds: back to the recorded one.
        git(&local.join("lib"), &["checkout", "--quiet", "HEAD~1"]).unwrap();
        let f = changed().expect("the submodule moved");
        assert!(f.submodule.is_some());
        discard(&local, &f).unwrap();
        assert_eq!(head(&local.join("lib")).trim(), recorded);
        assert!(changed().is_none());

        // Changes inside it, or a commit no branch holds, would be lost: refused, and nothing moves.
        std::fs::write(local.join("lib/f"), "edited").unwrap();
        assert!(discard(&local, &changed().unwrap()).unwrap_err().contains("changes inside"));
        commit(&local.join("lib"), "f", "detached");
        let orphan = head(&local.join("lib"));
        git(&local.join("lib"), &["checkout", "--quiet", "--detach"]).unwrap();
        git(&local.join("lib"), &["branch", "--quiet", "-f", "main", &recorded]).unwrap();
        assert!(discard(&local, &changed().unwrap()).unwrap_err().contains("on no branch"));
        assert_eq!(head(&local.join("lib")), orphan);
    }

    #[test]
    fn watch_dirs_cover_tracked_folders_and_git_but_not_ignored_ones() {
        let (_dir, _, local, _) = setup();
        for d in ["src/deep", "node_modules/pkg/lib", "scratch"] {
            std::fs::create_dir_all(local.join(d)).unwrap();
        }
        std::fs::write(local.join(".gitignore"), "node_modules/\n").unwrap();
        std::fs::write(local.join("node_modules/pkg/lib/x.js"), "").unwrap();
        std::fs::write(local.join("scratch/notes"), "").unwrap();
        commit(&local, "src/deep/a.rs", "a");
        let dirs = watch_dirs(&local);
        let git_dir = local.join(".git").canonicalize().unwrap();
        let has = |p: &Path, recursive: bool| dirs.contains(&(p.to_path_buf(), recursive));
        assert!(has(&local, false) && has(&local.join("src"), false) && has(&local.join("src/deep"), false), "{dirs:?}");
        assert!(has(&git_dir, false) && has(&git_dir.join("refs"), true), "{dirs:?}");
        assert!(!dirs.iter().any(|(d, _)| d.starts_with(local.join("node_modules")) || d.starts_with(local.join("scratch"))), "{dirs:?}");
        assert_eq!(dirs.len(), 5, "{dirs:?}");
    }

    #[test]
    fn discover_skips_folders_with_an_empty_git_dir() {
        let dir = TestDir::new();
        std::fs::create_dir(dir.0.join(".git")).unwrap();
        let group = dir.0.join("group");
        std::fs::create_dir_all(group.join(".git")).unwrap();
        let repo = group.join("repo");
        git(&dir.0, &["init", "--quiet", repo.to_str().unwrap()]).unwrap();
        commit(&repo, "base", "base");
        let linked = dir.0.join("linked");
        git(&repo, &["worktree", "add", "--quiet", "-b", "side", linked.to_str().unwrap()]).unwrap();
        let (repos, searched) = discover_searching(&dir.0, 3);
        assert_eq!(repos, vec![group.join("repo"), linked]);
        assert!(searched.contains(&dir.0) && searched.contains(&group), "{searched:?}");
    }

    #[test]
    fn recent_lists_local_and_remote_branches_newest_first_without_merges() {
        let (_dir, _, local, peer) = setup();
        git(&local, &["checkout", "--quiet", "-b", "feature"]).unwrap();
        commit(&local, "feature", "on feature");
        git(&local, &["checkout", "--quiet", "main"]).unwrap();
        commit(&local, "local", "on main");
        let ident = ["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "core.hooksPath=/dev/null"];
        git(&local, &[&ident[..], &["merge", "--no-ff", "--quiet", "-m", "merge feature", "feature"]].concat()).unwrap();
        commit(&peer, "incoming", "from a peer");
        git(&peer, &["push", "--quiet"]).unwrap();
        git(&local, &["fetch", "--quiet"]).unwrap();

        let log = recent(&local).unwrap();
        // `base` is on both local branches, so either name is right.
        let mut got: Vec<(&str, &str)> = log
            .iter()
            .map(|c| (c.subject.as_str(), if c.subject == "base" { "" } else { c.branch.as_str() }))
            .collect();
        got.sort();
        assert_eq!(got, [("base", ""), ("from a peer", "origin/main"), ("on feature", "feature"), ("on main", "main")]);
        assert!(log.windows(2).all(|w| w[0].ts >= w[1].ts));
        assert!(log.iter().all(|c| c.hash.len() == 40 && c.hash.starts_with(&c.short) && c.author == "Test"));
        let unpushed: Vec<&str> = log.iter().filter(|c| c.unpushed).map(|c| c.subject.as_str()).collect();
        assert_eq!(unpushed.len(), 2, "{unpushed:?}");
        assert!(unpushed.contains(&"on main") && unpushed.contains(&"on feature"));
        // A repo with no remote has nothing to push, so nothing is marked.
        git(&local, &["remote", "remove", "origin"]).unwrap();
        assert!(recent(&local).unwrap().iter().all(|c| !c.unpushed));
        // Each test commit writes one line to one file.
        assert!(log.iter().all(|c| c.size == Size { files: 1, added: 1, removed: 0 }), "{:?}", log.iter().map(|c| c.size).collect::<Vec<_>>());
    }

    #[test]
    fn recent_names_pushed_commits_by_their_local_branch_and_keeps_children_above_parents() {
        // `base` is pushed and sits at the tip of origin/main, with two local commits on top, all in the same second.
        let (_dir, _, local, _) = setup();
        commit(&local, "one", "local one");
        commit(&local, "two", "local two");
        let log = recent(&local).unwrap();
        let got: Vec<(&str, &str, bool)> = log.iter().map(|c| (c.subject.as_str(), c.branch.as_str(), c.unpushed)).collect();
        assert_eq!(got, [("local two", "main", true), ("local one", "main", true), ("base", "main", false)]);
    }

    #[test]
    fn shortstat_lines_parse() {
        assert_eq!(parse_shortstat(" 3 files changed, 10 insertions(+), 2 deletions(-)"), Size { files: 3, added: 10, removed: 2 });
        assert_eq!(parse_shortstat(" 1 file changed, 1 deletion(-)"), Size { files: 1, added: 0, removed: 1 });
    }

    #[test]
    fn dates_round_trip() {
        for day in [-1, 0, 59, 365, 11_016, 20_734, 20_735] {
            let (y, m, d) = civil_from_days(day);
            assert_eq!(days_from_civil(y, m as i64, d as i64), day);
        }
        assert_eq!(parse_day("1970-01-01"), Some(0));
        assert_eq!(civil_from_days(parse_day("2026-10-08").unwrap()), (2026, 10, 8));
        assert_eq!(weekday(parse_day("2026-10-05").unwrap()), 0); // a Monday
        assert_eq!(weekday(parse_day("2026-10-11").unwrap()), 6);
    }
}
