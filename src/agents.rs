//! The coding agents' sessions on this machine, and which repo each one works in.
//!
//! Every agent keeps these differently, so each has its own reader. They only read what the agent already wrote,
//! and from a conversation only which folders it worked in and, for the session you look at, what was last said.

pub mod antigravity;
pub mod claude;
pub mod codex;

use crate::git;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Agent {
    Claude,
    Codex,
    Antigravity,
}

impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "Claude",
            Agent::Codex => "Codex",
            Agent::Antigravity => "Antigravity",
        }
    }
}

/// In the order they want your attention.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum State {
    /// Stopped mid-task until you answer: a permission, a question. Only Claude says so.
    Waiting,
    Working,
    Idle,
}

/// A git checkout a session works in.
#[derive(Clone, PartialEq, Debug)]
pub struct Place {
    pub checkout: PathBuf,
    /// The repo the checkout belongs to: itself, or the main repo of a linked worktree.
    pub repo: PathBuf,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Session {
    pub agent: Agent,
    pub id: String,
    /// It runs in the agent's desktop app rather than in a terminal.
    pub app: bool,
    /// Opens this very session in its app.
    pub link: Option<String>,
    /// The file with its conversation, if that can be read.
    pub log: Option<PathBuf>,
    /// What `claude attach` takes; only background sessions have one.
    pub attach: Option<String>,
    pub name: String,
    pub state: State,
    /// What it waits for, in Claude's words (`permission prompt`).
    pub waiting_for: Option<String>,
    /// The folder it was started in.
    pub cwd: PathBuf,
    /// Where it works now, then the repo it was started in if that is another one.
    pub places: Vec<Place>,
    /// When something last happened in it.
    pub active: Option<i64>,
}

impl Session {
    /// In the middle of a task, so the files it works on may be half-done.
    pub fn mid_task(&self) -> bool {
        self.state != State::Idle
    }

    /// How to go on with it. A session that is open somewhere can't be open in a second place, so from a terminal
    /// that is a copy with the conversation so far, unless the agent has a way to show the session itself.
    pub fn open(&self) -> Open {
        let cmd = |args: &[&str]| args.iter().map(|a| a.to_string()).collect();
        let copied = || format!("Opened a copy of \"{}\" in a new window; the original is still open where it was", self.name);
        if let Some(url) = &self.link {
            return Open::Link(url.clone(), format!("Opened \"{}\" in its app", self.name));
        }
        match (self.agent, &self.attach) {
            (Agent::Claude, Some(id)) => {
                Open::Window(cmd(&["claude", "attach", id]), format!("Attached to \"{}\" in a new window", self.name))
            }
            (Agent::Claude, None) => Open::Window(cmd(&["claude", "--resume", &self.id, "--fork-session"]), copied()),
            (Agent::Codex, _) => Open::Window(cmd(&["codex", "fork", &self.id]), copied()),
            (Agent::Antigravity, _) if self.app => {
                Open::Antigravity(format!("Antigravity can't be told which conversation to show; look for \"{}\"", self.name))
            }
            // Its command line has no copies, so one that is busy is left to the terminal it is in.
            (Agent::Antigravity, _) if self.mid_task() => Open::No(format!("\"{}\" is working in another terminal", self.name)),
            (Agent::Antigravity, _) => {
                Open::Window(cmd(&["agy", "--conversation", &self.id]), format!("Opened \"{}\" in a new window", self.name))
            }
        }
    }

    /// Whether a message can be sent to it from here. Antigravity's app takes none.
    pub fn takes_messages(&self) -> bool {
        !(self.agent == Agent::Antigravity && self.app)
    }

    /// What to know before sending it a message.
    pub fn message_note(&self) -> &'static str {
        match self.agent {
            Agent::Claude if self.state == State::Waiting => {
                "It's waiting for your answer in the session itself. A message can't give that, and is read afterwards."
            }
            Agent::Claude => "It sees this as a message from gitglance, so it can carry on but takes no approvals from it.",
            Agent::Codex => "It's read when the current turn is done, or right away when the thread is idle.",
            Agent::Antigravity if self.app => {
                "Antigravity's app takes no messages from outside. Enter copies the text and shows the app, so you can paste it."
            }
            Agent::Antigravity => "It runs in the background, and whatever needs your approval is refused.",
        }
    }

    /// Sends it a message; answers with the line for the notice. Takes seconds, so not for the UI thread.
    pub fn send(&self, text: &str) -> Result<String, String> {
        match self.agent {
            Agent::Claude => claude::send(&self.name, text)?,
            Agent::Codex => codex::send(self, text)?,
            Agent::Antigravity => antigravity::send(self, text)?,
        }
        Ok(format!("Sent to {}: \"{}\"", self.agent.name(), self.name))
    }

    /// The latest of the conversation, as far as the agent keeps it readable. Reads a file, so not for the UI thread.
    pub fn exchange(&self) -> Exchange {
        let Some(log) = &self.log else { return Exchange::default() };
        let line = match self.agent {
            Agent::Claude => claude::said,
            Agent::Codex => codex::said,
            Agent::Antigravity => return Exchange::default(),
        };
        // Usually near the end, but a long task can push what you asked far back.
        let near = exchange(&tail(log, 1 << 20), line);
        if near.asked.is_some() { near } else { exchange(&tail(log, 16 << 20), line) }
    }
}

/// What you last asked an agent, and the latest it said since.
#[derive(Default, Clone, PartialEq, Debug)]
pub struct Exchange {
    pub asked: Option<String>,
    pub replied: Option<String>,
}

/// Something said in a conversation.
#[derive(PartialEq, Debug)]
pub enum Said {
    You(String),
    Agent(String),
}

fn exchange(bytes: &[u8], said: fn(&[u8]) -> Option<Said>) -> Exchange {
    let mut e = Exchange::default();
    for line in bytes.split(|&b| b == b'\n').rev() {
        match said(line) {
            Some(Said::You(t)) => {
                e.asked = Some(t);
                break;
            }
            Some(Said::Agent(t)) if e.replied.is_none() => e.replied = Some(t),
            _ => {}
        }
    }
    e
}

fn has(line: &[u8], what: &str) -> bool {
    line.windows(what.len()).any(|w| w == what.as_bytes())
}

/// Runs a command to its end, or kills it after `timeout`. Answers with what it printed, or why it failed.
fn run(mut cmd: Command, input: &str, timeout: Duration) -> Result<String, String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("{name} is not on your PATH"),
        _ => e.to_string(),
    })?;
    let read = |mut from: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut b = Vec::new();
            let _ = from.read_to_end(&mut b);
            String::from_utf8_lossy(&b).into_owned()
        })
    };
    let out = child.stdout.take().map(|o| read(Box::new(o)));
    let err = child.stderr.take().map(|o| read(Box::new(o)));
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let started = Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{name} didn't answer"));
            }
            None => thread::sleep(Duration::from_millis(20)),
        }
    };
    let text = |t: Option<thread::JoinHandle<String>>| t.and_then(|t| t.join().ok()).unwrap_or_default();
    let (out, err) = (text(out), text(err));
    if status.success() {
        return Ok(out);
    }
    let why = err.lines().chain(out.lines()).map(str::trim).find(|l| !l.is_empty()).unwrap_or("it gave no reason");
    Err(why.trim_start_matches("Error: ").to_string())
}

/// What opening a session takes, and the notice for when that worked.
#[derive(PartialEq, Debug)]
pub enum Open {
    /// A command to run in a new terminal window, in the folder the session was started in.
    Window(Vec<String>, String),
    /// A link its desktop app handles.
    Link(String, String),
    /// Bring the Antigravity app to the front.
    Antigravity(String),
    No(String),
}

/// The agents whose sessions are read from files. They are asked often, so each keeps what hasn't changed.
#[derive(Default)]
pub struct Local {
    codex: codex::Reader,
    antigravity: antigravity::Reader,
}

impl Local {
    /// The sessions, and what went wrong reading them if anything did.
    pub fn list(&mut self) -> (Vec<Session>, Option<String>) {
        let mut all = self.codex.list(crate::unix_now());
        let (more, failed) = self.antigravity.list(crate::unix_now());
        all.extend(more);
        (all, failed)
    }
}

/// How long a task can be silent before it counts as over. An agent that was killed never says that it stopped.
const SILENT: i64 = 30 * 60;

fn state(open: bool, active: Option<i64>, now: i64) -> State {
    if open && active.is_some_and(|t| now - t < SILENT) { State::Working } else { State::Idle }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn modified(p: &Path) -> Option<i64> {
    p.metadata().ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs() as i64)
}

/// The last `max` bytes of a file, or nothing if it can't be read. Conversations run to hundreds of MB.
fn tail(p: &Path, max: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = std::fs::File::open(p).and_then(|mut f| {
        let start = f.metadata()?.len().saturating_sub(max);
        f.seek(SeekFrom::Start(start))?;
        f.take(max).read_to_end(&mut bytes)
    });
    bytes
}

/// The path in a `file://` URL, or a path as it is.
fn from_url(s: &str) -> PathBuf {
    let Some(rest) = s.strip_prefix("file://") else { return s.into() };
    let (b, mut out, mut i) = (rest.as_bytes(), Vec::with_capacity(rest.len()), 0);
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| rest.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())).flatten();
        out.push(hex.unwrap_or(b[i]));
        i += if hex.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned().into()
}

fn place(dir: &Path) -> Option<Place> {
    let dir = dir.canonicalize().ok()?;
    let checkout = dir.ancestors().find(|p| p.join(".git").exists())?.to_path_buf();
    // A linked worktree's shared git folder is the main repo's `.git`.
    let main = git::linked_git_dirs(&checkout).pop().filter(|c| c.ends_with(".git")).and_then(|c| c.parent().map(Path::to_path_buf));
    Some(Place { repo: main.unwrap_or_else(|| checkout.clone()), checkout })
}

/// The latest folder that is in a repo says where a session works. The repo it was started in counts too, since a
/// session that only looks something up elsewhere is still at work there.
fn places(recent: &[PathBuf], cwd: &Path) -> Vec<Place> {
    let started = place(cwd);
    let mut out: Vec<Place> = recent.iter().find_map(|d| place(d)).into_iter().collect();
    if let Some(s) = started.filter(|s| out.iter().all(|p| p.repo != s.repo)) {
        out.push(s);
    }
    out
}

/// Which of the listed repos a place belongs to, and whether the session works in that very checkout rather than in
/// a worktree of it. A checkout that isn't listed (a submodule, a repo too deep to list) counts for the one around it.
pub fn owner<'a>(repos: impl Iterator<Item = &'a Path> + Clone, place: &Place) -> Option<(&'a Path, bool)> {
    if let Some(r) = repos.clone().find(|r| *r == place.checkout) {
        return Some((r, true));
    }
    repos
        .clone()
        .find(|r| *r == place.repo)
        .or_else(|| repos.filter(|r| place.checkout.starts_with(r)).max_by_key(|r| r.as_os_str().len()))
        .map(|r| (r, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{git, tests::TestDir};

    #[test]
    fn opening_a_session_never_puts_it_in_two_places() {
        let s = |agent, app, attach: Option<&str>, state| Session {
            agent,
            id: "id".into(),
            app,
            link: (app && agent != Agent::Antigravity).then(|| "link".into()),
            log: None,
            attach: attach.map(String::from),
            name: "N".into(),
            state,
            waiting_for: None,
            cwd: "/".into(),
            places: vec![],
            active: None,
        };
        let cmd = |s: Session| match s.open() {
            Open::Window(cmd, _) => cmd.join(" "),
            Open::Link(url, _) => url,
            Open::Antigravity(_) => "app".into(),
            Open::No(_) => "no".into(),
        };
        use State::*;
        assert_eq!(cmd(s(Agent::Claude, false, None, Working)), "claude --resume id --fork-session");
        assert_eq!(cmd(s(Agent::Claude, false, Some("a1"), Working)), "claude attach a1");
        assert_eq!(cmd(s(Agent::Codex, true, None, Working)), "link");
        assert_eq!(cmd(s(Agent::Claude, true, None, Working)), "link");
        assert_eq!(cmd(s(Agent::Codex, false, None, Working)), "codex fork id");
        assert_eq!(cmd(s(Agent::Antigravity, true, None, Working)), "app");
        assert_eq!(cmd(s(Agent::Antigravity, false, None, Working)), "no");
        assert_eq!(cmd(s(Agent::Antigravity, false, None, Idle)), "agy --conversation id");
    }

    #[test]
    fn a_session_in_a_worktree_belongs_to_its_repo_but_not_to_that_checkout() {
        let dir = TestDir::new();
        let root = dir.0.canonicalize().unwrap();
        let main = root.join("main");
        git(&root, &["init", "--quiet", "--initial-branch=main", main.to_str().unwrap()]).unwrap();
        let c = ["-c", "user.name=T", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"];
        git(&main, &[&c[..], &["commit", "-q", "--allow-empty", "-m", "x"]].concat()).unwrap();
        let wt = root.join("elsewhere");
        git(&main, &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()]).unwrap();
        // It was started in the main checkout and moved to the worktree: it is no longer at work in the first.
        let p = places(std::slice::from_ref(&wt), &main);
        assert_eq!(p, [Place { checkout: wt.clone(), repo: main.clone() }]);
        assert_eq!(owner([main.as_path()].into_iter(), &p[0]), Some((main.as_path(), false)));
        assert_eq!(owner([main.as_path(), wt.as_path()].into_iter(), &p[0]), Some((wt.as_path(), true)));
        assert_eq!(owner([Path::new("/other")].into_iter(), &p[0]), None);
    }
}
