//! Antigravity's conversations, from the summaries it keeps in a SQLite database: one for the app and one for its
//! command line (`agy`). The format isn't documented (seen in 2.41).
//!
//! The `sqlite3` command reads them, which macOS has and most Linux systems do, rather than building SQLite into
//! gitglance. Antigravity doesn't record there that it waits for you, nor which conversations are open, so the ones
//! from the last day are shown.

use super::{from_url, home, place, state, Agent, Place, Session};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

const RECENT: i64 = 24 * 3_600;

#[derive(Default)]
pub struct Reader {
    app: Database,
    cli: Database,
}

#[derive(Default)]
struct Database {
    /// The size and time of the database and its log when the rows were read.
    stamp: Option<Stamp>,
    rows: Vec<Row>,
}

type Stamp = [Option<(u64, SystemTime)>; 2];

struct Row {
    id: String,
    title: String,
    busy: bool,
    active: i64,
    workspaces: Vec<PathBuf>,
    places: Vec<Place>,
}

impl Reader {
    pub fn list(&mut self, now: i64) -> (Vec<Session>, Option<String>) {
        let dir = home().join(".gemini");
        let mut failed = None;
        let mut out = Vec::new();
        for (db, name, app) in [(&mut self.app, "antigravity", true), (&mut self.cli, "antigravity-cli", false)] {
            if let Err(e) = db.refresh(&dir.join(name).join("conversation_summaries.db")) {
                failed = Some(e);
            }
            out.extend(db.sessions(app, now));
        }
        (out, failed)
    }
}

impl Database {
    fn refresh(&mut self, file: &Path) -> Result<(), String> {
        let wal = PathBuf::from(format!("{}-wal", file.display()));
        let stamp = [file, &wal].map(|p| p.metadata().ok().and_then(|m| Some((m.len(), m.modified().ok()?))));
        if stamp[0].is_none() {
            *self = Database::default();
            return Ok(());
        }
        if self.stamp == Some(stamp) {
            return Ok(());
        }
        // Without its log nobody has the database open, and SQLite can't open it read-only unless told it won't change.
        let name = if stamp[1].is_some() {
            file.display().to_string()
        } else {
            format!("file:{}?immutable=1", file.display().to_string().replace('%', "%25").replace('?', "%3f").replace('#', "%23"))
        };
        match query(&name) {
            Ok(json) => self.rows = parse(&json)?,
            // Antigravity is writing to it: what was read before counts until the next try.
            Err(e) if e.contains("locked") => return Ok(()),
            Err(e) => return Err(e),
        }
        self.stamp = Some(stamp);
        Ok(())
    }

    fn sessions(&self, app: bool, now: i64) -> impl Iterator<Item = Session> + '_ {
        self.rows.iter().filter(move |r| now - r.active < RECENT).map(move |r| Session {
            agent: Agent::Antigravity,
            id: r.id.clone(),
            app,
            link: None,
            log: None,
            attach: None,
            name: r.title.clone(),
            state: state(r.busy, Some(r.active), now),
            waiting_for: None,
            cwd: r.workspaces.first().cloned().unwrap_or_default(),
            places: r.places.clone(),
            active: Some(r.active),
        })
    }
}

/// Runs the message as the conversation's next turn. That can take long, so only a start that fails is waited for.
pub fn send(s: &Session, text: &str) -> Result<(), String> {
    if s.mid_task() {
        return Err("it's busy, and agy takes no messages until it is done".into());
    }
    let mut cmd = Command::new("agy");
    cmd.args(["--conversation", &s.id, "--print", text]).current_dir(&s.cwd);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        // Its own process group, so it outlives gitglance.
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| format!("could not run agy: {e}"))?;
    for _ in 0..20 {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) => return Err("agy stopped right away; try it in a terminal".into()),
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Conversations that others started (subagents) are left out; `not_fully_idle` says theirs still run.
const QUERY: &str = "select conversation_id id, title, workspace_uris workspaces,
    status not in ('CASCADE_RUN_STATUS_IDLE', 'CASCADE_RUN_STATUS_UNSPECIFIED', '') or not_fully_idle busy,
    cast(strftime('%s', last_modified_time) as integer) active
    from conversation_summaries
    where parent_conversation_id = '' and not killed and last_modified_time > datetime('now', '-1 day')";

fn query(db: &str) -> Result<String, String> {
    let out = Command::new("sqlite3")
        .args(["-batch", "-readonly", "-json", "-cmd", ".timeout 1000", db, QUERY])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "install sqlite3 to see them".to_string(),
            _ => e.to_string(),
        })?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("sqlite3 failed").to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse(json: &str) -> Result<Vec<Row>, String> {
    // No rows at all is an empty answer, not an empty list.
    if json.trim().is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<Value> = serde_json::from_str(json).map_err(|e| format!("unexpected answer from sqlite3: {e}"))?;
    Ok(rows
        .iter()
        .filter_map(|v| {
            let title = v["title"].as_str().unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
            let workspaces: Vec<String> = serde_json::from_str(v["workspaces"].as_str()?).unwrap_or_default();
            let workspaces: Vec<PathBuf> = workspaces.iter().map(|w| from_url(w)).collect();
            Some(Row {
                id: v["id"].as_str()?.to_string(),
                title: if title.is_empty() { "untitled".into() } else { title },
                busy: v["busy"].as_i64()? != 0,
                active: v["active"].as_i64()?,
                // A workspace can have several repos, and which of them it works on isn't recorded.
                places: workspaces.iter().filter_map(|w| place(w)).collect(),
                workspaces,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::super::State;
    use super::*;
    use crate::git::{git, tests::TestDir};

    fn sql(db: &Path, sql: &str) {
        assert!(Command::new("sqlite3").arg(db).arg(sql).stdout(Stdio::null()).status().unwrap().success());
    }

    #[test]
    fn reads_recent_conversations_and_their_repos() {
        if Command::new("sqlite3").arg("-version").output().is_err() {
            return;
        }
        let dir = TestDir::new();
        let root = dir.0.canonicalize().unwrap();
        for name in ["my site", "app"] {
            git(&root, &["init", "--quiet", "--initial-branch=main", root.join(name).to_str().unwrap()]).unwrap();
        }
        let db = root.join("100%.db");
        let url = |name: &str| format!("file://{}", root.join(name).display()).replace(' ', "%20");
        // The columns gitglance reads, as Antigravity declares them.
        sql(&db, "pragma journal_mode=wal; create table conversation_summaries (conversation_id text, title text, workspace_uris text, status text, parent_conversation_id text, not_fully_idle numeric, killed numeric, last_modified_time datetime)");
        let add = |id: &str, ws: &str, status: &str, parent: &str, nfi: u8, ago: &str| {
            sql(&db, &format!("insert into conversation_summaries values ('{id}', 'Title {id}', '{ws}', 'CASCADE_RUN_STATUS_{status}', '{parent}', {nfi}, 0, strftime('%Y-%m-%d %H:%M:%f', 'now', '{ago}') || '+00:00')"));
        };
        let both = format!("[\"{}\",\"{}\"]", url("my site"), url("app"));
        add("runs", &both, "RUNNING", "", 0, "-1 minutes");
        add("subagents", "", "IDLE", "", 1, "-1 minutes");
        add("child", &both, "RUNNING", "subagents", 0, "-1 minutes");
        add("crashed", &both, "RUNNING", "", 1, "-5 hours");
        add("old", &both, "IDLE", "", 0, "-3 days");
        let now = crate::unix_now();
        let mut d = Database::default();
        d.refresh(&db).unwrap();
        let mut s: Vec<Session> = d.sessions(true, now).collect();
        s.sort_by(|a, b| a.id.cmp(&b.id));
        let got: Vec<_> = s.iter().map(|s| (s.id.as_str(), s.name.as_str(), s.state, s.places.len())).collect();
        assert_eq!(got, [
            ("crashed", "Title crashed", State::Idle, 2),
            ("runs", "Title runs", State::Working, 2),
            ("subagents", "Title subagents", State::Working, 0),
        ]);
        assert_eq!(s[1].places[0].checkout, root.join("my site"));
        assert!((now - s[1].active.unwrap() - 60).abs() <= 2);

        // Read while Antigravity has it open and writes to it.
        let mut writer = Command::new("sqlite3").arg(&db).stdin(Stdio::piped()).spawn().unwrap();
        use std::io::Write;
        writer.stdin.as_mut().unwrap().write_all(b"update conversation_summaries set status = 'CASCADE_RUN_STATUS_IDLE', title = 'Done' where conversation_id = 'runs';\n").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !d.sessions(true, now).any(|s| s.name == "Done" && s.state == State::Idle) {
            assert!(std::time::Instant::now() < deadline);
            let _ = d.refresh(&db);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(writer.stdin.take());
        writer.wait().unwrap();
        d.refresh(&root.join("none.db")).unwrap();
        assert_eq!(d.sessions(true, now).count(), 0);
    }
}
