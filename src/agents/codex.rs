//! Codex's threads, from the files it keeps in `~/.codex`. Their format isn't documented (seen in 0.177), so
//! everything in them is optional and a line that looks different is skipped.
//!
//! - `thread-writer-locks/<id>.lock` is there while a Codex process has the thread open.
//! - `sessions/YYYY/MM/DD/rollout-<time>-<id>[_<part>].jsonl` is the conversation, a line per event. It records when
//!   a turn starts and ends, and each command with its folder. It says nothing while Codex waits for an approval.
//! - `session_index.jsonl` has the titles.

use super::{from_url, has, home, modified, place, run, state, tail, Agent, Place, Said, Session};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Reader {
    threads: HashMap<String, Thread>,
    /// The newest file of every thread, and when they were last looked up.
    files: HashMap<String, PathBuf>,
    looked: Option<Instant>,
}

/// What is known about an open thread, read again when its file grows.
struct Thread {
    file: PathBuf,
    len: u64,
    meta: Meta,
    turn_open: bool,
    place: Option<Place>,
}

#[derive(Clone, Default)]
struct Meta {
    cwd: PathBuf,
    app: bool,
    /// A subagent's thread; the one that started it stands for both.
    hidden: bool,
}

fn codex_dir() -> PathBuf {
    std::env::var_os("CODEX_HOME").filter(|d| !d.is_empty()).map_or_else(|| home().join(".codex"), PathBuf::from)
}

impl Reader {
    pub fn list(&mut self, now: i64) -> Vec<Session> {
        self.list_in(&codex_dir(), now)
    }

    fn list_in(&mut self, dir: &Path, now: i64) -> Vec<Session> {
        let open = open_threads(&dir.join("thread-writer-locks"));
        self.threads.retain(|id, _| open.contains(id));
        if open.is_empty() {
            return Vec::new();
        }
        // A long thread goes on in a new file now and then.
        if open.iter().any(|id| !self.files.contains_key(id)) || self.looked.is_none_or(|t| t.elapsed() > Duration::from_secs(30)) {
            self.files = rollouts(&dir.join("sessions"));
            self.looked = Some(Instant::now());
        }
        let titles = titles(&dir.join("session_index.jsonl"));
        let mut out = Vec::new();
        for id in open {
            let Some(file) = self.files.get(&id) else { continue };
            let Ok(len) = file.metadata().map(|m| m.len()) else { continue };
            let known = self.threads.get(&id);
            if known.is_none_or(|t| t.len != len || t.file != *file) {
                let meta = known.map_or_else(|| meta(file), |t| t.meta.clone());
                let (turn_open, place) = read(file, &meta.cwd, known.and_then(|t| t.place.clone()));
                self.threads.insert(id.clone(), Thread { file: file.clone(), len, meta, turn_open, place });
            }
            let t = &self.threads[&id];
            if t.meta.hidden {
                continue;
            }
            let active = modified(file);
            let started = place(&t.meta.cwd);
            let mut places: Vec<Place> = t.place.iter().cloned().collect();
            if let Some(s) = started.filter(|s| places.iter().all(|p| p.repo != s.repo)) {
                places.push(s);
            }
            out.push(Session {
                agent: Agent::Codex,
                app: t.meta.app,
                link: t.meta.app.then(|| format!("codex://threads/{id}")),
                log: Some(file.clone()),
                attach: None,
                name: titles.get(&id).cloned().unwrap_or_else(|| format!("untitled {}", &id[..id.len().min(8)])),
                state: state(t.turn_open, active, now),
                waiting_for: None,
                cwd: t.meta.cwd.clone(),
                places,
                active,
                id,
            });
        }
        out
    }
}

/// Queues a message on the thread; the process that has it open picks it up.
pub fn send(s: &Session, text: &str) -> Result<(), String> {
    let mut cmd = Command::new("codex");
    cmd.args(["queue", "--thread", &s.id, &format!("--message={text}")]).current_dir(home());
    // In a terminal it may just have been closed. The app's threads are left to the app.
    if !s.app {
        cmd.arg("--resume");
    }
    run(cmd, "", Duration::from_secs(30)).map(|_| ())
}

/// What a line of the conversation says, if it is you or Codex talking.
pub fn said(line: &[u8]) -> Option<Said> {
    let head = &line[..line.len().min(400)];
    if !has(head, "\"UserMessage\"") && !has(head, "\"AgentMessage\"") {
        return None;
    }
    let v: Value = serde_json::from_slice(line).ok()?;
    let item = &v["payload"]["item"];
    let text = item["content"].as_array()?.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
    // Editors put what is open in front of what you wrote.
    let text = text.rsplit_once("## My request for Codex:").map_or(text.as_str(), |(_, t)| t).trim();
    match item["type"].as_str()? {
        _ if text.is_empty() => None,
        "UserMessage" => Some(Said::You(text.into())),
        "AgentMessage" => Some(Said::Agent(text.into())),
        _ => None,
    }
}

fn open_threads(locks: &Path) -> Vec<String> {
    let names = std::fs::read_dir(locks).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned());
    names.filter(|n| !n.starts_with('.')).filter_map(|n| n.strip_suffix(".lock").map(String::from)).collect()
}

/// The newest file of each thread. The names start with the time, but a thread's parts all carry its own start, so
/// the modification time decides.
fn rollouts(sessions: &Path) -> HashMap<String, PathBuf> {
    let mut out: HashMap<String, (Option<i64>, PathBuf)> = HashMap::new();
    let mut dirs = vec![(sessions.to_path_buf(), 0)];
    while let Some((dir, depth)) = dirs.pop() {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if depth < 3 {
                dirs.push((p, depth + 1));
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            // rollout-2026-12-14T09-14-33-<36 characters of id>[_<part>].jsonl
            let Some(id) = name.strip_prefix("rollout-").filter(|n| n.ends_with(".jsonl")).and_then(|n| n.get(20..56)) else { continue };
            let at = modified(&p);
            if out.get(id).is_none_or(|(t, _)| at >= *t) {
                out.insert(id.to_string(), (at, p));
            }
        }
    }
    out.into_iter().map(|(id, (_, p))| (id, p)).collect()
}

/// Titles by thread; a later line is a rename.
fn titles(index: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(index)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| {
            let name = v["thread_name"].as_str()?.split_whitespace().collect::<Vec<_>>().join(" ");
            Some((v["id"].as_str()?.to_string(), name))
        })
        .filter(|(_, name)| !name.is_empty())
        .collect()
}

/// The first line of the file says where and in what the thread was started.
fn meta(file: &Path) -> Meta {
    let mut line = Vec::new();
    let read = std::fs::File::open(file).and_then(|f| BufReader::new(f.take(4 << 20)).read_until(b'\n', &mut line));
    let Some(v) = read.ok().and_then(|_| serde_json::from_slice::<Value>(&line).ok()) else { return Meta::default() };
    let p = &v["payload"];
    Meta {
        cwd: from_url(p["cwd"].as_str().unwrap_or_default()),
        app: p["originator"].as_str().is_some_and(|o| o.to_lowercase().contains("desktop")),
        hidden: p["parent_thread_id"].is_string() || !p["source"]["subagent"].is_null(),
    }
}

/// Whether a turn is going on, and the repo the latest command was about. Lines can be large (screenshots), so when
/// the end of the file doesn't name a repo and none was known before, a bigger part is read once.
fn read(file: &Path, cwd: &Path, before: Option<Place>) -> (bool, Option<Place>) {
    let (turn_open, place) = scan(&tail(file, 1 << 20), cwd);
    let place = place.or(before).or_else(|| scan(&tail(file, 16 << 20), cwd).1);
    (turn_open, place)
}

fn scan(bytes: &[u8], cwd: &Path) -> (bool, Option<Place>) {
    let (mut turn, mut place) = (None, None);
    let mut seen = HashSet::new();
    for line in bytes.split(|&b| b == b'\n').rev() {
        // The kind of line is near its start; what follows can be megabytes.
        let head = &line[..line.len().min(400)];
        let (event, command) = (has(head, "\"task_") || has(head, "\"turn_aborted\""), has(head, "\"CommandExecution\""));
        if !(turn.is_none() && event || place.is_none() && command) {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else { continue };
        let p = &v["payload"];
        match p["type"].as_str() {
            Some("task_started") => turn = turn.or(Some(true)),
            Some("task_complete" | "turn_aborted") => turn = turn.or(Some(false)),
            Some("item_completed") if place.is_none() => place = command_place(&p["item"], cwd, &mut seen),
            _ => {}
        }
        if turn.is_some() && place.is_some() {
            break;
        }
    }
    // Hardly anything follows the end of a turn, so without either the start of this one is further back.
    (turn.unwrap_or(!bytes.is_empty()), place)
}

/// The repo a command ran in or, from a folder of projects, the first one it names: `cd api && …`, `git -C api`,
/// `cat api/README.md`. `seen` has what was already looked at and is in no repo.
fn command_place(item: &Value, cwd: &Path, seen: &mut HashSet<PathBuf>) -> Option<Place> {
    let dir = item["cwd"].as_str().map_or_else(|| cwd.to_path_buf(), from_url);
    let mut find = |p: PathBuf| if seen.insert(p.clone()) { place(&p).filter(|p| !tooling(&p.repo)) } else { None };
    if let Some(p) = find(dir.clone()) {
        return Some(p);
    }
    let command: Vec<&str> = match &item["command"] {
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        v => v.as_str().into_iter().collect(),
    };
    let command = command.join(" ");
    let mut before = "";
    for word in command.split(|c: char| !(c.is_alphanumeric() || "_.~/@+-".contains(c))).filter(|w| !w.is_empty()) {
        if word.contains('/') || ["cd", "-C"].contains(&before) {
            let path = match word.strip_prefix("~/") {
                Some(rest) => home().join(rest),
                None => dir.join(word),
            };
            if let Some(p) = find(path) {
                return Some(p);
            }
        }
        before = word;
    }
    None
}

/// Repos that commands pass through without working on them: Codex's own memories, nvm, Homebrew.
fn tooling(repo: &Path) -> bool {
    ["/opt", "/usr"].iter().any(|d| repo.starts_with(d))
        || repo.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
}

#[cfg(test)]
mod tests {
    use super::super::State;
    use super::*;
    use crate::git::{git, tests::TestDir};

    const ID: &str = "01a26c10-0c5f-7a52-a715-9c70f67bab27";

    fn event(kind: &str) -> String {
        format!("{{\"timestamp\":\"t\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"{kind}\"}}}}\n")
    }

    fn command(cwd: &Path, cmd: &str) -> String {
        let item = serde_json::json!({"type": "CommandExecution", "cwd": format!("file://{}", cwd.display()).replace(' ', "%20"), "command": ["/bin/zsh", "-lc", cmd]});
        format!("{{\"timestamp\":\"t\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"item_completed\",\"item\":{item}}}}}\n")
    }

    #[test]
    fn reads_open_threads_and_the_repo_their_commands_are_about() {
        let dir = TestDir::new();
        let root = dir.0.canonicalize().unwrap();
        let (code, codex) = (root.join("my code"), root.join("codex"));
        for name in ["api", "web", ".tools"] {
            git(&root, &["init", "--quiet", "--initial-branch=main", code.join(name).to_str().unwrap()]).unwrap();
        }
        let day = codex.join("sessions/2026/12/14");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::create_dir(codex.join("thread-writer-locks")).unwrap();
        let file = day.join(format!("rollout-2026-12-14T09-14-33-{ID}.jsonl"));
        let meta = serde_json::json!({"type": "session_meta", "payload": {"cwd": code, "originator": "Codex Desktop", "source": "vscode"}});
        let write = |rest: &str| std::fs::write(&file, format!("{meta}\n{rest}")).unwrap();
        write(&(event("task_started") + &command(&code, "cd api && ls") + &command(&code, "ls .tools/bin; echo web")));
        let mut reader = Reader::default();
        let now = crate::unix_now();
        assert!(reader.list_in(&codex, now).is_empty(), "nothing has it open");

        std::fs::write(codex.join("thread-writer-locks/.coordination.lock"), "").unwrap();
        std::fs::write(codex.join(format!("thread-writer-locks/{ID}.lock")), "").unwrap();
        let s = reader.list_in(&codex, now);
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].state, s[0].app, s[0].name.as_str()), (State::Working, true, "untitled 01a26c10"));
        assert_eq!(s[0].places.iter().map(|p| p.checkout.clone()).collect::<Vec<_>>(), [code.join("api")]);
        // Killed in the middle of a turn: nothing more is written.
        assert_eq!(reader.list_in(&codex, now + 3_600)[0].state, State::Idle);

        std::fs::write(codex.join("session_index.jsonl"), format!("{{\"id\":\"{ID}\",\"thread_name\":\"Old\"}}\n{{\"id\":\"{ID}\",\"thread_name\":\"New\\nname\"}}\n")).unwrap();
        write(&(event("task_started") + &command(&code, "git -C web status") + &event("task_complete")));
        let s = reader.list_in(&codex, now);
        assert_eq!((s[0].state, s[0].name.as_str()), (State::Idle, "New name"));
        assert_eq!(s[0].places[0].checkout, code.join("web"));
        assert_eq!(s[0].link.as_deref(), Some(format!("codex://threads/{ID}").as_str()));
        let talk = |who: &str, text: &str| format!("{{\"payload\":{{\"type\":\"item_completed\",\"item\":{{\"type\":\"{who}\",\"content\":[{{\"text\":\"{text}\"}}]}}}}}}\n");
        write(&(talk("UserMessage", "# Context\\n## My request for Codex:\\nFix it") + &talk("AgentMessage", "On it")));
        let e = reader.list_in(&codex, now)[0].exchange();
        assert_eq!((e.asked.as_deref(), e.replied.as_deref()), (Some("Fix it"), Some("On it")));
        // What it was about stays known when the end of the file no longer says.
        write(&(event("task_complete") + &event("task_started")));
        let s = reader.list_in(&codex, now);
        assert_eq!((s[0].state, s[0].places[0].checkout.clone()), (State::Working, code.join("web")));
    }

    #[test]
    fn a_subagent_thread_is_left_out() {
        let dir = TestDir::new();
        let f = dir.0.join("a.jsonl");
        std::fs::write(&f, "{\"payload\":{\"cwd\":\"/a\",\"originator\":\"codex-tui\",\"source\":{\"subagent\":\"review\"}}}\n").unwrap();
        assert!(meta(&f).hidden && !meta(&f).app);
        std::fs::write(&f, "{\"payload\":{\"cwd\":\"/a\",\"source\":\"cli\"}}\n").unwrap();
        assert!(!meta(&f).hidden);
    }
}
