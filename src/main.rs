mod agents;
mod ai;
mod git;
mod ignore;
mod theme;
mod ui;
mod watch;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::TableState;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const HELP: &str = "gitglance - overview of pending git changes in every repo below a folder

USAGE:
    gitglance [DIR] [--depth N] [--summarize] [--interval SECS] [--fetch-every MINS]
    gitglance --repo [DIR]   just the repo DIR is in, opened on its details; esc quits
    gitglance update   reinstall the latest gitglance from GitHub (needs cargo)

    DIR            folder to scan (default: current directory)
    -d, --depth N  how deep to look for repos below DIR (default: 2)
    --repo         show only the repo that DIR is in, straight on its details page, and
                   quit on esc. For a side pane in a terminal (Lyn opens it with cmd+G)
    -s, --summarize
                   ask the AI for a summary of every repo with changes on start
    --no-auto-summary
                   don't summarize changes on your behalf. By default, opening a repo with
                   changes for half a second does, and so do new changes the live refresh
                   finds once they have stayed the same for 10 seconds
    -i, --interval SECS
                   changes made in other sessions show up on their own: a repo is re-checked
                   when its files change, and at most this often while they keep changing
                   (default: 5, 0 starts paused; w toggles it). Where folders can't be
                   watched, every repo is re-checked this often instead
    -F, --fetch-every MINS
                   fetch every repo in the background this often, so `behind` stays
                   current (default: 5, 0 turns it off)

Press x on a repo to ignore it. Ignored repos are listed in DIR/.gitglanceignore, one
per line as their path relative to DIR (`unops/opportunityplus`). A line hides exactly
that repo, never repos nested below it.

Press c to commit everything in a repo (Claude drafts the message) and push,
P to push commits that are already made, or u to pull in commits you are behind on.
Press U (shift+u) to sync every non-ignored repo: pull updates, or push commits already made.
Press t for a shell in the selected repo; exit it to come back.
Press tab for every agent session on this machine, whatever repo or folder it is in: what it
is about, enter to open it, m to send it a short message.
Press tab again for the repos with new commits in the last 24 hours (or hour, today, 7 days), live;
enter shows a commit.

Press A to start a Claude Code session in the selected repo, or R to resume the last
one there (claude --continue). It opens in a new terminal window (xdg-terminal-exec,
$TERMINAL, or Terminal.app on macOS), so gitglance stays live next to it; without a
desktop it runs right here. Set GITGLANCE_AGENT_CMD to start something other than claude.

Running Claude Code, Codex and Antigravity sessions show on the repo they work in:
working, idle, or needs you (Claude only, the others don't record it). Committing, pulling or discarding in a repo warns while one is
in the middle of a task there.

AI summaries run `claude -p` (model from GITGLANCE_MODEL, default haiku) and are
cached in ~/.cache/gitglance. Set GITGLANCE_AI_CMD to use any other command that
reads a prompt on stdin and prints the answer.";

const REPO_URL: &str = "https://github.com/theill/gitglance";

/// Reinstalls gitglance the way the README installs it; cargo leaves it alone if that commit is already installed.
fn self_update() -> io::Result<()> {
    println!("Updating gitglance from {REPO_URL}");
    match Command::new("cargo").args(["install", "--git", REPO_URL]).status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            eprintln!("cargo not found; install Rust from https://rustup.rs, then run gitglance update again");
            std::process::exit(1)
        }
        Err(e) => Err(e),
    }
}

pub enum SummaryState {
    None,
    Pending,
    Done(String),
    Failed(String),
}

pub struct Repo {
    pub name: String,
    /// Path relative to the scanned folder; empty for the folder itself.
    pub rel: String,
    pub path: PathBuf,
    pub status: Option<Result<git::Status, String>>,
    /// Prompt context for the AI; only present when there is something to summarize.
    pub context: Option<String>,
    pub summary: SummaryState,
    pub busy: bool,
    /// A background re-check is running; unlike `busy`, it shows no spinner.
    checking: bool,
    /// Bumped for every scan, so a slow, older result can't overwrite a newer one.
    gen: u64,
    /// When the last scan started.
    checked_at: Option<Instant>,
    /// When a file in the repo first and last changed since its last scan, as the file watcher reported it.
    touched: Option<(Instant, Instant)>,
    /// Something in its `.git` changed too (a commit, a checkout, a fetch), so the commit log needs reading again.
    refs_touched: bool,
    /// When a re-check last found something different, so the list can mark what moved.
    pub changed_at: Option<Instant>,
    /// New changes the live refresh found, waiting to stay put for `SETTLE` before the AI summarizes them.
    pub settling: Option<Instant>,
    /// Commit activity for the detail page, loaded when the repo is opened.
    pub activity: Option<Result<git::Activity, String>>,
    pub ignored: bool,
    /// Why the last sync all couldn't sync this repo; cleared by the next sync or a successful Git operation.
    pub sync_issue: Option<String>,
    /// The newest commits on any branch, for the recent-commits view; `None` until a scan could read them.
    pub log: Option<Vec<git::LogCommit>>,
    /// The agent sessions at work in this repo, the ones that need you first.
    pub agents: Vec<RepoAgent>,
}

#[derive(Clone)]
pub struct RepoAgent {
    pub session: agents::Session,
    /// The worktree of this repo it works in, when that isn't this checkout.
    pub worktree: Option<PathBuf>,
}

impl Repo {
    fn new(root: &Path, path: &Path) -> Self {
        let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned();
        let name = if rel.is_empty() {
            root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| ".".into())
        } else {
            rel.clone()
        };
        Repo {
            name,
            rel,
            path: path.to_path_buf(),
            status: None,
            context: None,
            summary: SummaryState::None,
            busy: false,
            checking: false,
            gen: 0,
            checked_at: None,
            touched: None,
            refs_touched: false,
            changed_at: None,
            settling: None,
            activity: None,
            ignored: false,
            sync_issue: None,
            log: None,
            agents: Vec::new(),
        }
    }

    pub fn attention(&self) -> bool {
        if self.ignored {
            return false;
        }
        match &self.status {
            Some(Ok(s)) => s.needs_attention(),
            Some(Err(_)) => true,
            None => false,
        }
    }

    /// Belongs in the changes-only list: pending work, a sync problem to look at, or an agent in the middle of a task.
    fn listed(&self) -> bool {
        self.attention() || (!self.ignored && (self.sync_issue.is_some() || self.agents.iter().any(|a| a.session.mid_task())))
    }

    /// The sessions in the middle of a task in this very checkout, whose files Git operations here would touch.
    pub fn agents_mid_task(&self) -> impl Iterator<Item = &agents::Session> {
        self.agents.iter().filter(|a| a.worktree.is_none() && a.session.mid_task()).map(|a| &a.session)
    }

    /// An agent may be editing files here right now, so what is there isn't finished.
    pub fn agent_working(&self) -> bool {
        self.agents_mid_task().any(|s| s.state == agents::State::Working)
    }
}

enum Msg {
    Scanned {
        path: PathBuf,
        gen: u64,
        quiet: bool,
        status: Box<Result<git::Status, String>>,
        /// `None` when the scan skipped the log because no commit or ref could have moved.
        log: Option<Result<Vec<git::LogCommit>, String>>,
        context: Option<String>,
        cached: Option<String>,
    },
    /// `context` is what was summarized, so an answer for changes that have since moved on can be dropped.
    Summarized { path: PathBuf, context: String, result: Result<String, String> },
    CommitMessage { path: PathBuf, result: Result<String, String> },
    GitDone { path: PathBuf, result: Result<String, String> },
    Synced { path: PathBuf, result: Result<git::SyncOutcome, String> },
    Activity { path: PathBuf, result: Result<git::Activity, String> },
    /// Files changed below the scanned folder, from the file watcher.
    Changed(Vec<PathBuf>),
    /// The watcher dropped events, so anything may have changed.
    ChangesLost,
    /// The watcher stopped, so nothing reports changes anymore.
    WatchFailed(String),
    /// The running sessions: Claude's, or those of the agents read from files.
    Agents { claude: bool, sessions: Vec<agents::Session>, failed: Option<String> },
    /// A Claude session started, stopped or changed state.
    AgentsTouched,
    /// What was last said in a session.
    Exchange { id: String, exchange: agents::Exchange },
    /// A message was sent to a session, or wasn't.
    Sent { name: String, result: Result<String, String> },
}

/// A Git write to run off the UI thread; it answers with the line for the notice.
type GitOp = Box<dyn FnOnce(&Path) -> Result<String, String> + Send>;

/// What can be selected and opened on the detail page, in display order.
pub enum Item {
    /// An agent's session, by its id.
    Session(String),
    Commit(String),
    File(git::FileChange),
}

pub fn detail_items(r: &Repo) -> Vec<Item> {
    let Some(Ok(s)) = &r.status else { return Vec::new() };
    r.agents
        .iter()
        .map(|a| Item::Session(a.session.id.clone()))
        .chain(s.incoming.iter().map(|c| Item::Commit(c.split('\t').next().unwrap_or_default().to_string())))
        .chain(s.unpushed.iter().map(|c| Item::Commit(c.split(' ').next().unwrap_or_default().to_string())))
        .chain(s.files.iter().cloned().map(Item::File))
        .collect()
}

pub enum Modal {
    Commit {
        path: PathBuf,
        message: String,
        push: bool,
        generating: bool,
        /// New secret-looking files the commit will leave out.
        held_back: Vec<String>,
        /// Tracked secret-looking files whose changes the commit will include.
        secret_tracked: Vec<String>,
    },
    Confirm { path: PathBuf, title: &'static str, question: String, action: Action },
    /// Every key, opened with `?`.
    Help { scroll: u16 },
    /// A message being written to a session.
    Message { to: Box<agents::Session>, text: String },
}

#[derive(Clone)]
pub enum Action {
    Push,
    /// Fast-forward this many commits.
    Pull(u32),
    Rebase,
    Discard(git::FileChange),
}

pub enum View {
    List,
    /// `sel` indexes `detail_items`; `None` means nothing is highlighted yet.
    Detail { path: PathBuf, scroll: u16, sel: Option<usize> },
    Diff { title: String, lines: Vec<String>, scroll: u16, back: Box<View> },
    /// The newest commits across every repo, newest first (see `App::feed`).
    Commits,
    /// Every agent session on the machine, whatever folder it is in.
    Sessions,
}

impl View {
    /// The highlight on a repo's details page, whether that page is on screen or behind a diff.
    fn detail_sel(&mut self) -> Option<(&Path, &mut Option<usize>)> {
        match self {
            View::Detail { path, sel, .. } => Some((path, sel)),
            View::Diff { back, .. } => back.detail_sel(),
            _ => None,
        }
    }
}

/// How far back the recent-commits board looks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Period {
    Hour,
    Today,
    Day,
    Week,
}

impl Period {
    pub const ALL: [Period; 4] = [Period::Hour, Period::Today, Period::Day, Period::Week];

    pub fn label(self) -> &'static str {
        match self {
            Period::Hour => "1h",
            Period::Today => "today",
            Period::Day => "24h",
            Period::Week => "7d",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Period::Hour => "Last hour",
            Period::Today => "Today",
            Period::Day => "Last 24 hours",
            Period::Week => "Last 7 days",
        }
    }

    /// The oldest commit time that counts, given the local time zone's offset from UTC in seconds.
    pub fn start(self, now: i64, utc_offset: i64) -> i64 {
        match self {
            Period::Hour => now - 3_600,
            Period::Today => now - (now + utc_offset).rem_euclid(86_400),
            Period::Day => now - 86_400,
            Period::Week => now - git::RECENT_DAYS as i64 * 86_400,
        }
    }

    fn step(self, delta: isize) -> Period {
        let i = Period::ALL.iter().position(|&p| p == self).unwrap_or(0) as isize;
        Period::ALL[(i + delta).clamp(0, Period::ALL.len() as isize - 1) as usize]
    }
}

/// A row on the recent-commits board.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BoardRow {
    /// A repo with commits in the period, heading them.
    Repo(usize),
    /// A commit: the repo, and its index in that repo's `log`.
    Commit(usize, usize),
    /// A folded repo's commits that aren't shown: the repo, and how many.
    More(usize, usize),
}

/// What a board row shows, so the selection can follow it when rows move.
#[derive(PartialEq)]
enum Pick {
    Repo(PathBuf),
    Commit(PathBuf, String),
    More(PathBuf),
}

/// A repo on the board, with its commits in the period as indexes into its `log`, newest first.
pub struct Group {
    pub repo: usize,
    pub commits: Vec<usize>,
}

/// How many commits a repo shows on the board until it's unfolded.
pub const FOLDED: usize = 3;

/// A path as people write it, with `~` for the home folder.
pub fn tilde(p: &Path) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let shown = p.to_string_lossy().into_owned();
    match shown.strip_prefix(&home) {
        Some(rest) if !home.is_empty() => format!("~{rest}"),
        _ => shown,
    }
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub struct SyncProgress {
    pub total: usize,
    pub done: usize,
    pulled: usize,
    /// Commits pulled in across the pulled repos.
    pulled_commits: u32,
    pushed: usize,
    /// Commits pushed across the pushed repos.
    pushed_commits: u32,
    issues: usize,
}

impl SyncProgress {
    /// One line for the footer; the repos that need a look carry their own marker in the list.
    fn summary(&self) -> String {
        let mut parts = Vec::new();
        for (verb, repos, commits) in [("pulled", self.pulled, self.pulled_commits), ("pushed", self.pushed, self.pushed_commits)] {
            if repos > 0 {
                let s = if commits == 1 { "" } else { "s" };
                parts.push(format!("{repos} {verb} ({commits} commit{s})"));
            }
        }
        if self.issues > 0 {
            parts.push(format!("{} need{} a look (marked !)", self.issues, if self.issues == 1 { "s" } else { "" }));
        }
        if parts.is_empty() {
            parts.push("everything up to date".into());
        }
        format!("Synced {} repos: {}", self.total, parts.join(", "))
    }
}

/// The sessions from one source, and how reading them goes.
#[derive(Default)]
struct Reading {
    sessions: Vec<agents::Session>,
    /// When they were last asked for.
    checked: Option<Instant>,
    running: bool,
    /// Something changed since.
    touched: bool,
    /// They couldn't be read, which is said once.
    failed: bool,
}

pub struct App {
    pub root: PathBuf,
    pub root_display: String,
    depth: usize,
    auto: bool,
    pub repos: Vec<Repo>,
    ignore: ignore::Ignore,
    pub show_all: bool,
    /// `--repo`: one repo, kept on its details page; esc there quits instead of going to the list.
    pub single: bool,
    pub show_ignored: bool,
    pub filter: String,
    pub filtering: bool,
    sel_path: Option<PathBuf>,
    last_pos: usize,
    pub table_state: TableState,
    /// The recent-commits board: its period, the repos unfolded on it, and its selection (with the row as a fallback).
    pub period: Period,
    utc_offset: i64,
    expanded: HashSet<PathBuf>,
    board_sel: Option<Pick>,
    last_board_pos: usize,
    /// The board's first visible line, kept so the selection stays on screen without the page jumping.
    pub board_scroll: usize,
    /// Your git `user.name`, so the recent-commits view can tell your commits from your teammates'.
    pub me: Option<String>,
    pub view: View,
    pub modal: Option<Modal>,
    /// Repos with a commit message being drafted right now.
    drafting: HashSet<PathBuf>,
    pub tick: usize,
    pub notice: Option<String>,
    pub sync_requested: bool,
    pub syncing: Option<SyncProgress>,
    /// Track Git writes separately from scans to keep operations from overlapping.
    operating: HashSet<PathBuf>,
    /// Git writes waiting for the one running in their repo, oldest first, with what they do.
    queued: HashMap<PathBuf, VecDeque<(&'static str, GitOp)>>,
    /// Live mode: re-check a repo when the file watcher sees it change (at most every `interval` while it keeps
    /// changing), and fetch every `fetch_every`. Without a watcher, every repo is re-checked every `interval`.
    pub live: bool,
    interval: Duration,
    pub fetch_every: Option<Duration>,
    /// When the repo list was last read from disk.
    last_check: Instant,
    pub last_fetch: Option<Instant>,
    /// Jobs for the thread that owns the file watcher (see `watch`); `None` without one.
    watch_tx: Option<mpsc::Sender<watch::Job>>,
    /// A linked worktree's git folders, so a commit made there re-checks the worktree as well.
    git_dirs: Vec<(PathBuf, PathBuf)>,
    /// The sessions page: the selected session (with the row as a fallback) and its first visible line.
    session_sel: Option<String>,
    last_session_pos: usize,
    pub session_scroll: usize,
    /// What was last said in the selected session, and for which session at what activity it was read.
    pub exchange: Option<(String, agents::Exchange)>,
    exchange_for: Option<(String, Option<i64>)>,
    /// Something changed outside the known repos (a clone, a deleted folder, the ignore file); when it first did.
    rediscover_at: Option<Instant>,
    /// The watcher dropped events, so the next refresh re-checks everything.
    changes_lost: bool,
    /// A command to hand the terminal to, in a repo (an empty command means `$SHELL`). The run loop does it,
    /// since it owns the terminal.
    handoff: Option<(PathBuf, Vec<String>)>,
    /// The running sessions in any folder, Claude's and the other agents'; `Repo::agents` has a repo's own.
    claude: Reading,
    local: Reading,
    agent_files: Arc<Mutex<agents::Local>>,
    has_claude: bool,
    /// Kept alive for its events; `None` without Claude or its session folder.
    agents_watcher: Option<notify::RecommendedWatcher>,
    /// Summarize a repo's changes once it has been open on the detail page for `LINGER`.
    auto_summary: bool,
    /// The repo whose detail page was just opened, and when; cleared once the linger check ran.
    opened: Option<(PathBuf, Instant)>,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    ai_tx: mpsc::Sender<(PathBuf, String, bool)>,
}

impl App {
    fn new(
        root: PathBuf,
        depth: usize,
        auto: bool,
        auto_summary: bool,
        interval: Duration,
        fetch_every: Option<Duration>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let (ai_tx, ai_rx) = mpsc::channel::<(PathBuf, String, bool)>();
        let ai_rx = Arc::new(Mutex::new(ai_rx));
        for _ in 0..4 {
            let (rx, tx) = (ai_rx.clone(), tx.clone());
            thread::spawn(move || loop {
                let job = rx.lock().unwrap().recv();
                let Ok((path, context, force)) = job else { break };
                let result = ai::summarize(&context, force);
                if tx.send(Msg::Summarized { path, context, result }).is_err() {
                    break;
                }
            });
        }
        let ignore_file = ignore::Ignore::load(&root);
        let me = git::git(&root, &["config", "user.name"]).ok().map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
        let root_display = tilde(&root);
        App {
            root,
            root_display,
            depth,
            auto,
            ignore: ignore_file,
            repos: Vec::new(),
            show_all: false,
            single: false,
            show_ignored: false,
            filter: String::new(),
            filtering: false,
            sel_path: None,
            last_pos: 0,
            table_state: TableState::default(),
            period: Period::Day,
            utc_offset: git::utc_offset(),
            expanded: HashSet::new(),
            board_sel: None,
            last_board_pos: 0,
            board_scroll: 0,
            me,
            view: View::List,
            modal: None,
            drafting: HashSet::new(),
            tick: 0,
            notice: None,
            sync_requested: false,
            syncing: None,
            operating: HashSet::new(),
            queued: HashMap::new(),
            live: !interval.is_zero(),
            interval: if interval.is_zero() { Duration::from_secs(5) } else { interval },
            fetch_every,
            last_check: Instant::now(),
            last_fetch: None,
            watch_tx: None,
            git_dirs: Vec::new(),
            session_sel: None,
            last_session_pos: 0,
            session_scroll: 0,
            exchange: None,
            exchange_for: None,
            rediscover_at: None,
            changes_lost: false,
            handoff: None,
            claude: Reading::default(),
            local: Reading::default(),
            agent_files: Arc::default(),
            has_claude: false,
            agents_watcher: None,
            auto_summary,
            opened: None,
            tx,
            rx,
            ai_tx,
        }
    }

    pub fn visible(&self) -> Vec<usize> {
        let f = self.filter.to_lowercase();
        let mut v: Vec<usize> = (0..self.repos.len())
            .filter(|&i| {
                let r = &self.repos[i];
                let shown = if r.ignored { self.show_ignored } else { self.show_all || r.listed() };
                shown && (f.is_empty() || r.name.to_lowercase().contains(&f))
            })
            .collect();
        v.sort_by_key(|&i| (self.repos[i].ignored, !self.repos[i].listed()));
        v
    }

    /// The selection follows the repo, not the row, so it stays put while scan results stream in.
    pub fn select_pos(&mut self) -> (Vec<usize>, usize) {
        let vis = self.visible();
        let pos = self
            .sel_path
            .as_ref()
            .and_then(|p| vis.iter().position(|&i| &self.repos[i].path == p))
            .unwrap_or(self.last_pos.min(vis.len().saturating_sub(1)));
        self.last_pos = pos;
        (vis, pos)
    }

    fn move_sel(&mut self, delta: isize) {
        let (vis, pos) = self.select_pos();
        if vis.is_empty() {
            return;
        }
        let np = (pos as isize + delta).clamp(0, vis.len() as isize - 1) as usize;
        self.sel_path = Some(self.repos[vis[np]].path.clone());
        self.last_pos = np;
    }

    fn selected_idx(&mut self) -> Option<usize> {
        let (vis, pos) = self.select_pos();
        vis.get(pos).copied()
    }

    pub fn repo_idx(&self, path: &Path) -> Option<usize> {
        self.repos.iter().position(|r| r.path == path)
    }

    /// The repos with commits in the board's period, the one with the newest commit first, each with its commits
    /// newest first. A commit that several repos share, like a repo and its linked worktrees, is listed once, under
    /// the repo that has its branch checked out if one does. The filter matches the repo, author, branch or message.
    pub fn groups(&self) -> Vec<Group> {
        let since = self.period.start(unix_now(), self.utc_offset);
        let f = self.filter.to_lowercase();
        let checked_out = |i: usize, c: &git::LogCommit| matches!(&self.repos[i].status, Some(Ok(s)) if s.branch == c.branch);
        let mut picked: Vec<(usize, usize)> = Vec::new();
        let mut at: HashMap<&str, usize> = HashMap::new();
        for (i, r) in self.repos.iter().enumerate() {
            let Some(log) = r.log.as_ref().filter(|_| !r.ignored) else { continue };
            for (j, c) in log.iter().enumerate().take_while(|(_, c)| c.ts >= since) {
                let fields = [&r.name, &c.author, &c.branch, &c.subject];
                if !f.is_empty() && !fields.iter().any(|s| s.to_lowercase().contains(&f)) {
                    continue;
                }
                match at.get(c.hash.as_str()) {
                    Some(&k) => {
                        if checked_out(i, c) && !checked_out(picked[k].0, c) {
                            picked[k] = (i, j);
                        }
                    }
                    None => {
                        at.insert(&c.hash, picked.len());
                        picked.push((i, j));
                    }
                }
            }
        }
        // Each log is newest first, so every group is too.
        let mut groups: Vec<Group> = Vec::new();
        for (i, j) in picked {
            match groups.iter_mut().find(|g| g.repo == i) {
                Some(g) => g.commits.push(j),
                None => groups.push(Group { repo: i, commits: vec![j] }),
            }
        }
        groups.sort_by_key(|g| Reverse(self.commit(g.repo, g.commits[0]).ts));
        groups
    }

    /// The board's rows: each repo, then its newest `FOLDED` commits (all of them once expanded) and how many more.
    pub fn board(&self) -> (Vec<Group>, Vec<BoardRow>) {
        let groups = self.groups();
        let mut rows = Vec::new();
        for g in &groups {
            rows.push(BoardRow::Repo(g.repo));
            let shown = if self.expanded.contains(&self.repos[g.repo].path) { g.commits.len() } else { g.commits.len().min(FOLDED) };
            rows.extend(g.commits[..shown].iter().map(|&j| BoardRow::Commit(g.repo, j)));
            if shown < g.commits.len() {
                rows.push(BoardRow::More(g.repo, g.commits.len() - shown));
            }
        }
        (groups, rows)
    }

    pub fn commit(&self, i: usize, j: usize) -> &git::LogCommit {
        &self.repos[i].log.as_ref().expect("board rows point at a loaded log")[j]
    }

    /// What a row is, independent of where it sits, so the selection can follow it.
    fn pick(&self, row: BoardRow) -> Pick {
        match row {
            BoardRow::Repo(i) => Pick::Repo(self.repos[i].path.clone()),
            BoardRow::Commit(i, j) => Pick::Commit(self.repos[i].path.clone(), self.commit(i, j).hash.clone()),
            BoardRow::More(i, _) => Pick::More(self.repos[i].path.clone()),
        }
    }

    /// Like `select_pos`: the selection follows the row, so it stays put while new commits come in above it.
    pub fn board_pos(&mut self) -> (Vec<Group>, Vec<BoardRow>, usize) {
        let (groups, rows) = self.board();
        let pos = self
            .board_sel
            .as_ref()
            .and_then(|p| rows.iter().position(|&r| self.pick(r) == *p))
            .unwrap_or(self.last_board_pos.min(rows.len().saturating_sub(1)));
        self.last_board_pos = pos;
        (groups, rows, pos)
    }

    fn move_board(&mut self, delta: isize) {
        let (_, rows, pos) = self.board_pos();
        if rows.is_empty() {
            return;
        }
        let np = (pos as isize + delta).clamp(0, rows.len() as isize - 1) as usize;
        self.board_sel = Some(self.pick(rows[np]));
        self.last_board_pos = np;
    }

    /// ⏎ on the board: a commit opens as `git show`, a repo folds or unfolds, and "… more" unfolds.
    fn board_enter(&mut self) {
        let (_, rows, pos) = self.board_pos();
        match rows.get(pos) {
            Some(&BoardRow::Commit(i, j)) => self.open_board_commit(i, j),
            Some(&BoardRow::Repo(i)) => {
                let path = self.repos[i].path.clone();
                if !self.expanded.remove(&path) {
                    self.expanded.insert(path);
                }
            }
            Some(&BoardRow::More(i, _)) => {
                self.expanded.insert(self.repos[i].path.clone());
            }
            None => {}
        }
    }

    fn open_board_commit(&mut self, i: usize, j: usize) {
        let (r, c) = (&self.repos[i], self.commit(i, j));
        let title = format!("{} · {} · {}", r.name, c.short, ui::emojify(&c.subject));
        let text = git::show(&r.path, &c.hash);
        self.show_text(title, text);
    }

    /// n/p on a commit page opened from the board: the next or previous commit there, past repo headers. Stays on
    /// the commit it was on when there is none.
    fn step_commit(&mut self, delta: isize) {
        let (_, rows, pos) = self.board_pos();
        let mut k = pos as isize + delta;
        while (0..rows.len() as isize).contains(&k) && !matches!(rows[k as usize], BoardRow::Commit(..)) {
            k += delta;
        }
        let k = if (0..rows.len() as isize).contains(&k) { k as usize } else { pos };
        if let Some(&BoardRow::Commit(i, j)) = rows.get(k) {
            self.board_sel = Some(self.pick(rows[k]));
            self.last_board_pos = k;
            self.open_board_commit(i, j);
        }
    }

    fn set_period(&mut self, period: Period) {
        self.period = period;
        self.board_scroll = 0;
    }

    /// The repo a board row belongs to, for the keys that act on a repo.
    fn board_repo(&mut self) -> Option<usize> {
        let (_, rows, pos) = self.board_pos();
        rows.get(pos).map(|&(BoardRow::Repo(i) | BoardRow::Commit(i, _) | BoardRow::More(i, _))| i)
    }

    /// A quiet rescan is the live refresh: no spinners, no notice, and it skips repos that are already being scanned.
    fn rescan(&mut self, fetch: bool, quiet: bool) {
        if self.syncing.is_some() {
            return;
        }
        self.changes_lost = false;
        if fetch {
            self.last_fetch = Some(Instant::now());
        }
        self.claude.touched |= !quiet;
        self.local.touched |= !quiet;
        self.reload_repos();
        let paths: Vec<PathBuf> = self
            .repos
            .iter_mut()
            .filter(|r| !r.ignored && !self.operating.contains(&r.path) && !(quiet && (r.busy || r.checking)))
            .map(|r| {
                r.refs_touched = true;
                r.path.clone()
            })
            .collect();
        self.spawn_scan(paths, fetch, quiet);
    }

    /// Something appeared or went away outside the known repos (a clone, a deleted folder, the ignore file): picks up
    /// the new list and scans only the repos that weren't in it.
    fn rediscover(&mut self) {
        self.rediscover_at = None;
        let before: HashSet<PathBuf> = self.repos.iter().filter(|r| !r.ignored).map(|r| r.path.clone()).collect();
        self.reload_repos();
        let new = self.repos.iter().filter(|r| !r.ignored && !before.contains(&r.path)).map(|r| r.path.clone()).collect();
        self.spawn_scan(new, false, true);
    }

    fn reload_repos(&mut self) {
        self.last_check = Instant::now();
        let (paths, searched) = git::discover_searching(&self.root, self.depth);
        let mut old: HashMap<PathBuf, Repo> = self.repos.drain(..).map(|r| (r.path.clone(), r)).collect();
        let root = self.root.clone();
        self.repos = paths.iter().map(|p| old.remove(p).unwrap_or_else(|| Repo::new(&root, p))).collect();
        // Re-read so hand edits to the ignore file count on refresh.
        self.ignore = ignore::Ignore::load(&root);
        for r in &mut self.repos {
            r.ignored = self.ignore.is_ignored(&r.rel);
        }
        self.git_dirs = self.repos.iter().flat_map(|r| git::linked_git_dirs(&r.path).into_iter().map(|d| (d, r.path.clone()))).collect();
        if let Some(tx) = &self.watch_tx {
            let _ = tx.send(watch::Job::Search(searched));
            for r in self.repos.iter().filter(|r| r.ignored) {
                let _ = tx.send(watch::Job::Forget(r.path.clone()));
            }
        }
        self.assign_agents();
    }

    /// Watches for Claude sessions starting, stopping and changing state.
    fn watch_agents(&mut self) {
        use notify::{EventKind, RecursiveMode, Watcher};
        let tx = self.tx.clone();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if !matches!(res, Ok(notify::Event { kind: EventKind::Access(_), .. })) {
                let _ = tx.send(Msg::AgentsTouched);
            }
        });
        self.agents_watcher = watcher.ok().and_then(|mut w| w.watch(&agents::claude::watch_dir(), RecursiveMode::NonRecursive).ok().map(|_| w));
    }

    /// Reads the sessions again. Claude's when one changed, and now and then regardless: a session that crashed, or that
    /// moved to another repo while it works, changes nothing in the watched folder. The other agents' files say
    /// nothing until they are looked at, which is cheap while they stay the same.
    fn refresh_agents(&mut self) {
        const GAP: Duration = Duration::from_secs(1);
        // Paused, only a rescan you ask for reads them.
        let due = |r: &Reading, every: u64| match r.checked {
            None => true,
            Some(t) => !r.running && ((r.touched && t.elapsed() >= GAP) || (self.live && t.elapsed() >= Duration::from_secs(every))),
        };
        let claude = self.has_claude && due(&self.claude, if self.agents_watcher.is_some() { 30 } else { 10 });
        let local = due(&self.local, 3);
        let start = |r: &mut Reading| *r = Reading { checked: Some(Instant::now()), running: true, touched: false, ..std::mem::take(r) };
        if claude {
            start(&mut self.claude);
            let tx = self.tx.clone();
            thread::spawn(move || {
                let (sessions, failed) = agents::claude::list().map_or_else(|e| (Vec::new(), Some(e)), |s| (s, None));
                let _ = tx.send(Msg::Agents { claude: true, sessions, failed });
            });
        }
        if local {
            start(&mut self.local);
            let (tx, files) = (self.tx.clone(), self.agent_files.clone());
            thread::spawn(move || {
                let (sessions, failed) = files.lock().unwrap().list();
                let _ = tx.send(Msg::Agents { claude: false, sessions, failed });
            });
        }
    }

    /// Hands each repo the sessions at work in it. The highlight on an open details page stays on what it was on.
    fn assign_agents(&mut self) {
        let open = self.view.detail_sel().and_then(|(p, sel)| Some((p.to_path_buf(), (*sel)?)));
        let before: Option<Vec<String>> = open
            .as_ref()
            .and_then(|(p, _)| self.repo_idx(p))
            .map(|i| self.repos[i].agents.iter().map(|a| a.session.id.clone()).collect());
        let paths: Vec<PathBuf> = self.repos.iter().map(|r| r.path.clone()).collect();
        for r in &mut self.repos {
            r.agents.clear();
        }
        for s in self.claude.sessions.iter().chain(&self.local.sessions) {
            for p in &s.places {
                let Some((path, here)) = agents::owner(paths.iter().map(PathBuf::as_path), p) else { continue };
                let Some(r) = self.repos.iter_mut().find(|r| r.path == path) else { continue };
                if !r.agents.iter().any(|a| a.session.id == s.id) {
                    r.agents.push(RepoAgent { session: s.clone(), worktree: (!here).then(|| p.checkout.clone()) });
                }
            }
        }
        for r in &mut self.repos {
            r.agents.sort_by_key(|a| (a.session.state, Reverse(a.session.active)));
        }
        let (Some((path, sel)), Some(before)) = (open, before) else { return };
        let Some(i) = self.repo_idx(&path) else { return };
        let now = &self.repos[i].agents;
        let moved = match before.get(sel) {
            Some(id) => now.iter().position(|a| a.session.id == *id),
            None => Some(sel - before.len() + now.len()),
        };
        if let Some((_, sel)) = self.view.detail_sel() {
            *sel = moved;
        }
    }

    /// How many sessions are waiting for you, and how many are working: all of them, or with `--repo` the repo's.
    pub fn agent_counts(&self) -> (usize, usize) {
        let states: Vec<agents::State> = if self.single {
            self.repos.iter().flat_map(|r| &r.agents).map(|a| a.session.state).collect()
        } else {
            self.claude.sessions.iter().chain(&self.local.sessions).map(|s| s.state).collect()
        };
        let count = |state| states.iter().filter(|&&s| s == state).count();
        (count(agents::State::Waiting), count(agents::State::Working))
    }

    /// Watches the repos for changes, so the live refresh only re-checks repos that changed and costs nothing while
    /// nothing does. Without a watcher, it falls back to re-checking everything every `interval`.
    fn watch(&mut self) {
        let tx = self.tx.clone();
        let started = watch::start(&self.root, move |seen| {
            let _ = tx.send(match seen {
                watch::Seen::Changed(paths) => Msg::Changed(paths),
                watch::Seen::Lost => Msg::ChangesLost,
                watch::Seen::Failed(e) => Msg::WatchFailed(e),
            });
        });
        match started {
            Ok(tx) => self.watch_tx = Some(tx),
            Err(e) => self.watch_failed(&e.to_string()),
        }
    }

    fn watch_failed(&mut self, e: &str) {
        self.watch_tx = None;
        self.notice = Some(format!("Can't watch for changes ({e}), re-checking every {}s instead", self.interval.as_secs()));
    }

    /// Marks the repo a changed file belongs to, for `refresh_if_due` to re-check.
    fn touch(&mut self, p: &Path) {
        let now = Instant::now();
        for (dir, repo) in &self.git_dirs {
            if p.starts_with(dir) {
                if let Some(r) = self.repos.iter_mut().find(|r| r.path == *repo) {
                    r.touched = Some((r.touched.map_or(now, |(first, _)| first), now));
                    r.refs_touched = true;
                }
            }
        }
        // The deepest match, since the scanned folder can be a repo itself.
        let owner = self.repos.iter_mut().filter(|r| p.starts_with(&r.path)).max_by_key(|r| r.path.as_os_str().len());
        let Some(r) = owner else {
            self.rediscover_at.get_or_insert(now);
            return;
        };
        r.touched = Some((r.touched.map_or(now, |(first, _)| first), now));
        r.refs_touched |= p.strip_prefix(&r.path).is_ok_and(|rest| rest.starts_with(".git"));
        if r.rel.is_empty() {
            self.rediscover_at.get_or_insert(now);
        }
    }

    fn spawn_scan(&mut self, paths: Vec<PathBuf>, fetch: bool, quiet: bool) {
        let mut jobs = Vec::new();
        for r in &mut self.repos {
            if paths.contains(&r.path) && !self.operating.contains(&r.path) {
                r.gen += 1;
                if quiet {
                    r.checking = true;
                } else {
                    r.busy = true;
                }
                // Edits to files alone can't move a commit, so a re-check for those skips the log.
                let log = !quiet || fetch || r.refs_touched || r.log.is_none() || self.watch_tx.is_none();
                r.checked_at = Some(Instant::now());
                r.touched = None;
                r.refs_touched = false;
                jobs.push((r.path.clone(), r.gen, log));
            }
        }
        if fetch && !quiet {
            self.notice = Some(format!("Fetching {} repos…", jobs.len()));
        }
        let workers = if fetch { 8 } else { 16 }.min(jobs.len().max(1));
        let jobs = Arc::new(Mutex::new(jobs.into_iter().rev().collect::<Vec<_>>()));
        for _ in 0..workers {
            let (jobs, tx) = (jobs.clone(), self.tx.clone());
            thread::spawn(move || loop {
                let next = jobs.lock().unwrap().pop();
                let Some((path, gen, log)) = next else { break };
                if fetch {
                    let _ = git::fetch(&path);
                }
                let status = git::status(&path);
                let log = log.then(|| git::recent(&path));
                let (context, cached) = match &status {
                    Ok(s) if s.needs_attention() => {
                        let c = ai::build_context(&path, s);
                        let cached = ai::cached(&c);
                        (Some(c), cached)
                    }
                    _ => (None, None),
                };
                if tx.send(Msg::Scanned { path, gen, quiet, status: Box::new(status), log, context, cached }).is_err() {
                    break;
                }
            });
        }
    }

    fn toggle_ignore(&mut self, i: usize) {
        let rel = self.repos[i].rel.clone();
        if rel.is_empty() {
            self.notice = Some("The folder being scanned can't be ignored".into());
            return;
        }
        let result = if self.repos[i].ignored {
            self.ignore.remove_matching(&rel).map(|removed| {
                format!("Un-ignored {rel} (removed {} from {})", removed.join(", "), ignore::FILE_NAME)
            })
        } else {
            self.ignore.add(&rel).map(|_| format!("Ignored {rel}  ·  I shows ignored repos, x again to undo"))
        };
        self.finish_ignore(result);
    }

    fn finish_ignore(&mut self, result: std::io::Result<String>) {
        self.notice = Some(match result {
            Ok(msg) => msg,
            Err(e) => format!("Could not write {}: {e}", ignore::FILE_NAME),
        });
        let mut back = Vec::new();
        for r in &mut self.repos {
            let ignored = self.ignore.is_ignored(&r.rel);
            if r.ignored && !ignored {
                back.push(r.path.clone());
            }
            r.ignored = ignored;
        }
        if !back.is_empty() {
            self.spawn_scan(back, false, false);
        }
    }

    fn open_detail(&mut self, i: usize) {
        let path = self.repos[i].path.clone();
        self.view = View::Detail { path: path.clone(), scroll: 0, sel: None };
        self.prefetch_message(i);
        self.load_activity(path.clone());
        self.opened = Some((path, Instant::now()));
    }

    fn load_activity(&self, path: PathBuf) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = git::activity(&path);
            let _ = tx.send(Msg::Activity { path, result });
        });
    }

    /// Opening a repo with changes asks for a summary, but only once it has stayed open for `LINGER`, so paging
    /// through repos with n/p or opening one by mistake sends nothing.
    fn summarize_if_lingering(&mut self) {
        const LINGER: Duration = Duration::from_millis(500);
        let Some((path, since)) = &self.opened else { return };
        if since.elapsed() < LINGER {
            return;
        }
        let path = path.clone();
        self.opened = None;
        let still_open = matches!(&self.view, View::Detail { path: p, .. } if *p == path);
        let Some(i) = self.repo_idx(&path) else { return };
        let r = &self.repos[i];
        if self.auto_summary && still_open && r.context.is_some() && matches!(r.summary, SummaryState::None) {
            self.summarize(i, false);
            self.prefetch_message(i);
        }
    }

    /// Summarizes changes the live refresh found once they have stayed the same for `SETTLE` and no agent is
    /// working on them, so an agent that is still editing doesn't cause a call per re-check. A failed summary is not retried until the changes move again.
    fn summarize_settled(&mut self) {
        const SETTLE: Duration = Duration::from_secs(10);
        for i in 0..self.repos.len() {
            if !self.repos[i].settling.is_some_and(|t| t.elapsed() >= SETTLE) || self.repos[i].agent_working() {
                continue;
            }
            let r = &mut self.repos[i];
            r.settling = None;
            if !r.ignored && r.context.is_some() && matches!(r.summary, SummaryState::None) {
                self.summarize(i, false);
            }
        }
    }

    fn open_commit(&mut self, i: usize) {
        let r = &self.repos[i];
        let Some(Ok(s)) = &r.status else { return };
        if !s.dirty() {
            self.notice = Some(format!("{}: nothing to commit", r.name));
            return;
        }
        let push = s.has_remote && s.branch != "(detached)";
        let held_back = git::secret_new_files(&r.path);
        let secret_tracked =
            s.files.iter().filter(|f| f.code != "??" && git::looks_secret(&f.path)).map(|f| f.path.clone()).collect();
        self.modal = Some(Modal::Commit {
            path: r.path.clone(),
            message: String::new(),
            push,
            generating: false,
            held_back,
            secret_tracked,
        });
        self.generate_message(false);
    }

    fn generate_message(&mut self, force: bool) {
        let Some(Modal::Commit { path, generating, .. }) = &mut self.modal else { return };
        *generating = true;
        let path = path.clone();
        // A draft started in the background is already on its way and will fill the box.
        if !force && self.drafting.contains(&path) {
            return;
        }
        self.drafting.insert(path.clone());
        self.spawn_draft(path, force);
    }

    /// Drafts the commit message ahead of time, so it is usually ready (and cached) when `c` is pressed.
    /// Only for repos whose changes the user already sent to the AI (s, S or --summarize): just opening a repo
    /// must never send its code anywhere.
    fn prefetch_message(&mut self, i: usize) {
        let r = &self.repos[i];
        let asked = !matches!(r.summary, SummaryState::None);
        if asked && matches!(&r.status, Some(Ok(s)) if s.dirty()) && self.drafting.insert(r.path.clone()) {
            self.spawn_draft(r.path.clone(), false);
        }
    }

    fn spawn_draft(&self, path: PathBuf, force: bool) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = git::status(&path).and_then(|s| ai::commit_message(&path, &s, force));
            let _ = tx.send(Msg::CommitMessage { path, result });
        });
    }

    fn run_commit(&mut self) {
        let Some(Modal::Commit { path, message, push, .. }) = &self.modal else { return };
        let message = message.trim().to_string();
        if message.is_empty() {
            self.notice = Some("Write a commit message first (ctrl+g asks Claude)".into());
            return;
        }
        let (path, push) = (path.clone(), *push);
        self.modal = None;
        self.start_op(path, if push { "commit and push" } else { "commit" }, move |p| {
            let s = git::status(p)?;
            let (hash, held_back) = git::commit_all(p, &message)?;
            let note = match held_back.len() {
                0 => String::new(),
                n => format!(" (left out {n} secret-looking new file{}: {})", if n == 1 { "" } else { "s" }, held_back.join(", ")),
            };
            if !push {
                return Ok(format!("committed {hash}{note}"));
            }
            match git::push(p, &s) {
                Ok(pushed) => Ok(format!("committed {hash} and {pushed}{note}")),
                Err(e) => Err(format!("committed {hash}{note}, but the push failed: {e}")),
            }
        });
    }

    fn confirm_push(&mut self, i: usize) {
        let busy = self.busy_writing(&self.repos[i].path);
        let r = &self.repos[i];
        let Some(Ok(s)) = &r.status else { return };
        // While a commit or pull is running or waiting, the count is about to change: ask, and let it queue.
        if s.unpushed_count == 0 && !busy {
            self.notice = Some(format!("{}: nothing to push", r.name));
            return;
        }
        let target = match (&s.upstream, s.tracking) {
            (Some(u), true) => u.clone(),
            _ => "a new branch on the remote".into(),
        };
        let n = s.unpushed_count;
        let question = if busy {
            format!("Push {} to {target} once the Git work running in {} is done?", s.branch, r.name)
        } else {
            format!("Push {n} commit{} on {} to {target}?", if n == 1 { "" } else { "s" }, s.branch)
        };
        self.modal = Some(Modal::Confirm { path: r.path.clone(), title: " Push ", question, action: Action::Push });
    }

    fn update(&mut self, i: usize) {
        let r = &self.repos[i];
        let Some(Ok(s)) = &r.status else { return };
        if !s.tracking {
            self.notice = Some(format!("{}: {} has no upstream to pull from", r.name, s.branch));
            return;
        }
        if s.behind == 0 {
            self.notice = Some(format!("{}: already up to date with {} (f fetches the latest)", r.name, s.upstream.as_deref().unwrap_or("upstream")));
            return;
        }
        let behind = s.behind;
        let plural = |n: u32| if n == 1 { "" } else { "s" };
        if s.ahead == 0 {
            let path = r.path.clone();
            if r.agents_mid_task().next().is_some() {
                let question = format!("Pull {behind} commit{} into {} now?", plural(behind), s.branch);
                self.modal = Some(Modal::Confirm { path, title: " Pull ", question, action: Action::Pull(behind) });
            } else {
                self.pull(path, behind);
            }
            return;
        }
        let question = format!(
            "{} has diverged: {} local commit{} and {behind} new commit{} on {}.\n\nRebase your local commit{} on top (git pull --rebase --autostash)? Push afterwards with P.",
            s.branch,
            s.ahead,
            plural(s.ahead),
            plural(behind),
            s.upstream.as_deref().unwrap_or("upstream"),
            plural(s.ahead),
        );
        self.modal = Some(Modal::Confirm { path: r.path.clone(), title: " Update ", question, action: Action::Rebase });
    }

    fn pull(&mut self, path: PathBuf, behind: u32) {
        self.start_op(path, "pull", move |p| {
            git::pull(p, false).map(|_| format!("pulled {behind} commit{}", if behind == 1 { "" } else { "s" }))
        });
    }

    /// Runs a git operation off the UI thread, then rescans the repo. One already running in the repo (a pull, or
    /// its step of sync all) makes it wait its turn instead; operations in other repos never wait for each other.
    fn start_op(&mut self, path: PathBuf, what: &'static str, op: impl FnOnce(&Path) -> Result<String, String> + Send + 'static) {
        if self.busy_writing(&path) {
            let name = self.repo_idx(&path).map(|i| self.repos[i].name.clone()).unwrap_or_default();
            let queue = self.queued.entry(path).or_default();
            queue.push_back((what, Box::new(op)));
            let ahead = match queue.len() {
                1 => "the Git operation running there".to_string(),
                n => format!("{} queued before it", n - 1),
            };
            self.notice = Some(format!("{name}: {what} queued, it runs after {ahead}"));
            return;
        }
        self.launch(path, Box::new(op));
    }

    /// A Git write is running in the repo, or waiting to.
    fn busy_writing(&self, path: &Path) -> bool {
        self.operating.contains(path) || self.queued.contains_key(path)
    }

    pub fn queued_count(&self) -> usize {
        self.queued.values().map(VecDeque::len).sum()
    }

    /// Starts the next operation waiting for the repo; false when none is.
    fn run_queued(&mut self, path: &Path) -> bool {
        let Some(queue) = self.queued.get_mut(path) else { return false };
        let next = queue.pop_front();
        if queue.is_empty() {
            self.queued.remove(path);
        }
        let Some((_, op)) = next else { return false };
        self.launch(path.to_path_buf(), op);
        true
    }

    fn launch(&mut self, path: PathBuf, op: GitOp) {
        self.operating.insert(path.clone());
        if let Some(i) = self.repo_idx(&path) {
            let r = &mut self.repos[i];
            // Discard any earlier scan result so it can't clear the operation's busy flag.
            r.gen += 1;
            r.checking = false;
            r.busy = true;
        }
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = op(&path);
            let _ = tx.send(Msg::GitDone { path, result });
        });
    }

    fn sync_all(&mut self) {
        if self.sync_requested || self.syncing.is_some() {
            self.notice = Some("Sync is already running".into());
            return;
        }
        // Discover new repos and reload ignores before choosing the batch; filters don't limit it.
        self.rescan(false, true);
        self.sync_requested = true;
        self.notice = Some("Sync queued; waiting for current scans and Git operations…".into());
        self.start_sync_if_ready();
    }

    fn start_sync_if_ready(&mut self) {
        if !self.sync_requested || !self.operating.is_empty() || !self.queued.is_empty() || self.repos.iter().any(|r| r.busy || r.checking) {
            return;
        }
        self.sync_requested = false;
        // Files aren't changed under an agent that is in the middle of something.
        let paths: Vec<_> =
            self.repos.iter().filter(|r| !r.ignored).map(|r| (r.path.clone(), r.agents_mid_task().next().is_some())).collect();
        if paths.is_empty() {
            self.notice = Some("No non-ignored repositories to sync".into());
            return;
        }
        for r in &mut self.repos {
            if !r.ignored {
                r.busy = true;
                self.operating.insert(r.path.clone());
            }
        }
        self.syncing = Some(SyncProgress { total: paths.len(), done: 0, pulled: 0, pulled_commits: 0, pushed: 0, pushed_commits: 0, issues: 0 });
        self.notice = None;
        let workers = 8.min(paths.len());
        let jobs = Arc::new(Mutex::new(paths.into_iter().rev().collect::<Vec<_>>()));
        for _ in 0..workers {
            let (jobs, tx) = (jobs.clone(), self.tx.clone());
            thread::spawn(move || loop {
                let Some((path, agent)) = jobs.lock().unwrap().pop() else { break };
                let result = git::sync(&path, agent);
                if tx.send(Msg::Synced { path, result }).is_err() {
                    break;
                }
            });
        }
    }

    fn sync_done(&mut self, path: PathBuf, result: Result<git::SyncOutcome, String>) {
        self.operating.remove(&path);
        let (pulled, pushed) = match result {
            Ok(git::SyncOutcome::Pulled(n)) => (Some(n), None),
            Ok(git::SyncOutcome::Pushed(n)) => (None, Some(n)),
            _ => (None, None),
        };
        // Up-to-date, pulled and pushed repos need nothing; neither does one with nothing to sync, like a local-only repo.
        let issue = match result {
            Err(e) => Some(e),
            Ok(git::SyncOutcome::Blocked(m)) => Some(m),
            Ok(_) => None,
        };
        if let Some(progress) = &mut self.syncing {
            progress.done += 1;
            progress.pulled += usize::from(pulled.is_some());
            progress.pulled_commits += pulled.unwrap_or(0);
            progress.pushed += usize::from(pushed.is_some());
            progress.pushed_commits += pushed.unwrap_or(0);
            progress.issues += usize::from(issue.is_some());
            if progress.done == progress.total {
                self.notice = Some(progress.summary());
                self.syncing = None;
                self.last_fetch = Some(Instant::now());
            }
        }
        if let Some(i) = self.repo_idx(&path) {
            self.repos[i].sync_issue = issue;
        }
        // Anything you started in the repo meanwhile goes next; otherwise refresh quietly, so bulk sync doesn't trigger
        // AI summaries.
        if !self.run_queued(&path) {
            self.spawn_scan(vec![path], false, true);
        }
    }

    fn modal_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match self.modal.as_mut() {
            Some(Modal::Commit { message, push, .. }) => match k.code {
                KeyCode::Esc => self.modal = None,
                KeyCode::Enter if k.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) => message.push('\n'),
                KeyCode::Enter => self.run_commit(),
                KeyCode::Tab => *push = !*push,
                KeyCode::Char('g') if ctrl => {
                    message.clear();
                    self.generate_message(true);
                }
                KeyCode::Char('u') if ctrl => message.clear(),
                KeyCode::Backspace => {
                    message.pop();
                }
                KeyCode::Char(c) if !ctrl => message.push(c),
                _ => {}
            },
            Some(Modal::Confirm { path, action, .. }) => match k.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    let (path, action) = (path.clone(), action.clone());
                    self.modal = None;
                    match action {
                        Action::Discard(f) => self.start_op(path, "discard", move |p| git::discard(p, &f)),
                        Action::Push => self.start_op(path, "push", |p| git::status(p).and_then(|s| git::push(p, &s))),
                        Action::Pull(behind) => self.pull(path, behind),
                        Action::Rebase => self.start_op(path, "rebase", |p| {
                            git::pull(p, true).map(|_| "rebased onto upstream, press P to push".to_string())
                        }),
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => self.modal = None,
                _ => {}
            },
            Some(Modal::Message { text, .. }) => match k.code {
                KeyCode::Esc => self.modal = None,
                KeyCode::Enter if k.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) => text.push('\n'),
                KeyCode::Enter => self.send_message(),
                KeyCode::Char('u') if ctrl => text.clear(),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) if !ctrl => text.push(c),
                _ => {}
            },
            Some(Modal::Help { scroll }) => {
                // The help screen clamps the scroll when it draws, so it never runs past the end.
                let mut by = |d: i32| *scroll = (*scroll as i32 + d).max(0) as u16;
                match k.code {
                    KeyCode::Down | KeyCode::Char('j') => by(1),
                    KeyCode::Up | KeyCode::Char('k') => by(-1),
                    KeyCode::PageDown | KeyCode::Char(' ') => by(10),
                    KeyCode::PageUp => by(-10),
                    KeyCode::Home | KeyCode::Char('g') => *scroll = 0,
                    KeyCode::End | KeyCode::Char('G') => *scroll = u16::MAX,
                    _ => self.modal = None,
                }
            }
            None => {}
        }
    }

    /// Live mode: quietly re-checks every repo, and fetches now and then, so work done in other sessions shows up
    /// without a key press. The first fetch waits for the startup scan, so the list appears right away.
    fn refresh_if_due(&mut self) {
        self.start_sync_if_ready();
        if self.sync_requested || self.syncing.is_some() {
            return;
        }
        if !self.live {
            return;
        }
        let fetch = self.fetch_every.is_some_and(|every| match self.last_fetch {
            Some(t) => t.elapsed() >= every,
            None => !self.repos.iter().any(|r| r.busy),
        });
        let Some(_) = &self.watch_tx else {
            if fetch || self.last_check.elapsed() >= self.interval {
                self.rescan(fetch, true);
            }
            return;
        };
        if fetch || self.changes_lost {
            self.rescan(fetch, true);
            return;
        }
        // A repo is re-checked once a burst of changes (a commit, a checkout) has been quiet for `QUIET`, or every
        // `interval` while it keeps changing (a build, an agent editing), and never more than once per `GAP`.
        const QUIET: Duration = Duration::from_millis(300);
        const GAP: Duration = Duration::from_secs(1);
        if self.rediscover_at.is_some_and(|t| t.elapsed() >= QUIET) && self.last_check.elapsed() >= GAP {
            self.rediscover();
        }
        let interval = self.interval;
        let due: Vec<PathBuf> = self
            .repos
            .iter()
            .filter(|r| !r.ignored && !r.busy && !r.checking && !self.operating.contains(&r.path))
            .filter(|r| {
                r.touched.is_some_and(|(first, last)| last.elapsed() >= QUIET || first.elapsed() >= interval)
                    && r.checked_at.is_none_or(|t| t.elapsed() >= GAP)
            })
            .map(|r| r.path.clone())
            .collect();
        if !due.is_empty() {
            self.spawn_scan(due, false, true);
        }
    }

    fn toggle_live(&mut self) {
        self.live = !self.live;
        if self.live {
            self.rescan(false, true);
        }
        self.notice = Some(if self.live {
            format!("Live: re-checking every {}s, w pauses", self.interval.as_secs())
        } else {
            "Paused: the list only changes when you press r or f, w resumes".into()
        });
    }

    /// The terminal window title, so pending work shows in a taskbar or tab bar without looking at the window.
    fn window_title(&self) -> String {
        let pending = self.repos.iter().filter(|r| r.attention()).count();
        let behind = self.repos.iter().filter(|r| !r.ignored && matches!(&r.status, Some(Ok(s)) if s.behind > 0)).count();
        let mut t = match pending {
            0 => "✓".to_string(),
            n => format!("{n} pending"),
        };
        if behind > 0 {
            t.push_str(&format!(" · ↓{behind}"));
        }
        if let (n @ 1.., _) = self.agent_counts() {
            t.insert_str(0, &format!("◆ {n} need{} you · ", if n == 1 { "s" } else { "" }));
        }
        format!("{t} · gitglance {}", self.root_display)
    }

    fn summarize(&mut self, i: usize, force: bool) {
        let r = &mut self.repos[i];
        if matches!(r.summary, SummaryState::Pending) || (!force && matches!(r.summary, SummaryState::Done(_))) {
            return;
        }
        let Some(context) = r.context.clone() else {
            self.notice = Some(format!("{}: nothing to summarize", r.name));
            return;
        };
        r.summary = SummaryState::Pending;
        let _ = self.ai_tx.send((r.path.clone(), context, force));
    }

    fn summarize_all(&mut self) {
        for i in self.visible() {
            if self.repos[i].context.is_some() && !self.repos[i].ignored {
                self.summarize(i, false);
            }
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Scanned { path, gen, quiet, status, log, context, cached } => {
                let Some(i) = self.repo_idx(&path) else { return };
                let r = &mut self.repos[i];
                if gen != r.gen {
                    return;
                }
                let status = *status;
                r.busy = false;
                r.checking = false;
                // The log is read when the index or a ref moved (or on a full scan): the tracked folders may have too.
                if let (Some(tx), Some(_), Ok(_)) = (&self.watch_tx, &log, &status) {
                    let _ = tx.send(watch::Job::Repo(path.clone()));
                }
                let new_commits = matches!((&r.status, &status), (Some(Ok(old)), Ok(new)) if old.last_commit_ts != new.last_commit_ts || old.ahead != new.ahead || old.behind != new.behind);
                if matches!((&r.status, &status), (Some(Ok(old)), Ok(new)) if old != new) {
                    r.changed_at = Some(Instant::now());
                }
                if new_commits && matches!(&self.view, View::Detail { path: p, .. } if *p == path) {
                    self.load_activity(path.clone());
                }
                let auto_summary = self.auto_summary;
                let r = &mut self.repos[i];
                r.status = Some(status);
                // A repo with no commits yet, or one git can't read right now, keeps what it had.
                if let Some(Ok(mut log)) = log {
                    if let Some(old) = &r.log {
                        for c in &mut log {
                            c.arrived = match old.iter().find(|o| o.hash == c.hash) {
                                Some(o) => o.arrived,
                                None => Some(Instant::now()),
                            };
                        }
                    }
                    r.log = Some(log);
                }
                // A re-check that finds the same changes keeps the summary as it is (a failure message, too).
                if !quiet || r.context != context {
                    // New changes found in the background get summarized once they settle; each change restarts the wait.
                    r.settling = (auto_summary && quiet && context.is_some()).then(Instant::now);
                    r.context = context;
                    match cached {
                        Some(c) => r.summary = SummaryState::Done(c),
                        None if !matches!(r.summary, SummaryState::Pending) => r.summary = SummaryState::None,
                        None => {}
                    }
                }
                // Background re-checks never call the AI on their own; only a scan you started does.
                if self.auto && !quiet && self.repos[i].context.is_some() {
                    self.summarize(i, false);
                }
            }
            Msg::CommitMessage { path, result } => {
                self.drafting.remove(&path);
                let Some(Modal::Commit { path: open, message, generating, .. }) = &mut self.modal else { return };
                if *open != path {
                    return;
                }
                *generating = false;
                match result {
                    // Never overwrite what the user has started typing.
                    Ok(m) if message.trim().is_empty() => *message = m,
                    Ok(_) => {}
                    Err(e) => self.notice = Some(format!("Claude could not write a message: {e}")),
                }
            }
            Msg::GitDone { path, result } => {
                self.operating.remove(&path);
                let i = self.repo_idx(&path);
                let name = i.map(|i| self.repos[i].name.clone()).unwrap_or_default();
                if let (Some(i), Ok(_)) = (i, &result) {
                    self.repos[i].sync_issue = None;
                }
                self.notice = Some(match result {
                    Ok(m) => format!("{name}: {m} ✓"),
                    Err(e) => format!("{name}: {e}"),
                });
                // The next one checks the repo as it finds it, so a failure here doesn't stop it.
                if !self.run_queued(&path) {
                    self.spawn_scan(vec![path], false, false);
                }
            }
            Msg::Synced { path, result } => self.sync_done(path, result),
            Msg::Changed(paths) => {
                for p in &paths {
                    self.touch(p);
                }
            }
            Msg::ChangesLost => self.changes_lost = true,
            Msg::WatchFailed(e) => self.watch_failed(&e),
            Msg::Exchange { id, exchange } => self.exchange = Some((id, exchange)),
            Msg::Sent { name, result } => {
                self.notice = Some(result.map_or_else(|e| format!("Not sent to \"{name}\": {e}"), |done| format!("{done} ✓")));
            }
            Msg::AgentsTouched => self.claude.touched |= self.live,
            Msg::Agents { claude, sessions, failed } => {
                let (reading, whose) = if claude { (&mut self.claude, "Claude") } else { (&mut self.local, "Antigravity") };
                reading.running = false;
                // A failed read leaves none rather than old ones, which could say "working" forever.
                reading.sessions = sessions;
                if let Some(e) = failed {
                    if !std::mem::replace(&mut reading.failed, true) {
                        self.notice = Some(format!("Can't list {whose} sessions: {e}"));
                    }
                }
                self.assign_agents();
            }
            Msg::Activity { path, result } => {
                if let Some(i) = self.repo_idx(&path) {
                    self.repos[i].activity = Some(result);
                }
            }
            Msg::Summarized { path, context, result } => {
                let auto_summary = self.auto_summary;
                let Some(i) = self.repo_idx(&path) else { return };
                let r = &mut self.repos[i];
                // The changes moved on while the AI was working: drop the stale answer and wait for the new ones to settle.
                if r.context.as_ref() != Some(&context) {
                    r.summary = SummaryState::None;
                    r.settling = (auto_summary && r.context.is_some()).then(Instant::now);
                    return;
                }
                r.summary = match result {
                    Ok(t) => SummaryState::Done(t),
                    Err(e) => SummaryState::Failed(e),
                };
            }
        }
    }

    /// Everything pending in one scrollable view: uncommitted changes, unpushed commits, incoming commits.
    fn open_diff(&mut self, i: usize) {
        let r = &self.repos[i];
        let Some(Ok(s)) = &r.status else { return };
        let mut uncommitted = git::diff(&r.path, s.initial, false);
        let untracked: Vec<&str> = s.files.iter().filter(|f| f.code == "??").map(|f| f.path.as_str()).collect();
        if !untracked.is_empty() {
            uncommitted.push_str("\n# Untracked\n");
            for u in untracked {
                uncommitted.push_str(&format!("?? {u}\n"));
            }
        }
        let mut text = String::new();
        if !uncommitted.trim().is_empty() {
            text.push_str(&format!("### Uncommitted changes ({} files)\n\n{uncommitted}", s.files.len()));
        }
        let unpushed = git::unpushed_log(&r.path, s);
        if !unpushed.is_empty() {
            text.push_str(&format!("\n### Unpushed commits ({})\n\n{unpushed}", s.unpushed_count));
        }
        let incoming = git::incoming_log(&r.path, s);
        if !incoming.is_empty() {
            text.push_str(&format!("\n### Incoming commits you are behind on ({}), u pulls them\n\n{incoming}", s.behind));
        }
        if text.trim().is_empty() {
            self.notice = Some(format!("{}: nothing pending, no changes and nothing to push or pull (f fetches)", r.name));
            return;
        }
        let title = r.name.clone();
        self.show_text(title, text);
    }

    /// Asks before throwing away the uncommitted changes to the highlighted file.
    fn confirm_discard(&mut self, i: usize, item: Option<Item>) {
        let Some(Item::File(f)) = item else {
            self.notice = Some("Highlight a changed file (↑↓) to discard its changes".into());
            return;
        };
        let question = match f.code.as_str() {
            "??" if f.path.ends_with('/') => format!("Delete the new folder {} and everything in it?", f.path),
            "??" => format!("Delete the new file {}?", f.path),
            _ if f.submodule.is_some() => format!(
                "{} is a submodule checked out at a different commit.\n\nCheck out the commit this repo records (git submodule update)?",
                f.path
            ),
            c if c.starts_with('A') => format!("Delete {}? It is new, so there is no earlier version.", f.path),
            _ => format!("Discard all changes to {}, staged and unstaged?\n\nIt goes back to the last commit.", f.path),
        };
        let path = self.repos[i].path.clone();
        self.modal = Some(Modal::Confirm { path, title: " Discard ", question, action: Action::Discard(f) });
    }

    fn open_item(&mut self, i: usize, item: Item) {
        let r = &self.repos[i];
        let Some(Ok(s)) = &r.status else { return };
        let (title, text) = match &item {
            Item::Session(id) => {
                let s = r.agents.iter().find(|a| a.session.id == *id).map(|a| a.session.clone());
                return s.iter().for_each(|s| self.open_session(s));
            }
            Item::Commit(hash) => (format!("{} · {hash}", r.name), git::show(&r.path, hash)),
            Item::File(f) => (format!("{} · {}", r.name, f.path), git::file_diff(&r.path, s.initial, f)),
        };
        self.show_text(title, text);
    }

    fn show_text(&mut self, title: String, text: String) {
        let lines = text.lines().take(50_000).map(|l| l.replace('\t', "    ")).collect();
        let back = std::mem::replace(&mut self.view, View::List);
        self.view = View::Diff { title, lines, scroll: 0, back: Box::new(back) };
    }

    /// Starts a Claude Code session in the repo (or resumes the last one there) in a new terminal window, so
    /// gitglance stays live beside it. Without a desktop to open a window on, it runs in this terminal instead.
    fn open_agent(&mut self, i: usize, resume: bool) {
        let r = &self.repos[i];
        let mut cmd: Vec<String> = std::env::var("GITGLANCE_AGENT_CMD")
            .ok()
            .filter(|c| !c.trim().is_empty())
            .unwrap_or_else(|| "claude".into())
            .split_whitespace()
            .map(String::from)
            .collect();
        if !on_path(&cmd[0]) {
            self.notice = Some(format!("{} is not on your PATH (GITGLANCE_AGENT_CMD picks another command)", cmd[0]));
            return;
        }
        if resume {
            cmd.push("--continue".into());
        }
        let what = if resume { "Resumed the last agent session" } else { "Started an agent session" };
        self.notice = Some(match launch_in_window(&r.path, &format!("{} · agent", r.name), &cmd) {
            Ok(true) => format!("{what} for {} in a new window", r.name),
            Ok(false) => {
                self.handoff = Some((r.path.clone(), cmd));
                return;
            }
            Err(e) => format!("Could not open a terminal window: {e}"),
        });
    }

    /// Every session on the machine that the filter lets through, the ones that need you first.
    pub fn sessions(&self) -> Vec<&agents::Session> {
        let f = self.filter.to_lowercase();
        let mut v: Vec<&agents::Session> = self
            .claude
            .sessions
            .iter()
            .chain(&self.local.sessions)
            .filter(|s| {
                f.is_empty() || [&s.name, s.agent.name(), &self.session_place(s).0].iter().any(|t| t.to_lowercase().contains(&f))
            })
            .collect();
        v.sort_by_key(|s| (s.state, Reverse(s.active)));
        v
    }

    /// Where a session works, as short as it can be said (the repo's name in the list, or else the folder), and the
    /// worktree if it's in one.
    pub fn session_place(&self, s: &agents::Session) -> (String, Option<String>) {
        // A path's end says the most: `…/scratch-2026-12-17`.
        let short = |path: &Path| {
            let shown = if path == self.root { self.root_display.clone() } else { tilde(path) };
            match path.file_name() {
                Some(end) if shown.chars().count() > 30 => format!("…/{}", end.to_string_lossy()),
                _ => shown,
            }
        };
        let Some(p) = s.places.first() else { return (short(&s.cwd), None) };
        let name = |path: &Path| self.repos.iter().find(|r| r.path == path).map_or_else(|| short(path), |r| r.name.clone());
        let mut place = name(&p.repo);
        // Antigravity doesn't say which of its workspace's repos it's in.
        if s.agent == agents::Agent::Antigravity && s.places.len() > 1 {
            place.push_str(&format!(" +{}", s.places.len() - 1));
        }
        let worktree = (p.checkout != p.repo).then(|| p.checkout.file_name().unwrap_or_default().to_string_lossy().into_owned());
        (place, worktree)
    }

    /// The selection follows the session, not the row: rows move whenever one starts or stops working.
    pub fn session_pos(&mut self) -> Option<(usize, agents::Session)> {
        let all = self.sessions();
        let at = self.session_sel.as_ref().and_then(|id| all.iter().position(|s| s.id == *id));
        let pos = at.unwrap_or(self.last_session_pos.min(all.len().saturating_sub(1)));
        let s = (*all.get(pos)?).clone();
        self.last_session_pos = pos;
        Some((pos, s))
    }

    fn move_session(&mut self, delta: isize) {
        let Some((pos, _)) = self.session_pos() else { return };
        let all = self.sessions();
        let to = (pos as isize + delta).clamp(0, all.len() as isize - 1) as usize;
        let id = all[to].id.clone();
        self.session_sel = Some(id);
    }

    /// Reads what was last said in the selected session, again when something happened in it.
    fn load_exchange(&mut self) {
        if !matches!(self.view, View::Sessions) {
            return;
        }
        let Some((_, s)) = self.session_pos() else { return };
        // Whatever is selected first stays selected, even when another session moves to the top.
        self.session_sel.get_or_insert_with(|| s.id.clone());
        let want = (s.id.clone(), s.active);
        if self.exchange_for.as_ref() == Some(&want) {
            return;
        }
        self.exchange_for = Some(want);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let exchange = s.exchange();
            let _ = tx.send(Msg::Exchange { id: s.id, exchange });
        });
    }

    /// The page with every session.
    fn sessions_key(&mut self, k: KeyEvent) -> bool {
        let selected = self.session_pos().map(|(_, s)| s);
        match (k.code, selected) {
            (KeyCode::Char('q'), _) => return true,
            (KeyCode::Esc, _) if !self.filter.is_empty() => self.filter.clear(),
            (KeyCode::Esc | KeyCode::BackTab, _) => self.view = View::List,
            (KeyCode::Tab, _) => self.view = View::Commits,
            (KeyCode::Down | KeyCode::Char('j'), _) => self.move_session(1),
            (KeyCode::Up | KeyCode::Char('k'), _) => self.move_session(-1),
            (KeyCode::PageDown, _) => self.move_session(10),
            (KeyCode::PageUp, _) => self.move_session(-10),
            (KeyCode::Home | KeyCode::Char('g'), _) => self.move_session(-1_000_000),
            (KeyCode::End | KeyCode::Char('G'), _) => self.move_session(1_000_000),
            (KeyCode::Char('/'), _) => self.filtering = true,
            (KeyCode::Char('r'), _) => self.rescan(false, false),
            (KeyCode::Char('w'), _) => self.toggle_live(),
            (KeyCode::Enter, Some(s)) => self.open_session(&s),
            (KeyCode::Char('m'), Some(s)) => self.modal = Some(Modal::Message { to: Box::new(s), text: String::new() }),
            (KeyCode::Char('t'), Some(s)) => self.handoff = Some((s.places.first().map_or(s.cwd, |p| p.checkout.clone()), Vec::new())),
            // The latest exchange in full, when it doesn't fit beside the list.
            (KeyCode::Char(' '), Some(s)) => {
                let Some((_, e)) = self.exchange.as_ref().filter(|(id, _)| *id == s.id) else { return false };
                let part = |title: &str, t: &Option<String>| t.as_ref().map(|t| format!("### {title}\n\n{t}\n\n"));
                let text = [part("You", &e.asked), part(s.agent.name(), &e.replied)].into_iter().flatten().collect::<String>();
                if text.is_empty() {
                    self.notice = Some("Nothing readable was said in it yet".into());
                } else {
                    self.show_text(s.name, text);
                }
            }
            // The repo it works in, with its changes.
            (KeyCode::Right | KeyCode::Char('l'), Some(s)) => {
                let repo = s.places.iter().find_map(|p| agents::owner(self.repos.iter().map(|r| r.path.as_path()), p)).map(|(p, _)| p.to_path_buf());
                match repo.and_then(|p| self.repo_idx(&p)) {
                    Some(i) => self.open_detail(i),
                    None => self.notice = Some(format!("It doesn't work in a repo below {}", self.root_display)),
                }
            }
            _ => {}
        }
        false
    }

    fn send_message(&mut self) {
        let Some(Modal::Message { to, text }) = &self.modal else { return };
        let (to, text) = (to.clone(), text.trim().to_string());
        if text.is_empty() {
            self.notice = Some("Write a message first".into());
            return;
        }
        self.modal = None;
        if !to.takes_messages() {
            self.notice = Some(match copy(&text) {
                Ok(()) => {
                    self.open_session(&to);
                    format!("Copied your message; paste it into \"{}\" in Antigravity", to.name)
                }
                Err(e) => format!("Antigravity's app takes no messages, and copying yours failed: {e}"),
            });
            return;
        }
        self.notice = Some(format!("Sending to \"{}\"…", to.name));
        let tx = self.tx.clone();
        thread::spawn(move || {
            let result = to.send(&text);
            let _ = tx.send(Msg::Sent { name: to.name, result });
        });
    }

    /// Goes on with a running session, in its own app or in a new terminal window (see `Session::open`).
    fn open_session(&mut self, s: &agents::Session) {
        use agents::Open;
        let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        self.notice = Some(match s.open() {
            Open::Window(cmd, _) if !on_path(&cmd[0]) => format!("{} is not on your PATH", cmd[0]),
            // The agents look a conversation up by the folder it was started in.
            Open::Window(cmd, done) => match launch_in_window(&s.cwd, &format!("{} · agent", s.name), &cmd) {
                Ok(true) => done,
                Ok(false) => {
                    self.handoff = Some((s.cwd.clone(), cmd));
                    return;
                }
                Err(e) => format!("Could not open a terminal window: {e}"),
            },
            Open::Link(url, done) => start(opener, &[&url]).map_or_else(|e| format!("Could not open {url}: {e}"), |_| done),
            Open::Antigravity(done) if cfg!(target_os = "macos") => {
                start(opener, &["-b", "com.google.antigravity"]).map_or_else(|e| format!("Could not open Antigravity: {e}"), |_| done)
            }
            Open::Antigravity(note) | Open::No(note) => note,
        });
    }

    /// Opens the repo folder in the file manager (Finder on macOS, the default one via xdg-open elsewhere).
    fn open_in_file_manager(&mut self, i: usize) {
        use std::process::{Command, Stdio};
        let cmd = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
        let _ = Command::new(cmd)
            .arg(&self.repos[i].path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    /// Returns true when the app should quit.
    fn on_key(&mut self, k: KeyEvent) -> bool {
        self.notice = None;
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return true;
        }
        if self.modal.is_some() {
            self.modal_key(k);
            return false;
        }
        if self.filtering {
            match k.code {
                KeyCode::Esc => {
                    self.filter.clear();
                    self.filtering = false;
                }
                KeyCode::Enter => self.filtering = false,
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Down if matches!(self.view, View::Sessions) => self.move_session(1),
                KeyCode::Up if matches!(self.view, View::Sessions) => self.move_session(-1),
                KeyCode::Down if matches!(self.view, View::Commits) => self.move_board(1),
                KeyCode::Up if matches!(self.view, View::Commits) => self.move_board(-1),
                KeyCode::Down => self.move_sel(1),
                KeyCode::Up => self.move_sel(-1),
                KeyCode::Char(c) => self.filter.push(c),
                _ => {}
            }
            return false;
        }
        if k.code == KeyCode::Char('U') {
            self.sync_all();
            return false;
        }
        if k.code == KeyCode::Char('?') {
            self.modal = Some(Modal::Help { scroll: 0 });
            return false;
        }
        let quit = match self.view {
            View::List => self.list_key(k),
            View::Detail { .. } => self.detail_key(k),
            View::Diff { .. } => self.diff_key(k),
            View::Commits => self.commits_key(k),
            View::Sessions => self.sessions_key(k),
        };
        // One repo has no list to go back to: whatever leads there lands on its details again.
        if self.single && matches!(self.view, View::List) && !self.repos.is_empty() {
            self.open_detail(0);
        }
        quit
    }

    fn list_key(&mut self, k: KeyEvent) -> bool {
        match k.code {
            KeyCode::Char('q') => return true,
            KeyCode::Esc if self.filter.is_empty() => return true,
            KeyCode::Esc => self.filter.clear(),
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
            KeyCode::PageDown => self.move_sel(10),
            KeyCode::PageUp => self.move_sel(-10),
            KeyCode::Home | KeyCode::Char('g') => self.move_sel(-1_000_000),
            KeyCode::End | KeyCode::Char('G') => self.move_sel(1_000_000),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if let Some(i) = self.selected_idx() {
                    self.open_detail(i);
                }
            }
            KeyCode::Char('s') => {
                if let Some(i) = self.selected_idx() {
                    self.summarize(i, true);
                    self.prefetch_message(i);
                }
            }
            KeyCode::Char('S') => self.summarize_all(),
            KeyCode::Char('c') => {
                if let Some(i) = self.selected_idx() {
                    self.open_commit(i);
                }
            }
            KeyCode::Char('P') => {
                if let Some(i) = self.selected_idx() {
                    self.confirm_push(i);
                }
            }
            KeyCode::Char('u') => {
                if let Some(i) = self.selected_idx() {
                    self.update(i);
                }
            }
            KeyCode::Char('d') => {
                if let Some(i) = self.selected_idx() {
                    self.open_diff(i);
                }
            }
            KeyCode::Char('o') => {
                if let Some(i) = self.selected_idx() {
                    self.open_in_file_manager(i);
                }
            }
            KeyCode::Char('t') => {
                if let Some(i) = self.selected_idx() {
                    self.handoff = Some((self.repos[i].path.clone(), Vec::new()));
                }
            }
            KeyCode::Char('A') | KeyCode::Char('R') => {
                if let Some(i) = self.selected_idx() {
                    self.open_agent(i, k.code == KeyCode::Char('R'));
                }
            }
            KeyCode::Char('r') => self.rescan(false, false),
            KeyCode::Char('f') => self.rescan(true, false),
            KeyCode::Char('w') => self.toggle_live(),
            KeyCode::Char('a') => self.show_all = !self.show_all,
            KeyCode::Char('x') => {
                if let Some(i) = self.selected_idx() {
                    self.toggle_ignore(i);
                }
            }
            KeyCode::Char('I') => {
                self.show_ignored = !self.show_ignored;
                let n = self.repos.iter().filter(|r| r.ignored).count();
                self.notice = Some(match (self.show_ignored, n) {
                    (true, 0) => format!("Nothing ignored yet. Press x on a repo, or list repos in {}", ignore::FILE_NAME),
                    (true, _) => format!("Showing {n} ignored repos at the bottom. x un-ignores"),
                    (false, _) => "Hiding ignored repos".into(),
                });
            }
            KeyCode::Char('/') => self.filtering = true,
            KeyCode::Tab => self.view = View::Sessions,
            KeyCode::BackTab => self.view = View::Commits,
            _ => {}
        }
        false
    }

    /// The recent-commits board. Repo keys act on the selected row's repo.
    fn commits_key(&mut self, k: KeyEvent) -> bool {
        match k.code {
            KeyCode::Char('q') => return true,
            KeyCode::Esc if !self.filter.is_empty() => self.filter.clear(),
            KeyCode::Esc | KeyCode::Tab => self.view = View::List,
            KeyCode::BackTab => self.view = View::Sessions,
            KeyCode::Down | KeyCode::Char('j') => self.move_board(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_board(-1),
            KeyCode::PageDown => self.move_board(10),
            KeyCode::PageUp => self.move_board(-10),
            KeyCode::Home | KeyCode::Char('g') => self.move_board(-1_000_000),
            KeyCode::End | KeyCode::Char('G') => self.move_board(1_000_000),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => self.board_enter(),
            KeyCode::Char(']') => self.set_period(self.period.step(1)),
            KeyCode::Char('[') => self.set_period(self.period.step(-1)),
            KeyCode::Char(c @ '1'..='4') => self.set_period(Period::ALL[c as usize - '1' as usize]),
            KeyCode::Char('/') => self.filtering = true,
            KeyCode::Char('r') => self.rescan(false, false),
            KeyCode::Char('f') => self.rescan(true, false),
            KeyCode::Char('w') => self.toggle_live(),
            KeyCode::Char('t') | KeyCode::Char('o') | KeyCode::Char('A') | KeyCode::Char('R') => {
                let Some(i) = self.board_repo() else { return false };
                match k.code {
                    KeyCode::Char('t') => self.handoff = Some((self.repos[i].path.clone(), Vec::new())),
                    KeyCode::Char('o') => self.open_in_file_manager(i),
                    c => self.open_agent(i, c == KeyCode::Char('R')),
                }
            }
            _ => {}
        }
        false
    }

    fn detail_key(&mut self, k: KeyEvent) -> bool {
        let View::Detail { path, .. } = &self.view else { return false };
        let path = path.clone();
        let items = self.repo_idx(&path).map(|i| detail_items(&self.repos[i])).unwrap_or_default();
        let n = items.len();
        let View::Detail { scroll, sel, .. } = &mut self.view else { return false };
        // Moves the highlight through commits and files; scrolls instead when there is nothing to select.
        let mut move_by = |d: isize| {
            if n == 0 {
                *scroll = (*scroll as isize + d).max(0) as u16;
                return;
            }
            *sel = match *sel {
                None if d > 0 => Some((d as usize - 1).min(n - 1)),
                None => None,
                Some(x) if (x as isize) + d < 0 => {
                    *scroll = 0;
                    None
                }
                Some(x) => Some(((x as isize + d) as usize).min(n - 1)),
            };
        };
        match k.code {
            KeyCode::Char('q') => return true,
            KeyCode::Esc if self.single => return true,
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => {
                self.sel_path = Some(path);
                self.view = View::List;
            }
            KeyCode::Down | KeyCode::Char('j') => move_by(1),
            KeyCode::Up | KeyCode::Char('k') => move_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => move_by(10),
            KeyCode::PageUp => move_by(-10),
            KeyCode::Home | KeyCode::Char('g') => move_by(-1_000_000),
            KeyCode::End | KeyCode::Char('G') => move_by(1_000_000),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                let picked = sel.and_then(|s| items.into_iter().nth(s));
                if let (Some(item), Some(i)) = (picked, self.repo_idx(&path)) {
                    self.open_item(i, item);
                }
            }
            KeyCode::Char('n') | KeyCode::Char('p') => {
                self.sel_path = Some(path);
                self.move_sel(if k.code == KeyCode::Char('n') { 1 } else { -1 });
                if let Some(i) = self.selected_idx() {
                    self.open_detail(i);
                }
            }
            KeyCode::Char('s') => {
                if let Some(i) = self.repo_idx(&path) {
                    self.summarize(i, true);
                }
            }
            KeyCode::Char('d') => {
                if let Some(i) = self.repo_idx(&path) {
                    self.open_diff(i);
                }
            }
            KeyCode::Char('c') => {
                if let Some(i) = self.repo_idx(&path) {
                    self.open_commit(i);
                }
            }
            KeyCode::Char('P') => {
                if let Some(i) = self.repo_idx(&path) {
                    self.confirm_push(i);
                }
            }
            KeyCode::Char('u') => {
                if let Some(i) = self.repo_idx(&path) {
                    self.update(i);
                }
            }
            KeyCode::Char('o') => {
                if let Some(i) = self.repo_idx(&path) {
                    self.open_in_file_manager(i);
                }
            }
            KeyCode::Char('x') => {
                let picked = sel.and_then(|s| items.into_iter().nth(s));
                if let Some(i) = self.repo_idx(&path) {
                    self.confirm_discard(i, picked);
                }
            }
            KeyCode::Char('t') => self.handoff = Some((path, Vec::new())),
            KeyCode::Char('m') => {
                let picked = sel.and_then(|s| items.into_iter().nth(s));
                let agents = self.repo_idx(&path).map(|i| &self.repos[i].agents);
                match (picked, agents) {
                    (Some(Item::Session(id)), Some(agents)) => {
                        let to = agents.iter().find(|a| a.session.id == id).map(|a| a.session.clone());
                        self.modal = to.map(|s| Modal::Message { to: Box::new(s), text: String::new() });
                    }
                    _ => self.notice = Some("Highlight a session (↑↓) to send it a message".into()),
                }
            }
            KeyCode::Char('A') | KeyCode::Char('R') => {
                if let Some(i) = self.repo_idx(&path) {
                    self.open_agent(i, k.code == KeyCode::Char('R'));
                }
            }
            KeyCode::Char('r') => self.rescan(false, false),
            _ => {}
        }
        false
    }

    /// Scrolling and going back on the diff pages.
    fn diff_key(&mut self, k: KeyEvent) -> bool {
        let from_feed = matches!(&self.view, View::Diff { back, .. } if matches!(**back, View::Commits));
        let View::Diff { scroll, lines, .. } = &mut self.view else { return false };
        let max = lines.len().saturating_sub(5) as i32;
        let mut scroll_by = |d: i32| *scroll = (*scroll as i32 + d).clamp(0, max.max(0)) as u16;
        match k.code {
            KeyCode::Char('q') => return true,
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') | KeyCode::Backspace => {
                if let View::Diff { back, .. } = std::mem::replace(&mut self.view, View::List) {
                    self.view = *back;
                }
            }
            KeyCode::Down | KeyCode::Char('j') => scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => scroll_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => scroll_by(30),
            KeyCode::PageUp => scroll_by(-30),
            KeyCode::Home | KeyCode::Char('g') => scroll_by(-1_000_000),
            KeyCode::End | KeyCode::Char('G') => scroll_by(1_000_000),
            KeyCode::Char('n') | KeyCode::Char('p') if from_feed => {
                self.view = View::Commits;
                self.step_commit(if k.code == KeyCode::Char('n') { 1 } else { -1 });
            }
            _ => {}
        }
        false
    }
}

// xterm's title stack: save the terminal's own title on start and put it back on the way out.
const PUSH_TITLE: &str = "\x1b[22;0t";
const POP_TITLE: &str = "\x1b[23;0t";

fn write_raw(s: &str) {
    use std::io::Write;
    let mut out = io::stdout();
    let _ = out.write_all(s.as_bytes());
    let _ = out.flush();
}

/// Is `prog` a path to a file, or the name of one in a `$PATH` folder?
fn on_path(prog: &str) -> bool {
    if prog.contains('/') {
        return Path::new(prog).is_file();
    }
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(prog).is_file()))
}

/// Puts text on the clipboard.
fn copy(text: &str) -> Result<(), String> {
    use std::io::Write;
    let (prog, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("pbcopy", &[])
    } else if on_path("wl-copy") {
        ("wl-copy", &[])
    } else {
        ("xclip", &["-selection", "clipboard"])
    };
    let mut child = Command::new(prog).args(args).stdin(Stdio::piped()).spawn().map_err(|e| format!("{prog}: {e}"))?;
    let written = child.stdin.take().map_or(Ok(()), |mut i| i.write_all(text.as_bytes()));
    written.and_then(|_| child.wait()).map_err(|e| e.to_string()).map(|_| ())
}

/// Starts a program and leaves it to itself.
fn start(prog: &str, args: &[&str]) -> Result<(), String> {
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    thread::spawn(move || child.wait());
    Ok(())
}

/// Runs `cmd` in a new terminal window in `dir`, detached so it outlives gitglance. `Ok(false)` means there is no
/// desktop or terminal launcher to open a window with.
fn launch_in_window(dir: &Path, title: &str, cmd: &[String]) -> Result<bool, String> {
    let mut c = if cfg!(target_os = "macos") {
        // Terminal.app runs a shell line: single-quote every word for the shell, then escape that for AppleScript.
        let quote = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
        let args: Vec<String> = cmd.iter().map(|a| quote(a)).collect();
        let line = format!("cd {} && {}", quote(&dir.to_string_lossy()), args.join(" "));
        let line = line.replace('\\', "\\\\").replace('"', "\\\"");
        let mut c = Command::new("osascript");
        c.args(["-e", &format!("tell application \"Terminal\" to do script \"{line}\"")]);
        c.args(["-e", "tell application \"Terminal\" to activate"]);
        c
    } else {
        let desktop = ["WAYLAND_DISPLAY", "DISPLAY"].iter().any(|v| std::env::var_os(v).is_some_and(|x| !x.is_empty()));
        if !desktop {
            return Ok(false);
        }
        if on_path("xdg-terminal-exec") {
            let mut c = Command::new("xdg-terminal-exec");
            c.arg(format!("--dir={}", dir.display())).arg(format!("--title={title}")).arg("--").args(cmd);
            c
        } else if let Some(t) = std::env::var("TERMINAL").ok().filter(|t| on_path(t)) {
            let mut c = Command::new(t);
            c.arg("-e").args(cmd);
            c
        } else {
            return Ok(false);
        }
    };
    // Terminals that ignore --dir start where they were launched from.
    c.current_dir(dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        // Its own process group, so closing gitglance's terminal doesn't take the agent's window with it.
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    thread::spawn(move || child.wait());
    Ok(true)
}

/// Hands the terminal to `cmd` (`$SHELL` when empty) in `dir` until it exits, then takes it back.
fn hand_off(terminal: &mut ratatui::DefaultTerminal, dir: &Path, cmd: &[String]) -> io::Result<()> {
    use ratatui::crossterm::{execute, terminal as term};
    ratatui::restore();
    write_raw(POP_TITLE);
    let shell = [std::env::var("SHELL").unwrap_or_else(|_| "sh".into())];
    let cmd = if cmd.is_empty() { &shell[..] } else { cmd };
    let what = if cmd == shell { "shell" } else { cmd[0].as_str() };
    println!("\n  gitglance: {what} in {}, exit to go back\n", dir.display());
    if let Err(e) = Command::new(&cmd[0]).args(&cmd[1..]).current_dir(dir).status() {
        eprintln!("could not start {}: {e}", cmd[0]);
        thread::sleep(Duration::from_secs(2));
    }
    write_raw(PUSH_TITLE);
    term::enable_raw_mode()?;
    execute!(io::stdout(), term::EnterAlternateScreen)?;
    terminal.clear()
}

fn run(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> io::Result<()> {
    use ratatui::crossterm::{execute, terminal::SetTitle};
    // Idle, it draws once a second for the clocks ("fetched 2m ago") and wakes only to check for messages.
    const FRAME: Duration = Duration::from_millis(80);
    const IDLE: Duration = Duration::from_millis(250);
    let mut title = String::new();
    let mut changed = true;
    let mut drawn = Instant::now();
    let mut themed = Instant::now();
    app.has_claude = on_path("claude");
    if app.has_claude {
        app.watch_agents();
    }
    loop {
        while let Ok(msg) = app.rx.try_recv() {
            app.handle(msg);
            changed = true;
        }
        if let Some((dir, cmd)) = app.handoff.take() {
            hand_off(terminal, &dir, &cmd)?;
            title.clear();
            app.spawn_scan(vec![dir], false, false);
            changed = true;
        }
        // The terminal may follow the system between light and dark while gitglance runs.
        if themed.elapsed() >= theme::RECHECK {
            themed = Instant::now();
            changed |= theme::recheck();
        }
        app.refresh_if_due();
        app.refresh_agents();
        app.load_exchange();
        app.summarize_if_lingering();
        app.summarize_settled();
        let t = app.window_title();
        if t != title {
            let _ = execute!(io::stdout(), SetTitle(&t));
            title = t;
        }
        let animating = ui::animating();
        if changed || animating || drawn.elapsed() >= Duration::from_secs(1) {
            if animating {
                app.tick = app.tick.wrapping_add(1);
            }
            terminal.draw(|f| {
                ui::draw(f, app);
                ui::blank_under_wide(f.buffer_mut());
            })?;
            drawn = Instant::now();
            changed = false;
        }
        if event::poll(if ui::animating() { FRAME } else { IDLE })? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Press && app.on_key(k) {
                    return Ok(());
                }
            }
            // A key, a resize or a focus change: draw right away.
            changed = true;
        }
    }
}

fn main() -> io::Result<()> {
    // Only as the first argument, so `gitglance ./update` still scans a folder by that name.
    if std::env::args().nth(1).as_deref() == Some("update") {
        return self_update();
    }
    let mut root = None;
    let mut depth = 2;
    let mut auto = false;
    let mut auto_summary = true;
    let mut interval = Duration::from_secs(5);
    let mut fetch_every = Some(Duration::from_secs(5 * 60));
    let mut single = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!("gitglance {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "-d" | "--depth" => depth = args.next().and_then(|v| v.parse().ok()).unwrap_or(depth),
            "-s" | "--summarize" => auto = true,
            "--no-auto-summary" => auto_summary = false,
            "--repo" => single = true,
            "-i" | "--interval" => {
                if let Some(secs) = args.next().and_then(|v| v.parse().ok()) {
                    interval = Duration::from_secs(secs);
                }
            }
            "-F" | "--fetch-every" => {
                if let Some(mins) = args.next().and_then(|v| v.parse::<u64>().ok()) {
                    fetch_every = (mins > 0).then(|| Duration::from_secs(mins * 60));
                }
            }
            other => root = Some(PathBuf::from(other)),
        }
    }
    let mut root = root.map_or_else(std::env::current_dir, Ok)?.canonicalize()?;
    if single {
        // The repo's top level, so running it from any subfolder shows that repo.
        match git::git(&root, &["rev-parse", "--show-toplevel"]) {
            Ok(top) => root = PathBuf::from(top.trim()).canonicalize()?,
            Err(_) => {
                eprintln!("gitglance: {} is not in a git repository", root.display());
                std::process::exit(1);
            }
        }
        depth = 0;
    }
    let mut app = App::new(root, depth, auto, auto_summary, interval, fetch_every);
    app.single = single;
    app.show_all = single;
    app.watch();
    app.rescan(false, false);
    if single && !app.repos.is_empty() {
        app.open_detail(0);
    }

    // Before the TUI takes the screen, so the answer is read here and not as keys.
    theme::detect();
    let mut terminal = ratatui::init();
    write_raw(PUSH_TITLE);
    let result = run(&mut terminal, &mut app);
    ratatui::restore();
    write_raw(POP_TITLE);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_shortcut_covers_hidden_repos_honors_ignores_and_continues_after_errors() {
        let dir = git::tests::TestDir::new();
        for name in ["hidden", "ignored", "broken"] {
            let path = dir.0.join(name);
            git::git(&dir.0, &["init", "--initial-branch=main", path.to_str().unwrap()]).unwrap();
            git::git(&path, &["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "--allow-empty", "-m", "initial"]).unwrap();
            if name != "hidden" {
                git::git(&path, &["remote", "add", "origin", dir.0.join("missing.git").to_str().unwrap()]).unwrap();
            }
        }
        std::fs::write(dir.0.join(ignore::FILE_NAME), "ignored\n").unwrap();
        let mut app = App::new(dir.0.clone(), 2, false, false, Duration::ZERO, None);
        app.rescan(false, false);
        app.filter = "broken".into();
        let key = KeyEvent::new(KeyCode::Char('U'), KeyModifiers::SHIFT);
        assert!(!app.on_key(key));
        assert!(app.sync_requested, "sync waits for the startup scan");
        assert!(!app.on_key(key));
        assert!(app.notice.as_deref().unwrap().contains("already running"));
        // A write started while the sync waits runs first, and the sync waits for it.
        let ran = Arc::new(Mutex::new(false));
        let flag = ran.clone();
        app.start_op(dir.0.join("hidden"), "test", move |_| {
            *flag.lock().unwrap() = true;
            Ok("done".into())
        });
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            app.refresh_if_due();
            if !app.sync_requested && app.syncing.is_none() {
                break;
            }
            assert!(Instant::now() < deadline, "sync did not finish");
            if let Ok(msg) = app.rx.recv_timeout(Duration::from_millis(100)) {
                app.handle(msg);
            }
        }
        assert!(*ran.lock().unwrap(), "the write ran");
        // No results page: the list stays put, and only the failed repo gets a marker.
        assert!(matches!(app.view, View::List));
        assert_eq!(app.notice.as_deref(), Some("Synced 2 repos: 1 needs a look (marked !)"));
        fn issue(app: &App, name: &str) -> Option<String> {
            app.repos.iter().find(|r| r.name == name).unwrap().sync_issue.clone()
        }
        assert!(issue(&app, "broken").unwrap().contains("fetch failed"));
        assert_eq!(issue(&app, "hidden"), None, "a repo with no remote is skipped quietly");
        assert!(app.operating.is_empty());
        // Let the final status refresh finish before the temporary repos are removed.
        while app.repos.iter().any(|r| r.busy || r.checking) {
            app.handle(app.rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        app.filter.clear();
        app.notice = None;
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 20)).unwrap();
        term.draw(|f| ui::draw(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let screen: Vec<String> =
            (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()).collect();
        let row = |name: &str| screen.iter().find(|l| l.trim_start_matches([' ', '▌']).starts_with(name)).cloned();
        let broken = row("broken").expect("the failed repo is listed");
        assert!(broken.contains("! ") && broken.contains("fetch failed"), "{screen:#?}");
        assert!(row("hidden").is_none_or(|l| !l.contains('!')), "{screen:#?}");
        // A successful operation on the repo clears its marker.
        let path = dir.0.join("broken");
        app.start_op(path.clone(), "test", |_| Ok("done".into()));
        while app.operating.contains(&path) || app.repos.iter().any(|r| r.busy || r.checking) {
            app.handle(app.rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        assert_eq!(issue(&app, "broken"), None);
    }

    fn settle(app: &mut App) {
        while app.repos.iter().any(|r| r.busy || r.checking) {
            app.handle(app.rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
    }

    fn screen(app: &mut App) -> Vec<String> {
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        term.draw(|f| ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()).collect()
    }

    #[test]
    fn recent_commits_board_groups_repos_by_newest_commit_and_follows_the_selection() {
        let dir = git::tests::TestDir::new();
        let now = unix_now();
        // Each commit adds a three-line file, at a set time before now.
        let commit = |repo: &str, author: &str, msg: &str, ago: i64| {
            let path = dir.0.join(repo);
            std::fs::write(path.join(format!("{msg}.txt")), "a\nb\nc\n").unwrap();
            git::git(&path, &["add", "--all"]).unwrap();
            let out = Command::new("git")
                .args(["-C", path.to_str().unwrap(), "-c", &format!("user.name={author}"), "-c", "user.email=a@example.com"])
                .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", "commit", "--quiet", "-m", msg])
                .env("GIT_COMMITTER_DATE", format!("@{} +0000", now - ago))
                .env("GIT_AUTHOR_DATE", format!("@{} +0000", now - ago))
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        };
        for name in ["alpha", "beta"] {
            git::git(&dir.0, &["init", "--quiet", "--initial-branch=main", dir.0.join(name).to_str().unwrap()]).unwrap();
        }
        commit("alpha", "Agent", "alpha old", 3 * 86_400);
        commit("alpha", "Agent", "alpha one", 7_200);
        commit("beta", "Ana Silva", "beta two", 5_000);
        commit("alpha", "Agent", "alpha three", 4_000);
        commit("alpha", "Agent", "alpha four", 3_000);
        commit("alpha", "Agent", "alpha five", 2_000);
        let mut app = App::new(dir.0.clone(), 2, false, false, Duration::ZERO, None);
        app.me = Some("Agent".into());
        app.rescan(false, false);
        settle(&mut app);
        let names = |app: &App| -> Vec<String> {
            app.board()
                .1
                .iter()
                .map(|&r| match r {
                    BoardRow::Repo(i) => format!("[{}]", app.repos[i].name),
                    BoardRow::Commit(i, j) => app.commit(i, j).subject.clone(),
                    BoardRow::More(_, n) => format!("+{n}"),
                })
                .collect()
        };
        // The last 24 hours: alpha has the newest commit, so it heads the board, folded to its 3 newest.
        assert_eq!(names(&app), ["[alpha]", "alpha five", "alpha four", "alpha three", "+1", "[beta]", "beta two"]);
        let key = |app: &mut App, code: KeyCode| app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        key(&mut app, KeyCode::Tab);
        assert!(matches!(app.view, View::Sessions));
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Char('4'));
        assert_eq!(names(&app)[..5], ["[alpha]", "alpha five", "alpha four", "alpha three", "+2"]);
        for _ in 0..3 {
            key(&mut app, KeyCode::Char('['));
        }
        assert_eq!(app.period, Period::Hour);
        assert_eq!(names(&app), ["[alpha]", "alpha five", "alpha four"]);
        key(&mut app, KeyCode::Char(']'));
        key(&mut app, KeyCode::Char(']'));
        assert_eq!(app.period, Period::Day);

        let shown = screen(&mut app);
        let row = |s: &[String], text: &str| s.iter().find(|l| l.contains(text)).cloned().unwrap_or_default();
        let alpha = row(&shown, "alpha ");
        assert!(alpha.starts_with(" ▌") && alpha.contains("4 commits") && alpha.contains("+12"), "{shown:#?}");
        assert!(row(&shown, "beta two").contains("Ana") && !row(&shown, "alpha five").contains("Agent"), "{shown:#?}");
        assert!(row(&shown, "beta two").contains("1 file") && row(&shown, "beta two").contains("+3"), "{shown:#?}");
        assert!(!shown.iter().any(|l| l.contains('●')), "nothing is new on the first scan: {shown:#?}");

        // ⏎ on "… 1 more" unfolds alpha; ⏎ on the repo folds it again.
        for _ in 0..4 {
            key(&mut app, KeyCode::Down);
        }
        key(&mut app, KeyCode::Enter);
        assert_eq!(names(&app)[..6], ["[alpha]", "alpha five", "alpha four", "alpha three", "alpha one", "[beta]"]);
        key(&mut app, KeyCode::Home);
        key(&mut app, KeyCode::Enter);
        assert_eq!(names(&app)[4], "+1");

        // Select beta's commit. A new beta commit moves beta to the top; the selection stays on "beta two".
        key(&mut app, KeyCode::End);
        commit("beta", "Ana Silva", "beta six", 10);
        app.rescan(false, true);
        settle(&mut app);
        assert_eq!(names(&app)[..3], ["[beta]", "beta six", "beta two"]);
        let shown = screen(&mut app);
        assert!(row(&shown, "beta six").contains('●') && row(&shown, "2 commits").contains('●'), "{shown:#?}");
        assert!(row(&shown, "beta two").starts_with(" ▌"), "{shown:#?}");

        // ⏎ shows the commit; n steps past alpha's header to its newest commit, p comes back; esc returns.
        key(&mut app, KeyCode::Enter);
        let title = |app: &App| match &app.view {
            View::Diff { title, .. } => title.clone(),
            _ => panic!("expected the commit page"),
        };
        assert!(title(&app).starts_with("beta · ") && title(&app).ends_with("beta two"));
        key(&mut app, KeyCode::Char('n'));
        assert!(title(&app).ends_with("alpha five"), "{}", title(&app));
        key(&mut app, KeyCode::Char('p'));
        assert!(title(&app).ends_with("beta two"), "{}", title(&app));
        key(&mut app, KeyCode::Esc);
        assert!(matches!(app.view, View::Commits));

        // The filter matches authors too; esc clears it, then goes back to the repo list.
        app.filter = "ana".into();
        assert_eq!(names(&app), ["[beta]", "beta six", "beta two"]);
        key(&mut app, KeyCode::Esc);
        assert!(app.filter.is_empty() && matches!(app.view, View::Commits));
        key(&mut app, KeyCode::Esc);
        assert!(matches!(app.view, View::List));
    }

    #[test]
    fn single_repo_mode_stays_on_the_details_page_and_esc_quits() {
        let dir = git::tests::TestDir::new();
        let path = dir.0.join("solo");
        git::git(&dir.0, &["init", "--quiet", "--initial-branch=main", path.to_str().unwrap()]).unwrap();
        std::fs::write(path.join("new.txt"), "hello\n").unwrap();
        let mut app = App::new(path.clone(), 0, false, false, Duration::ZERO, None);
        app.single = true;
        app.show_all = true;
        app.rescan(false, false);
        app.open_detail(0);
        settle(&mut app);
        assert_eq!(app.repos.len(), 1);
        let lines = screen(&mut app);
        assert!(lines.iter().any(|l| l.contains("close")), "{}", lines.join("\n"));
        let key = |app: &mut App, code: KeyCode| app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        // The board's way back leads to the details page, not a one-repo list.
        app.view = View::Commits;
        assert!(!key(&mut app, KeyCode::Esc));
        assert!(matches!(&app.view, View::Detail { path: p, .. } if *p == path));
        assert!(key(&mut app, KeyCode::Esc), "esc on the details page quits");
    }

    #[test]
    fn x_on_the_details_page_discards_the_highlighted_file_after_asking() {
        let dir = git::tests::TestDir::new();
        let path = dir.0.join("solo");
        git::git(&dir.0, &["init", "--quiet", "--initial-branch=main", path.to_str().unwrap()]).unwrap();
        std::fs::write(path.join("a.txt"), "original\n").unwrap();
        git::git(&path, &["add", "a.txt"]).unwrap();
        let c = ["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"];
        git::git(&path, &[&c[..], &["commit", "-qm", "base"]].concat()).unwrap();
        std::fs::write(path.join("a.txt"), "original   \n").unwrap();
        std::fs::write(path.join("b.txt"), "scratch\n").unwrap();
        let mut app = App::new(path.clone(), 0, false, false, Duration::ZERO, None);
        app.single = true;
        app.rescan(false, false);
        app.open_detail(0);
        settle(&mut app);
        let key = |app: &mut App, code: KeyCode| app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        // Nothing highlighted: x only explains itself.
        key(&mut app, KeyCode::Char('x'));
        assert!(app.modal.is_none() && app.notice.is_some());
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Char('x'));
        assert!(matches!(&app.modal, Some(Modal::Confirm { question, .. }) if question.contains("a.txt")));
        // n keeps the change.
        key(&mut app, KeyCode::Char('n'));
        assert!(app.modal.is_none());
        key(&mut app, KeyCode::Char('x'));
        key(&mut app, KeyCode::Char('y'));
        while !app.operating.is_empty() || app.repos.iter().any(|r| r.busy || r.checking) {
            app.handle(app.rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        assert_eq!(std::fs::read_to_string(path.join("a.txt")).unwrap(), "original\n");
        assert!(path.join("b.txt").exists(), "only the highlighted file is touched");
        // The highlight moves onto what is left, and the new file goes the same way.
        screen(&mut app);
        assert!(matches!(app.view, View::Detail { sel: Some(0), .. }));
        key(&mut app, KeyCode::Char('x'));
        key(&mut app, KeyCode::Enter);
        while !app.operating.is_empty() || app.repos.iter().any(|r| r.busy || r.checking) {
            app.handle(app.rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        assert!(!path.join("b.txt").exists());
    }

    fn listed(sessions: Vec<agents::Session>) -> Msg {
        Msg::Agents { claude: true, sessions, failed: None }
    }

    fn session(id: &str, state: agents::State, checkout: &Path, repo: &Path) -> agents::Session {
        agents::Session {
            agent: agents::Agent::Claude,
            id: id.into(),
            app: false,
            link: None,
            log: None,
            attach: None,
            name: format!("Task {id}"),
            state,
            waiting_for: None,
            cwd: checkout.to_path_buf(),
            places: vec![agents::Place { checkout: checkout.to_path_buf(), repo: repo.to_path_buf() }],
            active: Some(unix_now() - 7_300),
        }
    }

    #[test]
    fn sessions_show_on_their_repo_and_keep_the_highlight_where_it_was() {
        use agents::State::*;
        let dir = git::tests::TestDir::new();
        for name in ["clean", "dirty", "other"] {
            git::git(&dir.0, &["init", "--quiet", "--initial-branch=main", dir.0.join(name).to_str().unwrap()]).unwrap();
        }
        let (clean, dirty, wt) = (dir.0.join("clean"), dir.0.join("dirty"), dir.0.join("elsewhere"));
        std::fs::write(dirty.join("a.txt"), "a\n").unwrap();
        std::fs::write(dirty.join("b.txt"), "b\n").unwrap();
        let mut app = App::new(dir.0.clone(), 2, false, false, Duration::ZERO, None);
        app.root_display = "~/code".into();
        app.rescan(false, false);
        settle(&mut app);
        let row = |app: &mut App, name: &str| {
            screen(app).into_iter().find(|l| l.trim_start_matches([' ', '▌', '●']).starts_with(name)).unwrap_or_default()
        };
        assert!(!screen(&mut app).iter().any(|l| l.contains("AGENT")), "no column without sessions");
        assert!(row(&mut app, "clean").is_empty());

        app.handle(listed(vec![
            session("idle", Idle, &dirty, &dirty),
            session("busy", Working, &dirty, &dirty),
            session("asks", Waiting, &wt, &clean),
            session("gone", Working, Path::new("/nowhere"), Path::new("/nowhere")),
        ]));
        let shown = screen(&mut app);
        assert!(shown.iter().any(|l| l.contains("AGENT")), "{shown:#?}");
        assert!(shown[0].contains("◆ 1 needs you") && shown[0].contains("● 2 working"), "{}", shown[0]);
        assert!(app.window_title().starts_with("◆ 1 needs you · 1 pending"), "{}", app.window_title());
        assert!(row(&mut app, "dirty").contains("● Claude working +1"));
        // A clean repo is listed while an agent is at it, and a worktree is told apart from the checkout.
        assert!(row(&mut app, "clean").contains("◆ Claude needs you ⎇"));
        assert!(row(&mut app, "other").is_empty());

        let i = app.repo_idx(&dirty).unwrap();
        assert_eq!(app.repos[app.repo_idx(&clean).unwrap()].agents_mid_task().count(), 0, "the worktree's files are its own");
        app.open_detail(i);
        let shown = screen(&mut app).join("\n");
        assert!(shown.contains("Agent sessions (2)") && shown.contains("○ Claude idle 2h  Task idle"), "{shown}");
        let key = |app: &mut App, code: KeyCode| app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        // Past the two sessions and a.txt, to b.txt.
        for _ in 0..4 {
            key(&mut app, KeyCode::Down);
        }
        let highlighted = |app: &mut App| {
            let shown = screen(app);
            shown.iter().find(|l| l.contains('▌')).cloned().unwrap_or_default()
        };
        assert!(highlighted(&mut app).contains("b.txt"));
        app.handle(listed(vec![session("idle", Idle, &dirty, &dirty)]));
        assert!(highlighted(&mut app).contains("b.txt"), "a session that ended doesn't move the highlight to another file");
        // On a session, it follows that session, also behind another page.
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Up);
        assert!(highlighted(&mut app).contains("Task idle"));
        key(&mut app, KeyCode::Char('d'));
        app.handle(listed(vec![session("idle", Idle, &dirty, &dirty), session("busy", Working, &dirty, &dirty)]));
        key(&mut app, KeyCode::Esc);
        assert!(highlighted(&mut app).contains("Task idle"));
        // x is for files.
        key(&mut app, KeyCode::Char('x'));
        assert!(app.modal.is_none());
        // Without an answer there are no sessions, rather than old ones.
        app.handle(Msg::Agents { claude: true, sessions: vec![], failed: Some("too old".into()) });
        assert!(app.notice.as_deref().unwrap().contains("too old"));
        assert!(app.repos.iter().all(|r| r.agents.is_empty()));
    }

    #[test]
    fn the_sessions_page_lists_every_session_and_writes_to_the_selected_one() {
        use agents::{Agent, State::*};
        let dir = git::tests::TestDir::new();
        git::git(&dir.0, &["init", "--quiet", "--initial-branch=main", dir.0.join("shop").to_str().unwrap()]).unwrap();
        let shop = dir.0.join("shop");
        let mut app = App::new(dir.0.clone(), 2, false, false, Duration::ZERO, None);
        app.root_display = "~/code".into();
        app.rescan(false, false);
        settle(&mut app);
        let key = |app: &mut App, code: KeyCode| app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        key(&mut app, KeyCode::Tab);
        assert!(screen(&mut app).iter().any(|l| l.contains("No Claude, Codex or Antigravity sessions")));
        key(&mut app, KeyCode::Char('m'));
        key(&mut app, KeyCode::Enter);
        assert!(app.modal.is_none());

        // Two in the same repo, one in a worktree of it, and one that is in no repo at all.
        let mut codex = session("b", Working, &shop, &shop);
        codex.agent = Agent::Codex;
        let mut loose = session("d", Idle, Path::new("/somewhere"), Path::new("/somewhere"));
        loose.places.clear();
        let all = vec![session("a", Idle, &shop, &shop), codex, session("c", Waiting, &dir.0.join("fix"), &shop), loose];
        app.handle(listed(all.clone()));
        let shown = screen(&mut app);
        let at = |s: &[String], text: &str| s.iter().position(|l| l.contains(text)).unwrap_or_else(|| panic!("no {text} in {s:#?}"));
        assert!(at(&shown, "Needs you (1)") < at(&shown, "Task c  ⎇ fix") && at(&shown, "Task c") < at(&shown, "Working (1)"), "{shown:#?}");
        assert!(at(&shown, "Working (1)") < at(&shown, "Codex        Task b") && at(&shown, "Task b") < at(&shown, "Idle (2)"), "{shown:#?}");
        assert!(shown[at(&shown, "Task b")].contains("shop") && shown[at(&shown, "Task d")].contains("/somewhere"), "{shown:#?}");
        // The page starts on the one that needs you, and stays on it when it no longer does.
        app.load_exchange();
        assert_eq!(app.session_pos().unwrap().1.id, "c");
        let mut later = all.clone();
        later[2].state = Idle;
        app.handle(listed(later));
        assert_eq!(app.session_pos().unwrap().1.id, "c");
        app.handle(listed(all.clone()));

        // What was said shows for the selected session only.
        let said = |id: &str| Msg::Exchange { id: id.into(), exchange: agents::Exchange { asked: Some("Fix the cart".into()), replied: Some("Tests pass".into()) } };
        app.handle(said("a"));
        assert!(!screen(&mut app).iter().any(|l| l.contains("Fix the cart")));
        app.handle(said("c"));
        let shown = screen(&mut app);
        assert!(at(&shown, "You asked") < at(&shown, "Fix the cart") && at(&shown, "Latest from it") < at(&shown, "Tests pass"), "{shown:#?}");

        // → goes to the repo, and / finds a session by its agent.
        key(&mut app, KeyCode::Right);
        assert!(matches!(&app.view, View::Detail { path, .. } if *path == shop));
        app.view = View::Sessions;
        app.filter = "codex".into();
        assert_eq!(app.sessions().iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["b"]);
        key(&mut app, KeyCode::Esc);

        // A message: an empty one isn't sent, and letters are text, not keys.
        key(&mut app, KeyCode::Char('m'));
        key(&mut app, KeyCode::Enter);
        assert!(app.modal.is_some());
        for c in "quit æøå".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        let shown = screen(&mut app);
        assert!(shown.iter().any(|l| l.contains("quit æøå▏")) && shown.iter().any(|l| l.contains("waiting for your answer")), "{shown:#?}");
        assert!(matches!(&app.modal, Some(Modal::Message { to, .. }) if to.id == "c"));
        // It goes to the session it was written for, also when the list changes meanwhile.
        app.handle(listed(vec![all[1].clone()]));
        assert!(matches!(&app.modal, Some(Modal::Message { to, .. }) if to.id == "c"));
        key(&mut app, KeyCode::Esc);
        assert!(app.modal.is_none());
        app.handle(Msg::Sent { name: "Task c".into(), result: Err("it was closed".into()) });
        assert_eq!(app.notice.as_deref(), Some("Not sent to \"Task c\": it was closed"));
    }

    #[test]
    fn git_operations_warn_while_an_agent_is_mid_task() {
        use agents::State::*;
        let dir = git::tests::TestDir::new();
        let c = ["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"];
        let (up, path) = (dir.0.join("up"), dir.0.join("work/repo"));
        let commit = |msg: &str| git::git(&up, &[&c[..], &["commit", "-q", "--allow-empty", "-m", msg]].concat()).unwrap();
        git::git(&dir.0, &["init", "--quiet", "--initial-branch=main", up.to_str().unwrap()]).unwrap();
        commit("one");
        git::git(&dir.0, &["clone", "-q", up.to_str().unwrap(), path.to_str().unwrap()]).unwrap();
        commit("two");
        git::git(&path, &["fetch", "-q"]).unwrap();
        std::fs::write(path.join("new.txt"), "x\n").unwrap();
        let mut app = App::new(dir.0.join("work"), 2, false, true, Duration::ZERO, None);
        app.rescan(false, false);
        settle(&mut app);
        let key = |app: &mut App, code: KeyCode| app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
        let warned = |app: &mut App| screen(app).iter().any(|l| l.contains("in the middle of a task here (Task a)"));
        app.modal = Some(Modal::Confirm { path: path.clone(), title: "", question: "Push?".into(), action: Action::Push });
        app.handle(listed(vec![session("a", Waiting, &path, &path)]));
        assert!(!warned(&mut app), "a push leaves the files alone");
        app.modal = Some(Modal::Commit { path: path.clone(), message: "m".into(), push: false, generating: false, held_back: vec![], secret_tracked: vec![] });
        assert!(warned(&mut app));
        app.handle(listed(vec![session("a", Idle, &path, &path)]));
        assert!(!warned(&mut app), "it goes away when the agent is done");
        app.modal = None;

        // New changes wait for the agent before the AI gets them.
        app.handle(listed(vec![session("a", Working, &path, &path)]));
        app.repos[0].settling = Instant::now().checked_sub(Duration::from_secs(60));
        app.summarize_settled();
        assert!(app.repos[0].settling.is_some());
        assert!(screen(&mut app).iter().any(|l| l.contains("once the agent stops")));
        app.repos[0].settling = None;

        // A fast-forward asks first, and only then.
        key(&mut app, KeyCode::Char('u'));
        assert!(warned(&mut app) && app.operating.is_empty());
        key(&mut app, KeyCode::Char('n'));
        assert!(app.modal.is_none() && app.operating.is_empty());
        key(&mut app, KeyCode::Char('u'));
        key(&mut app, KeyCode::Char('y'));
        while !app.operating.is_empty() || app.repos.iter().any(|r| r.busy || r.checking) {
            app.handle(app.rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        assert!(matches!(&app.repos[0].status, Some(Ok(s)) if s.behind == 0), "{:?}", app.notice);
    }

    #[test]
    fn git_writes_in_a_busy_repo_wait_their_turn_and_other_repos_go_ahead() {
        let dir = git::tests::TestDir::new();
        for name in ["one", "two"] {
            git::git(&dir.0, &["init", "--quiet", "--initial-branch=main", dir.0.join(name).to_str().unwrap()]).unwrap();
        }
        let mut app = App::new(dir.0.clone(), 2, false, false, Duration::ZERO, None);
        app.rescan(false, false);
        settle(&mut app);
        let (one, two) = (dir.0.join("one"), dir.0.join("two"));
        let order = Arc::new(Mutex::new(Vec::new()));
        let log = |what: &'static str| {
            let order = order.clone();
            move |_: &Path| {
                order.lock().unwrap().push(what);
                Ok(what.to_string())
            }
        };
        // A pull that holds until the test lets it go.
        let (release, hold) = mpsc::channel::<()>();
        let first = log("pull");
        app.start_op(one.clone(), "pull", move |p| {
            hold.recv().unwrap();
            first(p)
        });
        app.start_op(one.clone(), "commit", log("commit"));
        app.start_op(one.clone(), "push", log("push"));
        assert_eq!(app.queued_count(), 2);
        // A temporary folder's path can be long enough to push the rest off the header.
        app.root_display = "~/code".into();
        assert!(app.notice.as_deref().unwrap().contains("push queued, it runs after 1 queued before it"), "{:?}", app.notice);
        assert!(screen(&mut app)[0].contains("2 Git operations queued"));
        // Another repo doesn't wait.
        app.start_op(two.clone(), "commit", log("other repo"));
        while order.lock().unwrap().is_empty() {
            app.handle(app.rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        release.send(()).unwrap();
        while !app.operating.is_empty() || app.queued_count() > 0 || app.repos.iter().any(|r| r.busy || r.checking) {
            app.handle(app.rx.recv_timeout(Duration::from_secs(5)).unwrap());
        }
        assert_eq!(*order.lock().unwrap(), ["other repo", "pull", "commit", "push"]);
    }
}
