//! Conversations that foreman runs (`common/foreman.rs`): listed, and never opened or typed into
//! while foreman holds them. A private `$HOME` with a made-up foreman state folder, a private
//! tmux server, and fakes of `claude` and of foreman's daemon.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

mod support;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const HIVE: &str = env!("CARGO_BIN_EXE_hive");
/// Held by foreman, in the project's own folder.
const HELD: &str = "aaaaaaaa-1111-4111-8111-111111111111";
/// Held by foreman: a lane, in a copy inside foreman's state folder.
const LANE: &str = "bbbbbbbb-1111-4111-8111-111111111111";
/// Ran in foreman once, closed since.
const RAN: &str = "cccccccc-1111-4111-8111-111111111111";
/// A one-shot `claude -p` of somebody's script.
const ONE_SHOT: &str = "dddddddd-1111-4111-8111-111111111111";
/// An ordinary conversation, never in foreman.
const PLAIN: &str = "eeeeeeee-1111-4111-8111-111111111111";
const SESSION: &str = "B bazaar";

struct World {
    root: PathBuf,
    children: Vec<support::Group>,
    port: u16,
}

impl World {
    fn new(tag: &str) -> World {
        // Canonical: transcripts are filed under the resolved path. Short: a socket path is limited.
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-fm-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "home/.hive/cache", "home/.claude", "tmux", "bazaar"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let w = World {
            root,
            children: Vec::new(),
            port: 0,
        };
        // Like Claude: what it was started with, and its session record.
        w.script(
            "claude",
            &format!(
                r#"echo "$PWD|$*" >> '{}/started'
id=
while [ $# -gt 0 ]; do
  case "$1" in --session-id|--resume) id=$2; shift;; esac
  shift
done
mkdir -p "$HOME/.claude/sessions"
[ -z "$id" ] || printf '{{"pid":%s,"sessionId":"%s","status":"idle"}}' $$ "$id" > "$HOME/.claude/sessions/$$.json"
while read -r line; do echo "$line" >> '{0}/typed'; done
sleep 600
"#,
                w.root.display()
            ),
        );
        w.script("foreman", "sleep 600\n");
        // foreman's own Claude: headless, and without a session record, as measured.
        w.script("headless/claude", "sleep 600\n");
        std::fs::write(
            w.root.join("home/.hive/projects.toml"),
            format!(
                "[projects.bazaar]\nemoji = \"B\"\nproject_root = \"{}/bazaar\"\n\
                 startup_command = \"claude -c\"\n",
                w.root.display()
            ),
        )
        .unwrap();
        w
    }

    /// The world of most tests: foreman holds [`HELD`] and [`LANE`], and [`RAN`] is closed.
    fn held(tag: &str) -> World {
        let mut w = World::new(tag);
        let bazaar = w.root.join("bazaar");
        w.transcript(HELD, &bazaar, "sdk-cli");
        w.transcript(LANE, &w.lane(), "sdk-cli");
        w.transcript(RAN, &bazaar, "sdk-cli");
        w.transcript(ONE_SHOT, &bazaar, "sdk-cli");
        w.transcript(PLAIN, &bazaar, "cli");
        // What foreman leaves for each session it starts.
        for id in [HELD, LANE, RAN] {
            w.state(&format!("policy/{}.json", &id[..8]), "{}");
        }
        w.state("policy/box.mjs", "");
        let daemon = w.start("foreman", &["serve"]);
        w.hold(daemon);
        w
    }

    fn lane(&self) -> PathBuf {
        self.foreman().join("worktrees/bazaar/tidy")
    }

    fn foreman(&self) -> PathBuf {
        self.root.join("home/.local/state/foreman")
    }

    fn state(&self, file: &str, text: &str) {
        let file = self.foreman().join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // As foreman does: whole, then moved in place.
        std::fs::write(file.with_extension("tmp"), text).unwrap();
        std::fs::rename(file.with_extension("tmp"), file).unwrap();
    }

    /// `held.json` as foreman writes it, by a daemon with this `pid`. The unknown field is one it
    /// may add later.
    fn hold(&self, pid: u32) {
        let held = serde_json::json!({ "pid": pid, "at": 1, "conversations": {
            HELD: {"key": "bazaar/@aaaaaaaa", "project": "bazaar", "lane": false,
                   "cwd": self.root.join("bazaar"), "owner": 7},
            LANE: {"key": "bazaar/tidy", "project": "bazaar", "lane": true, "cwd": self.lane()},
        }});
        self.state("held.json", &held.to_string());
    }

    /// Everything of foreman's is over: a pid that is free, and none of its Claudes.
    fn foreman_died(&mut self) {
        self.children.clear();
    }

    /// A program of `bin/`, running until the test ends.
    fn start(&mut self, name: &str, args: &[&str]) -> u32 {
        let program = self.root.join("bin").join(name);
        let c = support::Group::start(self.cmd(program.to_str().unwrap()).args(args));
        let pid = c.id();
        self.children.push(c);
        pid
    }

    fn script(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let file = self.root.join("bin").join(name);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn transcript(&self, id: &str, dir: &Path, entrypoint: &str) {
        std::fs::create_dir_all(dir).unwrap();
        // Claude's folder name for a directory.
        let slug: String = dir
            .to_str()
            .unwrap()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let to = self.root.join("home/.claude/projects").join(slug);
        std::fs::create_dir_all(&to).unwrap();
        let line = serde_json::json!({
            "type": "user", "cwd": dir, "sessionId": id, "entrypoint": entrypoint,
            "timestamp": chrono::Utc::now().to_rfc3339(),
            "message": { "role": "user", "content": "hi" },
        });
        std::fs::write(to.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
    }

    fn freeze(&self, id: &str) {
        self.cache_file(
            "frozen.json",
            serde_json::json!({ "frozen": { id: {
                "session_name": SESSION, "window_name": "w", "window_index": "1",
                "cwd": self.root.join("bazaar"), "claude_session_id": id,
                "note": "", "frozen_at": chrono::Utc::now().to_rfc3339(),
            }}}),
        );
    }

    fn cache_file(&self, name: &str, v: serde_json::Value) {
        std::fs::write(self.root.join("home/.hive/cache").join(name), v.to_string()).unwrap();
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.root.join(file)).unwrap_or_default()
    }

    fn cmd(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.env("HOME", self.root.join("home"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.root.join("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("SHELL", "/bin/sh")
            .env("TMUX_TMPDIR", self.root.join("tmux"))
            .env("HIVE_NO_NOTIFY", "1")
            .env("HIVE_WT_NO_FETCH", "1")
            .env(
                "LC_ALL",
                if cfg!(target_os = "macos") {
                    "en_US.UTF-8"
                } else {
                    "C.UTF-8"
                },
            )
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CLAUDE_CONFIG_DIR");
        support::isolated(c)
    }

    fn hive_as(&self, me: Option<&str>, args: &[&str]) -> (bool, String) {
        let mut c = self.cmd(HIVE);
        if let Some(id) = me {
            c.env("CLAUDE_CODE_SESSION_ID", id);
        }
        let out = c.args(args).stdin(Stdio::null()).output().unwrap();
        let text = [out.stdout, out.stderr].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&text).into_owned(),
        )
    }

    fn hive(&self, args: &[&str]) -> (bool, String) {
        self.hive_as(None, args)
    }

    /// `hive <args>` must fail, and say that the conversation is in foreman.
    fn refused(&self, me: Option<&str>, args: &[&str]) {
        let (ok, out) = self.hive_as(me, args);
        assert!(!ok && out.contains("in foreman"), "hive {args:?}: {out}");
    }

    fn tmux(&self, args: &[&str]) -> String {
        let out = self.cmd("tmux").args(args).output().unwrap();
        assert!(out.status.success(), "tmux {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// How many panes there are, `0` without a server.
    fn panes(&self) -> usize {
        let out = self
            .cmd("tmux")
            .args(["list-panes", "-a", "-F", "x"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).lines().count()
    }

    /// A tmux window in which a Claude runs conversation `id`; its pane.
    fn window(&self, id: &str) -> String {
        let dir = self.root.join("bazaar");
        let run = format!("claude --resume {id}");
        let pane = self.tmux(&[
            "new-session",
            "-d",
            "-x",
            "200",
            "-y",
            "50",
            "-s",
            SESSION,
            "-P",
            "-F",
            "#{pane_id}",
            "-c",
            dir.to_str().unwrap(),
            &run,
        ]);
        wait_for("the window's Claude", || {
            self.read("started").contains(id).then_some(())
        });
        pane
    }

    /// `(state, detail, project)` of each conversation in `hive overview`.
    fn listed(&self, id: &str) -> Option<(String, String, String)> {
        let out = self
            .cmd(HIVE)
            .args(["overview", "--json"])
            .output()
            .unwrap();
        let all: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        for p in all["projects"].as_array().unwrap() {
            for place in p["places"].as_array().unwrap() {
                for c in place["conversations"].as_array().unwrap() {
                    if c["id"] == id {
                        let s = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
                        return Some((s(&c["state"]), s(&c["detail"]), s(&p["key"])));
                    }
                }
            }
        }
        None
    }

    fn start_web(&mut self) {
        let any = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        self.port = any.local_addr().unwrap().port();
        drop(any);
        let port = self.port.to_string();
        let args = ["web", "--port", &port, "--bind", "127.0.0.1"];
        let c = support::Group::start(self.cmd(HIVE).args(args));
        self.children.push(c);
        wait_for("web server up", || {
            std::net::TcpStream::connect(("127.0.0.1", self.port)).ok()
        });
    }

    fn http(&self, method: &str, path: &str, body: &str) -> serde_json::Value {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let len = body.len();
        write!(
            s,
            "{method} {path} HTTP/1.0\r\nHost: localhost\r\nContent-Length: {len}\r\n\r\n{body}"
        )
        .unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let out = String::from_utf8_lossy(&out).into_owned();
        let json = out.split_once("\r\n\r\n").map_or("", |x| x.1);
        serde_json::from_str(json).unwrap_or_else(|_| panic!("{path} answered {out:?}"))
    }

    fn resume(&self, id: &str) -> serde_json::Value {
        let body = serde_json::json!({ "id": id }).to_string();
        self.http("POST", "/api/resume", &body)
    }

    /// The dashboard must refuse `body`, and say that the conversation is in foreman.
    fn web_refuses(&self, path: &str, body: serde_json::Value) {
        let answer = self.http("POST", path, &body.to_string());
        let why = answer["error"].as_str().unwrap_or("");
        assert!(why.contains("in foreman"), "{path} {body}: {answer}");
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.foreman_died();
        support::kill_server(&self.root.join("tmux"));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Skips where tmux is missing, and fails there in CI.
fn no_tmux() -> bool {
    let missing = Command::new("tmux").arg("-V").output().is_err();
    if missing {
        assert!(std::env::var_os("CI").is_none(), "tmux is not installed");
        eprintln!("skipped: tmux is not installed");
    }
    missing
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let t = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ── Listed ──────────────────────────────────────────────────────────────────────────

#[test]
fn what_foreman_runs_is_live_and_what_it_ran_is_listed() {
    if no_tmux() {
        return;
    }
    let w = World::held("list");
    let row = |id: &str| w.listed(id).unwrap_or_else(|| panic!("{id} is not listed"));
    let is = |state: &str, detail: &str| (state.into(), detail.into(), "bazaar".into());
    assert_eq!(row(RAN), is("closed", ""), "it ran there, and was hidden");
    assert_eq!(w.listed(ONE_SHOT), None, "a script's run stays hidden");
    assert_eq!(row(PLAIN), is("closed", ""));
    assert_eq!(row(HELD), is("running", "in foreman: bazaar/@aaaaaaaa"));
    // A lane is filed under its project, and makes no row of its own for foreman's folder.
    assert_eq!(row(LANE), is("running", "in foreman: bazaar/tidy"));
    let (_, projects) = w.hive(&["project", "list", "--all"]);
    let (_, worktrees) = w.hive(&["wt", "list"]);
    assert!(
        !format!("{projects}{worktrees}").contains("tidy"),
        "{projects}{worktrees}"
    );
}

#[test]
fn a_list_of_foremans_own_is_enough_to_find_what_it_ran() {
    if no_tmux() {
        return;
    }
    let w = World::new("ran");
    let gone = w.foreman().join("worktrees/bazaar/gone");
    w.transcript(RAN, &w.root.join("bazaar"), "sdk-cli");
    w.transcript(LANE, &gone, "sdk-cli");
    assert_eq!(w.listed(RAN), None);
    // A lane's folder says it by itself.
    assert_eq!(w.listed(LANE).unwrap().2, "bazaar");
    w.state(
        "ran.json",
        &serde_json::json!({ "conversations": { RAN: {} } }).to_string(),
    );
    assert_eq!(w.listed(RAN).unwrap().0, "closed");
}

/// The dashboard's list and the board have them, as rows that can't be resumed.
#[test]
fn the_dashboard_shows_them_as_in_foreman() {
    if no_tmux() {
        return;
    }
    let mut w = World::held("dash");
    w.start_web();
    let find = |path: &str| {
        wait_for(path, || {
            let all = w.http("GET", path, "");
            all.as_array()?.iter().find(|c| c["id"] == HELD).cloned()
        })
    };
    let row = find("/api/conversations");
    assert_eq!(row["lifecycle"], "live", "{row}");
    assert_eq!(row["foreman"], "bazaar/@aaaaaaaa", "{row}");
    assert_eq!(find("/api/board")["kind"], "foreman");
}

// ── Not opened, not typed into ──────────────────────────────────────────────────────

#[test]
fn a_held_conversation_is_not_resumed_or_thawed() {
    if no_tmux() {
        return;
    }
    let mut w = World::held("open");
    w.freeze(HELD);
    let before = w.read("home/.hive/cache/frozen.json");
    w.start_web();
    for id in [HELD, LANE] {
        w.web_refuses("/api/resume", serde_json::json!({ "id": id }));
    }
    w.web_refuses("/api/thaw", serde_json::json!({ "key": HELD }));
    assert_eq!(w.panes(), 0, "a window was opened");
    assert_eq!(w.read("started"), "");
    assert_eq!(w.read("home/.hive/cache/frozen.json"), before);
    // The way back: one that foreman does not hold.
    let ok = w.http(
        "POST",
        "/api/resume",
        &serde_json::json!({ "id": RAN }).to_string(),
    );
    assert_eq!(ok["ok"], true, "{ok}");
}

/// While the daemon restarts, `held.json` names a dead pid and Claude still runs.
#[test]
fn a_dead_daemon_frees_a_conversation_only_when_its_claude_is_gone_too() {
    if no_tmux() {
        return;
    }
    let mut w = World::held("dead");
    w.foreman_died();
    w.start(
        "headless/claude",
        &["-p", "--input-format", "stream-json", "--resume", HELD],
    );
    w.start_web();
    assert_eq!(w.listed(HELD).unwrap().0, "running");
    w.web_refuses("/api/resume", serde_json::json!({ "id": HELD }));
    assert_eq!(w.panes(), 0);
    // The lane's Claude is gone. Its folder is still foreman's, which may land or delete it.
    assert_eq!(w.listed(LANE).unwrap().0, "closed");
    let answer = w.resume(LANE).to_string();
    assert!(answer.contains("foreman's own folder"), "{answer}");
    assert_eq!(w.panes(), 0);
    // Now the other one's is gone too: free, though the file still lists it.
    w.foreman_died();
    w.start_web();
    assert_eq!(w.listed(HELD).unwrap().0, "closed");
    assert_eq!(w.resume(HELD)["ok"], true);
}

/// Open in a window as well: the report is announced there once foreman has let go.
#[test]
fn a_report_to_a_held_manager_reaches_its_window_later() {
    if no_tmux() {
        return;
    }
    let w = World::held("late");
    w.window(HELD);
    w.cache_file(
        "conversations.json",
        serde_json::json!({ "conversations": { PLAIN: { "reports_to": HELD } } }),
    );
    let (ok, out) = w.hive_as(Some(PLAIN), &["report", "--", "all done"]);
    assert!(ok && out.contains("in foreman"), "{out}");
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(w.read("typed"), "");
    w.state("held.json", r#"{"pid": 1, "conversations": {}}"#);
    wait_for("the pointer", || {
        w.read("typed").contains("hive inbox").then_some(())
    });
}

#[test]
fn without_a_foreman_that_can_be_read_nothing_is_held() {
    if no_tmux() {
        return;
    }
    let mut w = World::held("none");
    w.start_web();
    let sleeper = w.start("headless/claude", &[]);
    for held in [
        "",
        "{ not json",
        "[]",
        r#"{"conversations": 3}"#,
        // Not foreman's process: its number was given to another program.
        &format!(r#"{{"pid": {sleeper}, "conversations": {{"{HELD}": {{}}}}}}"#),
        &format!(r#"{{"conversations": {{"{HELD}": null}}}}"#),
    ] {
        w.state("held.json", held);
        assert_eq!(w.listed(HELD).unwrap().0, "closed", "{held:?}");
    }
    std::fs::remove_dir_all(w.foreman()).unwrap();
    assert_eq!(w.listed(PLAIN).unwrap().0, "closed");
    let ok = w.http(
        "POST",
        "/api/resume",
        &serde_json::json!({ "id": PLAIN }).to_string(),
    );
    assert_eq!(ok["ok"], true, "{ok}");
}

/// The conversation is open in a window as well: nothing is typed there while foreman holds it.
#[test]
fn nothing_is_typed_into_a_held_conversation() {
    if no_tmux() {
        return;
    }
    let mut w = World::held("type");
    let pane = w.window(HELD);
    w.start_web();
    wait_for("the dashboard to list the window", || {
        let all = w.http("GET", "/api/active", "").to_string();
        all.contains(HELD).then_some(())
    });
    for body in [
        serde_json::json!({ "session": SESSION, "text": "hello" }),
        serde_json::json!({ "session": SESSION, "window": pane, "text": "hello" }),
    ] {
        w.web_refuses("/api/send", body);
    }
    w.web_refuses(
        "/api/todo-dispatch",
        serde_json::json!({ "session": SESSION, "window": pane, "text": "hello", "mode": "send" }),
    );
    w.refused(Some(PLAIN), &["msg", HELD, "--", "hello"]);
    assert_eq!(w.read(&format!("home/.hive/cache/inbox/{HELD}.jsonl")), "");
    // Filed by a build that didn't know: the pointer is held back.
    let inbox = w.root.join("home/.hive/cache/inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    let report = serde_json::json!({ "child": PLAIN, "at": chrono::Utc::now().to_rfc3339(),
        "summary": "done", "cwd": "" });
    std::fs::write(inbox.join(format!("{HELD}.jsonl")), format!("{report}\n")).unwrap();
    let (ok, out) = w.hive(&["deliver", HELD, "--timeout", "3"]);
    assert!(!ok && out.contains("not safe to type"), "{out}");
    assert_eq!(w.read("typed"), "");
    // foreman lets go: the same requests go through.
    w.state("held.json", r#"{"pid": 1, "conversations": {}}"#);
    let sent = serde_json::json!({ "session": SESSION, "window": pane, "text": "hello" });
    assert_eq!(w.http("POST", "/api/send", &sent.to_string())["ok"], true);
    wait_for("the text", || {
        w.read("typed").contains("hello").then_some(())
    });
}

/// A manager that waits (`hive wait`) and is in foreman by now is not woken in a window. The
/// report stays in its inbox.
#[test]
fn a_held_manager_is_not_woken() {
    if no_tmux() {
        return;
    }
    let w = World::held("wake");
    w.freeze(HELD);
    let now = chrono::Utc::now().to_rfc3339();
    w.cache_file(
        "conversations.json",
        serde_json::json!({ "conversations": {
            HELD: { "wait": { "mode": "any", "at": now, "baseline": 0, "armed": true } },
            PLAIN: { "reports_to": HELD, "spawned_at": now },
        }}),
    );
    let (ok, out) = w.hive_as(Some(PLAIN), &["report", "--", "all done"]);
    assert!(ok && out.contains("in foreman"), "{out}");
    let (ok, out) = w.hive(&["deliver", HELD, "--timeout", "3"]);
    assert!(ok && out.contains("kept in its inbox"), "{out}");
    assert_eq!(w.panes(), 0, "it was thawed");
    assert!(w
        .read(&format!("home/.hive/cache/inbox/{HELD}.jsonl"))
        .contains("all done"));
    assert!(w.read("home/.hive/cache/frozen.json").contains(HELD));
    // And a child that foreman took over is not one that died.
    w.cache_file(
        "conversations.json",
        serde_json::json!({ "conversations": { HELD: { "reports_to": PLAIN } } }),
    );
    w.cache_file("frozen.json", serde_json::json!({ "frozen": {} }));
    let (_, out) = w.hive_as(Some(PLAIN), &["children"]);
    assert!(out.contains("in foreman"), "{out}");
    assert_eq!(w.read(&format!("home/.hive/cache/inbox/{PLAIN}.jsonl")), "");
}

/// `claude -c` goes on with the newest conversation of the folder, which can be the held one.
#[test]
fn a_projects_session_does_not_continue_what_foreman_holds() {
    if no_tmux() {
        return;
    }
    let w = World::held("cont");
    let started = |n: usize| {
        wait_for("the startup command", || {
            w.read("started").lines().nth(n).map(str::to_string)
        })
    };
    let connect = || w.hive(&["connect", "bazaar"]);
    connect();
    let bazaar = w.root.join("bazaar").display().to_string();
    assert_eq!(started(0), format!("{bazaar}|"));
    w.tmux(&["kill-session", "-t", &format!("={SESSION}")]);
    w.state("held.json", r#"{"pid": 1, "conversations": {}}"#);
    connect();
    assert_eq!(started(1), format!("{bazaar}|-c"));
}

/// A fork only reads the original, so it may be made of a held conversation. Not inside a
/// lane's copy, which belongs to the lane.
#[test]
fn a_held_conversation_can_be_forked_but_not_into_a_lanes_folder() {
    if no_tmux() {
        return;
    }
    let w = World::held("fork");
    // Beside the lane, from a pane: that would be in its folder.
    let out = w.root.join("fork.out");
    let run = format!(
        "'{HIVE}' fork --id {LANE} > '{}' 2>&1; sleep 600",
        out.display()
    );
    w.tmux(&["new-session", "-d", "-s", "me", &run]);
    let said = wait_for("the refusal", || {
        Some(w.read("fork.out")).filter(|s| s.ends_with('\n'))
    });
    assert!(said.contains("is in foreman's own folder"), "{said}");
    assert_eq!((w.panes(), w.read("started")), (1, String::new()));
    let (ok, out) = w.hive(&["fork", "--id", HELD]);
    assert!(ok, "{out}");
    let run = wait_for("the fork", || {
        w.read("started").lines().next().map(str::to_string)
    });
    assert!(
        run.contains(&format!("--resume {HELD} --fork-session --session-id ")),
        "{run}"
    );
}

/// Neither the TUI's lists nor its recovery screen open, close or freeze one.
#[test]
fn the_tui_says_where_it_is_and_leaves_it() {
    if no_tmux() {
        return;
    }
    let w = World::held("tui");
    let open = |id: &str| {
        serde_json::json!({ "claude_session_id": id, "session_name": SESSION, "window_index": "1",
            "window_name": "w", "cwd": w.root.join("bazaar"),
            "first_seen": "", "last_seen": "" })
    };
    w.cache_file(
        "open-windows.json",
        serde_json::json!({ "windows": {
            HELD: open(HELD), PLAIN: open(PLAIN),
        }}),
    );
    w.tmux(&["new-session", "-d", "-x", "200", "-y", "40", "-s", "tui"]);
    let tui = w.tmux(&["list-panes", "-t", "=tui:", "-F", "#{pane_id}"]);
    let keys = |k: &[&str]| w.tmux(&[&["send-keys", "-t", &tui], k].concat());
    let shows = |what: &str| {
        let t = Instant::now();
        loop {
            let screen = w.tmux(&["capture-pane", "-p", "-t", &tui]);
            if screen.contains(what) {
                return screen;
            }
            assert!(t.elapsed() < Duration::from_secs(20), "{what}: {screen}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    keys(&[HIVE, "Enter"]);
    // After a reboot foreman may be up first. The windows are still offered, without the one
    // that foreman has.
    shows("1 windows · 1 selected");
    keys(&["Escape"]);
    let screen = shows("bazaar (in foreman)");
    assert!(
        screen.contains(&HELD[..8]) && screen.contains(&LANE[..8]),
        "{screen}"
    );
    let panes = w.panes();
    keys(&["Down"]);
    keys(&["Enter"]);
    shows("is in foreman (bazaar/");
    keys(&["DC"]);
    shows("has no window here, it is in foreman: bazaar/");
    keys(&["Right"]);
    shows("Esc back");
    keys(&["z"]);
    let screen = shows("has no window here, it is in foreman: bazaar/");
    assert!(!screen.contains("not running here"), "{screen}");
    assert_eq!(w.panes(), panes);
    // foreman lets go while the row still says that it runs there: Enter reopens it. The newest
    // is listed first.
    keys(&["Escape"]);
    shows("/ search");
    w.transcript(HELD, &w.root.join("bazaar"), "sdk-cli");
    std::thread::sleep(Duration::from_secs(3));
    keys(&["Up", "Up", "Down"]);
    keys(&["Right"]);
    shows(&format!("id       {}", &HELD[..8]));
    w.state("held.json", r#"{"pid": 1, "conversations": {}}"#);
    keys(&["Enter"]);
    wait_for("the window", || {
        w.read("started").contains(HELD).then_some(())
    });
}
