//! The Claude Code sessions running on this machine, and which repo each one works in.
//!
//! `claude agents --json` lists them with their state; that is the interface Claude Code documents for scripts.
//! It only says where a session was started, though, and one started in a folder of projects moves between repos.
//! Claude's transcripts note the current folder on every line, so the end of the transcript says where it went.
//! Nothing else is read from a transcript, and nothing is written.

use crate::git;
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

/// In the order they want your attention.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum State {
    /// Stopped mid-task until you answer: a permission, a question.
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
    pub id: String,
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
    /// When its transcript was last written to.
    pub active: Option<i64>,
}

impl Session {
    /// In the middle of a task, so the files it works on may be half-done.
    pub fn mid_task(&self) -> bool {
        self.state != State::Idle
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

fn claude_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()).map_or_else(|| home().join(".claude"), PathBuf::from)
}

/// The folder Claude keeps a file in per running session; a change there means the list is worth reading again.
pub fn watch_dir() -> PathBuf {
    claude_dir().join("sessions")
}

pub fn list() -> Result<Vec<Session>, String> {
    let mut sessions = parse(&run(Duration::from_secs(10))?)?;
    let projects = claude_dir().join("projects");
    for s in &mut sessions {
        let transcript = transcript(&projects, &s.cwd, &s.id);
        s.active = transcript
            .as_ref()
            .and_then(|t| t.metadata().ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        s.places = places(&transcript.map(|t| recent_dirs(&t)).unwrap_or_default(), &s.cwd);
    }
    Ok(sessions)
}

fn run(timeout: Duration) -> Result<String, String> {
    let mut child = Command::new("claude")
        .args(["agents", "--json"])
        .current_dir(home())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut out = child.stdout.take().ok_or("no output")?;
    let reader = thread::spawn(move || {
        let mut s = String::new();
        out.read_to_string(&mut s).map(|_| s)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("claude agents didn't answer".into());
            }
            None => thread::sleep(Duration::from_millis(20)),
        }
    };
    if !status.success() {
        return Err("claude agents --json failed; a newer Claude Code may be needed".into());
    }
    reader.join().map_err(|_| "could not read the list".to_string())?.map_err(|e| e.to_string())
}

/// Reads the `claude agents --json` list. An entry without the basics is skipped, so a new kind can't hide the rest.
fn parse(json: &str) -> Result<Vec<Session>, String> {
    let all: Vec<Value> = serde_json::from_str(json).map_err(|e| format!("unexpected answer from claude agents: {e}"))?;
    Ok(all
        .iter()
        .filter_map(|v| {
            let text = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(String::from);
            // `status` is the live process, `state` how far a background task has come.
            let state = match (v["status"].as_str(), v["state"].as_str()) {
                (Some("waiting"), _) | (_, Some("blocked")) => State::Waiting,
                (Some("busy"), _) | (None, Some("working")) => State::Working,
                (Some(_), _) => State::Idle,
                (None, _) => return None,
            };
            let id = text("sessionId")?;
            Some(Session {
                attach: text("id"),
                name: text("name").unwrap_or_else(|| id.chars().take(8).collect()),
                id,
                state,
                waiting_for: text("waitingFor"),
                cwd: text("cwd")?.into(),
                places: Vec::new(),
                active: None,
            })
        })
        .collect())
}

/// A session's transcript: in the folder named after where it was started, or wherever else it was last written.
fn transcript(projects: &Path, cwd: &Path, id: &str) -> Option<PathBuf> {
    let file = format!("{id}.jsonl");
    let folder: String = cwd.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let usual = projects.join(folder).join(&file);
    if usual.is_file() {
        return Some(usual);
    }
    std::fs::read_dir(projects)
        .ok()?
        .filter_map(|e| {
            let p = e.ok()?.path().join(&file);
            let modified = p.metadata().ok()?.modified().ok()?;
            Some((modified, p))
        })
        .max()
        .map(|(_, p)| p)
}

/// The folders the session was in lately, the latest first. Transcripts run to 100 MB, so only the end is read.
fn recent_dirs(transcript: &Path) -> Vec<PathBuf> {
    const TAIL: u64 = 256 * 1024;
    let mut bytes = Vec::new();
    let read = std::fs::File::open(transcript).and_then(|mut f| {
        let start = f.metadata()?.len().saturating_sub(TAIL);
        f.seek(SeekFrom::Start(start))?;
        f.take(TAIL).read_to_end(&mut bytes)
    });
    let mut dirs: Vec<PathBuf> = Vec::new();
    if read.is_err() {
        return dirs;
    }
    // A line cut off at the start, or still being written at the end, doesn't parse and is skipped.
    for line in bytes.split(|&b| b == b'\n').rev() {
        if !line.windows(5).any(|w| w == b"\"cwd\"") {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else { continue };
        if let Some(d) = v["cwd"].as_str().map(PathBuf::from).filter(|d| !dirs.contains(d)) {
            dirs.push(d);
        }
    }
    dirs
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
    fn parses_interactive_and_background_sessions_and_skips_the_rest() {
        let json = r#"[
            {"pid":1,"cwd":"/a","kind":"interactive","startedAt":1,"sessionId":"aaaaaaaa-1","name":"Fix login","status":"busy"},
            {"pid":2,"cwd":"/b","kind":"interactive","startedAt":1,"sessionId":"bbbbbbbb-2","status":"waiting","waitingFor":"permission prompt"},
            {"pid":3,"cwd":"/c","kind":"interactive","startedAt":1,"sessionId":"cccccccc-3","name":"Old","status":"idle"},
            {"id":"d4","cwd":"/d","kind":"background","startedAt":1,"sessionId":"dddddddd-4","name":"Bg","state":"blocked"},
            {"id":"e5","cwd":"/e","kind":"background","startedAt":1,"sessionId":"eeeeeeee-5","name":"Done","state":"done"},
            {"kind":"something new"}
        ]"#;
        let s = parse(json).unwrap();
        let got: Vec<_> = s.iter().map(|s| (s.name.as_str(), s.state, s.attach.as_deref())).collect();
        assert_eq!(
            got,
            [
                ("Fix login", State::Working, None),
                ("bbbbbbbb", State::Waiting, None),
                ("Old", State::Idle, None),
                ("Bg", State::Waiting, Some("d4")),
            ]
        );
        assert_eq!(s[1].waiting_for.as_deref(), Some("permission prompt"));
        assert!(parse("Error: unknown option").is_err());
        assert!(parse("[]").unwrap().is_empty());
    }

    #[test]
    fn the_end_of_the_transcript_says_where_a_session_works() {
        let dir = TestDir::new();
        let root = dir.0.canonicalize().unwrap();
        for name in ["one", "two"] {
            git(&root, &["init", "--quiet", "--initial-branch=main", root.join(name).to_str().unwrap()]).unwrap();
        }
        std::fs::create_dir(root.join("two/src")).unwrap();
        let line = |d: &Path| format!("{{\"type\":\"user\",\"cwd\":{:?},\"message\":{{}}}}\n", d.to_str().unwrap());
        let file = root.join("t.jsonl");
        // Longer than what is read, with the folder it started in only at the far end, and a last line half written.
        let text = format!(
            "{}{{\"text\":\"{}\"}}\n{}{}{{\"cwd\":\"/half",
            line(&root.join("one")),
            "x".repeat(300 * 1024),
            line(&root.join("two/src")),
            line(&root),
        );
        std::fs::write(&file, text).unwrap();
        let recent = recent_dirs(&file);
        assert_eq!(recent, [root.clone(), root.join("two/src")]);
        let checkouts = |cwd: &Path| places(&recent, cwd).into_iter().map(|p| p.checkout).collect::<Vec<_>>();
        // Started outside any repo: the latest one it was in. Started in another repo: that one as well.
        assert_eq!(checkouts(&root), [root.join("two")]);
        assert_eq!(checkouts(&root.join("one")), [root.join("two"), root.join("one")]);
        assert_eq!(checkouts(&root.join("two")), [root.join("two")]);
        assert!(places(&[], &root.join("gone")).is_empty());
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

    #[test]
    fn finds_the_transcript_by_folder_name_or_by_looking() {
        let dir = TestDir::new();
        let usual = dir.0.join("-Users-me-my-app");
        let other = dir.0.join("-somewhere");
        std::fs::create_dir(&usual).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(usual.join("a.jsonl"), "").unwrap();
        std::fs::write(other.join("b.jsonl"), "").unwrap();
        let cwd = Path::new("/Users/me/my.app");
        assert_eq!(transcript(&dir.0, cwd, "a"), Some(usual.join("a.jsonl")));
        assert_eq!(transcript(&dir.0, cwd, "b"), Some(other.join("b.jsonl")));
        assert_eq!(transcript(&dir.0, cwd, "c"), None);
    }
}
