//! `hive sleep` and `hive wake`, end to end: a private `$HOME`, a private tmux server and a
//! fake `claude` that draws an input box, keeps a record and a transcript like Claude does,
//! and logs how it was started.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

mod support;

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
const RULE: &str = "────────────────────────────────";

struct World {
    root: PathBuf,
    path: String,
    web: Option<(std::process::Child, u16)>,
    /// After how many seconds the dashboard closes finished children; `None`: a day.
    unused: Option<u32>,
}

impl World {
    fn new(tag: &str) -> World {
        // Canonical: a pane's cwd is the resolved path. Short: a socket path is limited.
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-slp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "bin",
            "home/.hive/cache",
            "home/.claude/sessions",
            "tmux",
            "proj",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let fake = root.join("bin/claude");
        // With a file `dies` it ends right after its start, like a Claude that can't resume.
        std::fs::write(
            &fake,
            format!(
                r#"#!/bin/sh
root='{root}'
# With a file `hooks`, Claude's own hooks run, and what they hand it is kept in `told`.
hook() {{
  [ -e "$root/hooks" ] || return 0
  printf '{{"session_id":"%s","cwd":"%s","source":"%s","reason":"%s"}}\n' "$id" "$PWD" "$2" "$2" |
    CLAUDE_PID=$$ '{hive}' hook "$1" >> "$root/told"
}}
printf '%s|%s|%s\n' "${{CLAUDE_CONFIG_DIR:-default}}" "$PWD" "$*" >> "$root/started"
cfg="${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}"
if [ -e "$root/dies" ]; then sleep 1; echo "No conversation found"; exit 1; fi
from=startup
while [ $# -gt 0 ]; do
  case "$1" in --session-id) id=$2; shift;; --resume) id=$2; from=resume; shift;; esac
  shift
done
slug=$(printf %s "$PWD" | tr / -)
mkdir -p "$cfg/sessions" "$cfg/projects/$slug"
t="$cfg/projects/$slug/$id.jsonl"
[ -e "$t" ] || printf '{{"type":"user","cwd":"%s","sessionId":"%s","timestamp":"%s","message":{{"role":"user","content":"hi"}}}}\n{{"type":"assistant","effort":"max","timestamp":"%s","message":{{"role":"assistant","content":[{{"type":"text","text":"The answer is 42"}}]}}}}\n' "$PWD" "$id" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$t"
printf '{{"pid":%s,"sessionId":"%s","status":"idle","startedAt":%s000}}' $$ "$id" "$(date +%s)" > "$cfg/sessions/$$.json"
trap 'trap "" HUP; rm -f "$cfg/sessions/$$.json"; hook SessionEnd other' EXIT
trap 'exit 0' HUP TERM
hook SessionStart $from
# On a line of its own: a shell that is slow to start prints its prompt after the typed command.
printf '\n{RULE}\n❯ \n{RULE}\n'
while read -r line; do
  hook UserPromptSubmit
  printf '{{"type":"user","timestamp":"%s","message":{{"role":"user","content":"%s"}}}}\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$(printf %s "$line" | tr -d '"\\')" >> "$t"
done
"#,
                root = root.display(),
                hive = env!("CARGO_BIN_EXE_hive"),
            ),
        )
        .unwrap();
        Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
        std::fs::write(
            root.join("home/.hive/projects.toml"),
            format!(
                "[projects.proj]\nemoji = \"P\"\nproject_root = \"{}/proj\"\n",
                root.display()
            ),
        )
        .unwrap();
        let path = format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        World {
            root,
            path,
            web: None,
            unused: None,
        }
    }

    fn cmd(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.env("HOME", self.root.join("home"))
            .env("PATH", &self.path)
            .env("SHELL", "/bin/sh")
            .env("TMUX_TMPDIR", self.root.join("tmux"))
            .env("HIVE_NO_NOTIFY", "1")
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

    fn hive(&self, args: &[&str]) -> (bool, String) {
        let out = self
            .cmd(env!("CARGO_BIN_EXE_hive"))
            .args(args)
            .output()
            .unwrap();
        let text = [&out.stdout[..], &out.stderr[..]].concat();
        (
            out.status.success(),
            String::from_utf8_lossy(&text).into_owned(),
        )
    }

    fn ok(&self, args: &[&str]) -> String {
        let (ok, out) = self.hive(args);
        // What hive reads off the screen differs between versions of tmux.
        let screens = || self.tmux(&["capture-pane", "-e", "-p", "-t", "=P proj:"]);
        assert!(ok, "hive {args:?} failed: {out}\n{:?}", screens());
        out
    }

    fn fails(&self, args: &[&str]) -> String {
        let (ok, out) = self.hive(args);
        assert!(!ok, "hive {args:?} should fail: {out}");
        out
    }

    fn tmux(&self, args: &[&str]) -> String {
        let out = self.cmd("tmux").args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    }

    /// A window that runs `id`, in the project's session; the id of its pane.
    fn open(&self, id: &str) -> String {
        let cwd = self.root.join("proj");
        let cwd = cwd.to_str().unwrap();
        let there = self.tmux(&["list-sessions", "-F", "#{session_name}"]);
        let mut args = vec!["new-session", "-d", "-s", "P proj", "-x", "100", "-y", "30"];
        if !there.is_empty() {
            args = vec!["new-window", "-d", "-t", "=P proj"];
        }
        args.extend(["-P", "-F", "#{pane_id}", "-c", cwd]);
        let pane = self.tmux(&args);
        let start = format!("claude --session-id {id}");
        self.tmux(&["send-keys", "-t", &pane, &start, "Enter"]);
        self.record(id);
        wait_for("its input box", || {
            self.screen(&pane).matches(RULE).nth(1).map(drop)
        });
        pane
    }

    fn screen(&self, pane: &str) -> String {
        self.tmux(&["capture-pane", "-p", "-t", pane])
    }

    /// Claude's record of `id`, once it is there.
    fn record(&self, id: &str) -> PathBuf {
        wait_for("its session record", || self.records(id).pop())
    }

    /// The records of the Claudes that run `id` now. One whose process is gone can stay: the
    /// hangup that ends the fake also ends its `rm`, now and then.
    fn records(&self, id: &str) -> Vec<PathBuf> {
        let dir = std::fs::read_dir(self.root.join("home/.claude/sessions")).unwrap();
        dir.flatten()
            .map(|f| f.path())
            .filter(|p| std::fs::read_to_string(p).is_ok_and(|t| t.contains(id)))
            .filter(|p| runs(p.file_stem().unwrap().to_str().unwrap()))
            .collect()
    }

    fn set(&self, id: &str, key: &str, value: Value) {
        let p = self.record(id);
        let mut r: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        r[key] = value;
        std::fs::write(p, r.to_string()).unwrap();
    }

    fn transcript(&self, id: &str) -> PathBuf {
        let slug = self.root.join("proj").to_str().unwrap().replace('/', "-");
        self.root
            .join("home/.claude/projects")
            .join(slug)
            .join(format!("{id}.jsonl"))
    }

    fn add(&self, id: &str, lines: &[Value]) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(self.transcript(id))
            .unwrap();
        for l in lines {
            writeln!(f, "{l}").unwrap();
        }
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.root.join(file)).unwrap_or_default()
    }

    /// How often `id` was started again.
    fn resumed(&self, id: &str) -> Vec<String> {
        let resume = format!("--resume {id}");
        let log = self.read("started");
        let mine = log.lines().filter(|l| l.contains(&resume));
        mine.map(str::to_string).collect()
    }

    fn overlays(&self) -> Value {
        serde_json::from_str(&self.read("home/.hive/cache/conversations.json")).unwrap_or_default()
    }

    fn asleep(&self, id: &str) -> bool {
        !self.overlays()["conversations"][id]["asleep"].is_null()
    }

    fn edit_overlay(&self, id: &str, f: impl FnOnce(&mut Value)) {
        let mut all = self.overlays();
        f(&mut all["conversations"][id]);
        let p = self.root.join("home/.hive/cache/conversations.json");
        std::fs::write(p, all.to_string()).unwrap();
    }

    /// `A` as a manager that spawned `kids`, on the overlay.
    fn spawned(&self, kids: &[&str]) {
        let mut all = self.overlays();
        for k in kids {
            all["conversations"][*k]["reports_to"] = json!(A);
            all["conversations"][*k]["spawned_at"] = json!("2026-01-01T00:00:00Z");
        }
        let p = self.root.join("home/.hive/cache/conversations.json");
        std::fs::write(p, all.to_string()).unwrap();
    }

    /// The prompt cache of `id` expired: its last turn was two hours ago.
    fn cold(&self, id: &str) {
        let at = |m: i64| (chrono::Utc::now() - chrono::Duration::minutes(m)).to_rfc3339();
        let reply = |n: &str, m: i64| {
            json!({"type": "assistant", "timestamp": at(m), "message": {"id": n,
                "role": "assistant", "content": [{"type": "text", "text": "The answer is 42"}],
                "usage": {"input_tokens": 1, "cache_creation_input_tokens": 9,
                    "cache_creation": {"ephemeral_1h_input_tokens": 9}}}})
        };
        let ask = |m: i64| json!({"type": "user", "timestamp": at(m), "message": {"role": "user", "content": "?"}});
        self.add(id, &[ask(130), reply("a", 129), ask(121), reply("b", 120)]);
    }

    /// Text in the input box of the fake in `pane`, which draws none itself.
    fn draft(&self, pane: &str) {
        self.tmux(&["send-keys", "-t", pane, "-R"]);
        let tty = self.tmux(&["display-message", "-p", "-t", pane, "#{pane_tty}"]);
        std::fs::write(tty, format!("{RULE}\r\n❯ half a thought\r\n{RULE}\r\n")).unwrap();
        wait_for("the draft", || {
            self.screen(pane).contains("half a thought").then_some(())
        });
    }

    fn restart_web(&mut self) {
        let (mut web, _) = self.web.take().unwrap();
        web.kill().unwrap();
        web.wait().unwrap();
        self.start_web();
    }

    /// Port 1 while there is no dashboard: nothing answers there. The default port may be that
    /// of the dashboard of whoever runs the tests.
    fn auto_sleep(&self, auto: &str) {
        let port = self.web.as_ref().map_or(1, |w| w.1);
        let text = format!("[web]\nport = {port}\n[sleep]\nauto = \"{auto}\"\nafter_minutes = 0\n");
        std::fs::write(self.root.join("home/.hive/config.toml"), text).unwrap();
    }

    fn start_web(&mut self) {
        let any = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = any.local_addr().unwrap().port();
        drop(any);
        let child = self
            .cmd(env!("CARGO_BIN_EXE_hive"))
            .args(["web", "--port", &port.to_string(), "--bind", "127.0.0.1"])
            .envs(
                self.unused
                    .map(|s| ("HIVE_CLOSE_FINISHED_SECS", s.to_string())),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.web = Some((child, port));
        wait_for("web server up", || {
            std::net::TcpStream::connect(("127.0.0.1", port)).ok()
        });
    }

    fn http(&self, method: &str, path: &str, body: &str) -> String {
        use std::io::{Read, Write};
        let port = self.web.as_ref().unwrap().1;
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(40))).unwrap();
        let len = body.len();
        write!(
            s,
            "{method} {path} HTTP/1.0\r\nHost: localhost\r\nContent-Length: {len}\r\n\r\n{body}"
        )
        .unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let out = String::from_utf8_lossy(&out).into_owned();
        out.split_once("\r\n\r\n").map_or("", |x| x.1).to_string()
    }

    fn post(&self, path: &str, body: Value) -> String {
        self.http("POST", path, &body.to_string())
    }

    /// `hive msg` as `from`, which is told by the environment of its Bash tool.
    fn msg(&self, from: &str, to: &str, text: &str) {
        let mut c = self.cmd(env!("CARGO_BIN_EXE_hive"));
        c.args(["msg", to, "--", text])
            .env("CLAUDE_CODE_SESSION_ID", from);
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    /// The dashboard in a window of its own, which also keeps the list of what is open.
    fn open_tui(&self) {
        let tui = format!("'{}' conversations; exec sh", env!("CARGO_BIN_EXE_hive"));
        let size = ["-x", "120", "-y", "30"];
        self.tmux(&[&["new-session", "-d", "-s", "tui"][..], &size, &[&tui]].concat());
    }

    /// `hive <args>` as conversation `id` runs it in its Bash tool.
    fn as_conversation(&self, id: &str, args: &[&str]) -> String {
        let mut c = self.cmd(env!("CARGO_BIN_EXE_hive"));
        let out = c.args(args).env("CLAUDE_CODE_SESSION_ID", id).output();
        let out = out.unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The same in the pane of `id`, in a turn of its own: hive can see where it is, and when that
    /// turn ends (`set` its status to idle).
    fn in_its_turn(&self, id: &str, pane: &str, args: &[&str]) -> String {
        self.set(id, "status", json!("busy"));
        let record = self.record(id);
        let socket = [
            "display-message",
            "-p",
            "-t",
            pane,
            "#{socket_path},#{pid},0",
        ];
        let mut c = self.cmd(env!("CARGO_BIN_EXE_hive"));
        c.args(args)
            .env("TMUX", self.tmux(&socket))
            .env("TMUX_PANE", pane)
            .env("CLAUDE_PID", record.file_stem().unwrap())
            .env("CLAUDE_CODE_SESSION_ID", id);
        let out = c.output().unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn log(&self) -> String {
        self.read("home/.hive/cache/after-turn.log")
    }

    /// The row of `id` on the dashboard.
    fn row(&self, id: &str) -> Value {
        let all: Value = serde_json::from_str(&self.http("GET", "/api/active", "")).unwrap();
        let all = all.as_array().unwrap().iter();
        let mut rows = all.flat_map(|s| s["windows"].as_array().cloned().unwrap_or_default());
        rows.find(|w| w["session_id"] == id).unwrap_or_default()
    }

    /// How many pointers to a message `id` was given.
    fn pointers(&self, id: &str) -> usize {
        let t = std::fs::read_to_string(self.transcript(id)).unwrap_or_default();
        t.matches("[hive msg]").count()
    }

    fn sleep(&self, id: &str, pane: &str) {
        self.ok(&["sleep", id]);
        wait_for("the view", || {
            let s = self.screen(pane);
            (s.contains("Enter loads Claude") && s.contains("The answer is 42")).then_some(())
        });
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some((mut web, _)) = self.web.take() {
            let _ = web.kill();
            let _ = web.wait();
        }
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
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn runs(pid: &str) -> bool {
    // SAFETY: signal 0 is sent to nobody.
    pid.parse().is_ok_and(|p| unsafe { libc::kill(p, 0) } == 0)
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

#[test]
fn enter_in_the_view_brings_the_same_conversation_back_with_its_flags() {
    if no_tmux() {
        return;
    }
    let w = World::new("enter");
    let pane = w.open(A);
    w.open(B);
    std::fs::write(
        w.root.join("home/.hive/cache/conversations.json"),
        json!({"conversations": {A: {"model": "opus", "permission_mode": "auto"}}}).to_string(),
    )
    .unwrap();
    let before = w.tmux(&["list-panes", "-a", "-F", "#{pane_id} #{window_index}"]);
    w.sleep(A, &pane);
    assert!(w.asleep(A));
    assert!(w.records(A).is_empty(), "its Claude is still there");
    // The window kept its place, and the other one its Claude.
    let after = w.tmux(&["list-panes", "-a", "-F", "#{pane_id} #{window_index}"]);
    assert_eq!(after, before);
    assert_eq!(w.records(B).len(), 1);
    // Still in the lists, and said to sleep.
    let list = w.ok(&["conversations", "--list"]);
    let row = list.lines().find(|l| l.contains("aaaaaaaa")).unwrap();
    assert!(row.contains("●") && row.contains("asleep"), "{list}");
    assert!(w.ok(&["overview"]).contains("asleep"));

    // Nothing but Enter does anything, and typed text starts nothing.
    w.tmux(&["send-keys", "-t", &pane, "hello"]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(w.asleep(A) && w.resumed(A).is_empty());
    w.tmux(&["send-keys", "-t", &pane, "Enter"]);
    w.record(A);
    wait_for("the sleep to end", || (!w.asleep(A)).then_some(()));
    let runs = w.resumed(A);
    assert_eq!(runs.len(), 1, "{runs:?}");
    for flag in ["--model opus", "--permission-mode auto", "--effort max"] {
        assert!(runs[0].contains(flag), "{flag}: {runs:?}");
    }
    assert!(runs[0].starts_with("default|"), "{runs:?}");
    assert_eq!(
        w.tmux(&["list-panes", "-a", "-F", "#{pane_id} #{window_index}"]),
        before
    );
}

#[test]
fn it_stays_awake_when_something_would_be_lost() {
    if no_tmux() {
        return;
    }
    let w = World::new("refuse");
    let pane = w.open(A);
    let refused = |why: &str| {
        let out = w.fails(&["sleep", A]);
        assert!(out.contains(why), "{why:?} is not in: {out}");
        assert!(!w.asleep(A) && w.records(A).len() == 1, "{why}");
    };
    for (status, why) in [
        ("busy", "it is working"),
        ("waiting", "waits for an answer"),
        ("shell", "running in the background"),
        ("dreaming", "not known for certain"),
    ] {
        w.set(A, "status", json!(status));
        refused(why);
    }
    w.set(A, "status", json!("idle"));

    // A message that is on its way to it, and a lock that can't be had.
    let inbox = w.root.join("home/.hive/cache/inbox");
    std::fs::create_dir_all(&inbox).unwrap();
    let line = json!({"child": B, "at": now(), "summary": "done", "cwd": ""});
    std::fs::write(inbox.join(format!("{A}.jsonl")), format!("{line}\n")).unwrap();
    refused("a message for it is on its way");
    std::fs::remove_dir_all(&inbox).unwrap();
    std::fs::write(&inbox, "").unwrap();
    let out = w.fails(&["sleep", A]);
    assert!(out.contains("can't be taken") && !w.asleep(A), "{out}");
    assert!(w.fails(&["wake", A]).contains("can't be taken"));
    std::fs::remove_file(&inbox).unwrap();

    // What this run of Claude has on, and not what an earlier one had.
    let call = |name: &str, at: &str, result: Value| {
        w.add(
            A,
            &[
                json!({"type": "assistant", "timestamp": at, "message": {"content": [
                    {"type": "tool_use", "id": name, "name": name, "input": {}}]}}),
                json!({"type": "user", "timestamp": at, "toolUseResult": result, "message": {
                    "content": [{"type": "tool_result", "tool_use_id": name, "content": "ok"}]}}),
            ],
        );
    };
    let kept = std::fs::read(w.transcript(A)).unwrap();
    let hourly = json!({"id": "x", "recurring": true, "humanSchedule": "Every hour"});
    call("CronCreate", &now(), hourly.clone());
    refused("session cron or /loop");
    std::fs::write(w.transcript(A), &kept).unwrap();
    let soon = chrono::Utc::now().timestamp_millis() + 600_000;
    call("ScheduleWakeup", &now(), json!({"scheduledFor": soon}));
    refused("a wakeup is scheduled");
    std::fs::write(w.transcript(A), &kept).unwrap();
    call(
        "Monitor",
        &now(),
        json!({"taskId": "m", "persistent": true}),
    );
    refused("a Monitor is watching");
    std::fs::write(w.transcript(A), &kept).unwrap();
    w.set(A, "startedAt", Value::Null);
    refused("when its Claude started is not known");
    let started = chrono::Utc::now().timestamp_millis() - 60_000;
    w.set(A, "startedAt", json!(started));
    call("CronCreate", "2026-01-01T00:00:00Z", hourly);

    // A draft, and a screen without an input box.
    let redraw = |text: &str| {
        w.tmux(&["send-keys", "-t", &pane, "-R"]);
        let tty = w.tmux(&["display-message", "-p", "-t", &pane, "#{pane_tty}"]);
        std::fs::write(tty, text).unwrap();
        let first = text.lines().next().unwrap_or("").to_string();
        wait_for("the screen", || {
            w.screen(&pane).contains(&first).then_some(())
        });
    };
    redraw(&format!(
        "draft\r\n{RULE}\r\n❯ half a thought\r\n{RULE}\r\n"
    ));
    refused("holds a draft");
    redraw(&format!("dialog\r\n{RULE}\r\n ❯ No, exit\r\n"));
    refused("not on the screen");

    // foreman runs it.
    let held = w.root.join("home/.local/state/foreman");
    std::fs::create_dir_all(&held).unwrap();
    let me = std::process::id();
    let list = json!({"pid": me, "conversations": {A: {"key": "lane", "project": "proj",
        "cwd": w.root.join("proj"), "lane": "lane"}}});
    std::fs::write(held.join("held.json"), list.to_string()).unwrap();
    // A headless Claude of it, by its argv.
    use std::os::unix::process::CommandExt;
    let mut other = w.cmd("sleep");
    other.arg0(format!("claude -p --resume {A}")).arg("60");
    let other = support::Group::start(&mut other);
    refused("in foreman");
    drop(other);
    std::fs::remove_file(held.join("held.json")).unwrap();

    // Only a suggestion in the box, and only an old cron: now it may.
    redraw(&format!(
        "ok\r\n{RULE}\r\n❯ \x1b[2mrun the tests\x1b[0m\r\n{RULE}\r\n"
    ));
    w.ok(&["sleep", A]);
    assert!(w.asleep(A));
    assert!(w.fails(&["sleep", A]).contains("asleep already"));
}

#[test]
fn asked_from_inside_it_waits_for_the_turn_to_end() {
    if no_tmux() {
        return;
    }
    let w = World::new("inside");
    let pane = w.open(A);
    w.set(A, "status", json!("busy"));
    let record = w.record(A);
    let pid = record.file_stem().unwrap().to_str().unwrap().to_string();
    // As from Claude's own Bash tool: in the pane's environment.
    let tmux_env = w.tmux(&[
        "display-message",
        "-p",
        "-t",
        &pane,
        "#{socket_path},#{pid},0",
    ]);
    let mut c = w.cmd(env!("CARGO_BIN_EXE_hive"));
    let c = c
        .args(["sleep"])
        .env("TMUX", tmux_env)
        .env("TMUX_PANE", &pane)
        .env("CLAUDE_PID", &pid)
        .env("CLAUDE_CODE_SESSION_ID", A);
    let out = c.output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{out:?}");
    assert!(said.contains("when this turn ends") && said.contains("Allow for this session"));
    std::thread::sleep(Duration::from_secs(1));
    assert!(!w.asleep(A) && w.records(A).len() == 1);
    w.set(A, "status", json!("idle"));
    wait_for("the view", || {
        w.screen(&pane).contains("Enter loads Claude").then_some(())
    });
    assert!(w.asleep(A));
}

#[test]
fn a_message_wakes_it_and_reaches_its_claude() {
    if no_tmux() {
        return;
    }
    let w = World::new("msg");
    let pane = w.open(A);
    w.open(B);
    w.sleep(A, &pane);
    w.msg(B, A, "the build is green");
    wait_for("the pointer in its transcript", || {
        std::fs::read_to_string(w.transcript(A))
            .is_ok_and(|t| t.contains("[hive msg]"))
            .then_some(())
    });
    assert_eq!(w.resumed(A).len(), 1);
    assert!(!w.asleep(A));
    assert!(w.ok(&["inbox", "--id", A]).contains("the build is green"));
}

#[test]
fn a_message_that_cannot_wake_it_stays_and_the_view_says_so() {
    if no_tmux() {
        return;
    }
    let w = World::new("held");
    let pane = w.open(A);
    w.open(B);
    w.sleep(A, &pane);
    // Its folder is gone for a while: no Claude can be started there.
    let (proj, away) = (w.root.join("proj"), w.root.join("away"));
    std::fs::rename(&proj, &away).unwrap();
    w.msg(B, A, "hello");
    wait_for("the view to say it", || {
        w.screen(&pane).contains("1 message waiting").then_some(())
    });
    assert!(w.asleep(A) && w.resumed(A).is_empty());
    // Enter says why, and does it once it can.
    w.tmux(&["send-keys", "-t", &pane, "Enter"]);
    wait_for("the reason", || {
        w.screen(&pane).contains("is gone").then_some(())
    });
    std::fs::rename(&away, &proj).unwrap();
    w.tmux(&["send-keys", "-t", &pane, "Enter"]);
    wait_for("the pointer in its transcript", || {
        std::fs::read_to_string(w.transcript(A))
            .is_ok_and(|t| t.contains("[hive msg]"))
            .then_some(())
    });
    assert_eq!(w.resumed(A).len(), 1);
}

#[test]
fn two_wakes_at_once_start_one_claude() {
    if no_tmux() {
        return;
    }
    let w = World::new("two");
    let pane = w.open(A);
    w.open(B);
    w.sleep(A, &pane);
    // The shell is slow, so the first wake has typed the command long before it is a process.
    std::fs::write(w.root.join("home/.profile"), "sleep 2\n").unwrap();
    let wakes: Vec<_> = (0..3)
        .map(|_| {
            w.cmd(env!("CARGO_BIN_EXE_hive"))
                .args(["wake", A])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    w.tmux(&["send-keys", "-t", &pane, "Enter"]);
    w.msg(B, A, "hello");
    let said: Vec<String> = wakes
        .into_iter()
        .map(|c| c.wait_with_output().unwrap())
        .map(|o| {
            assert!(o.status.success(), "{o:?}");
            String::from_utf8_lossy(&o.stdout).into_owned()
        })
        .collect();
    assert!(said.iter().any(|s| s.contains("awake already")), "{said:?}");
    wait_for("the pointer in its transcript", || {
        std::fs::read_to_string(w.transcript(A))
            .is_ok_and(|t| t.contains("[hive msg]"))
            .then_some(())
    });
    assert_eq!(w.resumed(A).len(), 1, "{:?}", w.resumed(A));
    assert_eq!(w.records(A).len(), 1);
}

#[test]
fn it_is_still_asleep_after_a_reboot_and_wakes_in_its_session() {
    if no_tmux() {
        return;
    }
    let w = World::new("reboot");
    let pane = w.open(A);
    w.sleep(A, &pane);
    support::kill_server(&w.root.join("tmux"));
    let list = w.ok(&["conversations", "--list"]);
    let row = list.lines().find(|l| l.contains("aaaaaaaa")).unwrap();
    assert!(row.contains("●") && row.contains("asleep"), "{list}");
    // Another conversation is started where it was: it is not taken for this one.
    w.open(B);
    assert!(w.asleep(A));
    w.ok(&["wake", A]);
    assert!(!w.asleep(A));
    let shown = w.tmux(&["list-windows", "-t", "=P proj", "-F", "#{window_index}"]);
    assert_eq!(shown.lines().count(), 2, "a window of its own");
    assert_eq!(w.resumed(A).len(), 1);
}

#[test]
fn a_view_that_is_killed_leaves_a_shell_and_the_conversation_asleep() {
    if no_tmux() {
        return;
    }
    let w = World::new("crash");
    let pane = w.open(A);
    w.sleep(A, &pane);
    // The child of this pane's shell, and not another test's view.
    let shell = w.tmux(&["display-message", "-p", "-t", &pane, "#{pane_pid}"]);
    let out = w.cmd("ps").args(["-axo", "pid=,ppid="]).output().unwrap();
    let all = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut pids = all
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>());
    let pid = pids.find(|p| p[1] == shell).unwrap()[0].to_string();
    w.cmd("kill").args(["-9", &pid]).status().unwrap();
    wait_for("what is left to be said", || {
        w.screen(&pane)
            .contains(&format!("hive wake {A}"))
            .then_some(())
    });
    assert!(w.asleep(A));
    // A shell that works.
    w.tmux(&["send-keys", "-t", &pane, "echo still-$((40+2))", "Enter"]);
    wait_for("the shell", || {
        w.screen(&pane).contains("still-42").then_some(())
    });
    let list = w.ok(&["conversations", "--list"]);
    assert!(list
        .lines()
        .any(|l| l.contains("aaaaaaaa") && l.contains("asleep")));
    w.ok(&["wake", A]);
    assert_eq!(w.resumed(A).len(), 1);
}

#[test]
fn a_sleeping_child_is_out_and_not_filed_as_ended() {
    if no_tmux() {
        return;
    }
    let w = World::new("child");
    let pane = w.open(A);
    w.open(B);
    std::fs::write(
        w.root.join("home/.hive/cache/conversations.json"),
        json!({"conversations": {A: {"reports_to": B, "spawned_at": "2026-01-01T00:00:00Z",
            "parent": "proj"}}})
        .to_string(),
    )
    .unwrap();
    w.sleep(A, &pane);
    let kids = w.ok(&["children", "--id", B]);
    assert!(kids.contains("asleep"), "{kids}");
    // Without its view too.
    support::kill_server(&w.root.join("tmux"));
    let kids = w.ok(&["children", "--id", B]);
    assert!(kids.contains("asleep"), "{kids}");
    assert!(w.overlays()["conversations"][A]["ended_at"].is_null());
    assert!(!w.ok(&["inbox", "--id", B]).contains("WITHOUT"));
    // Closed by hand it has ended, and its manager is told.
    w.ok(&["close", "--id", A]);
    assert!(!w.asleep(A));
    assert!(!w.overlays()["conversations"][A]["ended_at"].is_null());
}

#[test]
fn closing_freezing_and_resuming_by_hand_end_the_sleep() {
    if no_tmux() {
        return;
    }
    let w = World::new("ends");
    let (a, b) = (w.open(A), w.open(B));
    w.sleep(A, &a);
    w.sleep(B, &b);
    w.ok(&["freeze", "--id", A, "--", "later"]);
    assert!(!w.asleep(A));
    assert!(w.read("home/.hive/cache/frozen.json").contains(A));
    w.ok(&["close", "--id", B]);
    assert!(!w.asleep(B));
    assert_eq!(w.tmux(&["list-panes", "-a"]), "", "both windows are gone");

    // Resumed without hive, while the overlay still has it asleep: it is awake, and its hook
    // takes the record away.
    let pane = w.open(B);
    w.edit_overlay(B, |o| {
        *o = json!({"asleep": {"at": "2026-12-30T10:00:00Z"}})
    });
    let list = w.ok(&["conversations", "--list"]);
    let row = list.lines().find(|l| l.contains("bbbbbbbb")).unwrap();
    assert!(!row.contains("asleep"), "{list}");
    let mut hook = w.cmd(env!("CARGO_BIN_EXE_hive"));
    let mut hook = hook
        .args(["hook", "UserPromptSubmit"])
        .env("TMUX_PANE", &pane)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write;
    let line = json!({"session_id": B, "cwd": w.root.join("proj")});
    writeln!(hook.stdin.take().unwrap(), "{line}").unwrap();
    assert!(hook.wait().unwrap().success());
    assert!(!w.asleep(B));
}

/// Another build writes the same file. One from before this feature keeps `asleep` as it read it
/// (the unit test in `common/asleep.rs` has its shape), and a later one may add to it.
#[test]
fn what_another_build_writes_beside_it_leaves_it_asleep() {
    if no_tmux() {
        return;
    }
    let w = World::new("older");
    let pane = w.open(A);
    w.sleep(A, &pane);
    w.edit_overlay(A, |o| {
        o["parent"] = json!("proj");
        o["stage"] = json!("now");
    });
    // A field of a build after this one, for the same reason.
    w.edit_overlay(A, |o| o["asleep"]["later"] = json!(1));
    let list = w.ok(&["conversations", "--list"]);
    assert!(list
        .lines()
        .any(|l| l.contains("aaaaaaaa") && l.contains("asleep")));
    w.ok(&["wake", A]);
    assert_eq!(w.resumed(A).len(), 1);
}

/// An error on Claude's side ends it at once: it is not awake then, and nothing is lost.
#[test]
fn a_claude_that_ends_as_it_starts_leaves_it_asleep() {
    if no_tmux() {
        return;
    }
    let w = World::new("dies");
    let pane = w.open(A);
    w.sleep(A, &pane);
    std::fs::write(w.root.join("dies"), "").unwrap();
    let out = w.fails(&["wake", A]);
    assert!(out.contains("still counts as asleep"), "{out}");
    assert!(w.asleep(A) && w.records(A).is_empty());
    assert!(w.screen(&pane).contains("No conversation found"));
    let log = w.read("home/.hive/cache/after-turn.log");
    assert!(log.contains("still counts as asleep"), "{log}");
    std::fs::remove_file(w.root.join("dies")).unwrap();
    w.ok(&["wake", A]);
    assert!(!w.asleep(A));
    assert_eq!(w.records(A).len(), 1);
}

#[test]
fn a_claude_resumed_by_hand_wins_over_the_view() {
    if no_tmux() {
        return;
    }
    let w = World::new("hand");
    let pane = w.open(A);
    w.sleep(A, &pane);
    let cwd = w.root.join("proj");
    let args = [
        "new-window",
        "-d",
        "-t",
        "=P proj",
        "-P",
        "-F",
        "#{pane_id}",
        "-c",
    ];
    let hand = w.tmux(&[&args[..], &[cwd.to_str().unwrap()]].concat());
    let resume = format!("claude --resume {A}");
    w.tmux(&["send-keys", "-t", &hand, &resume, "Enter"]);
    w.record(A);
    let list = w.ok(&["conversations", "--list"]);
    let row = list.lines().find(|l| l.contains("aaaaaaaa")).unwrap();
    assert!(!row.contains("asleep"), "{list}");
    // The view says where it runs, and starts no other.
    w.tmux(&["send-keys", "-t", &pane, "Enter"]);
    wait_for("the view to say it", || {
        w.screen(&pane).contains("awake already").then_some(())
    });
    assert_eq!(w.resumed(A).len(), 1);
    assert_eq!(w.records(A).len(), 1);
}

#[test]
fn it_wakes_under_the_profile_it_ran_under() {
    if no_tmux() {
        return;
    }
    let w = World::new("profile");
    let pane = w.open(A);
    w.sleep(A, &pane);
    // Another profile is the session's by now: this one still belongs to the default.
    let work = w.root.join("home/.claude-work");
    std::fs::create_dir_all(&work).unwrap();
    let work = work.to_str().unwrap();
    w.tmux(&[
        "set-environment",
        "-t",
        "=P proj",
        "CLAUDE_CONFIG_DIR",
        work,
    ]);
    w.ok(&["wake", A]);
    assert!(
        w.resumed(A)[0].starts_with("default|"),
        "{:?}",
        w.resumed(A)
    );

    // One of the other profile, in a session without it.
    w.tmux(&[
        "set-environment",
        "-t",
        "=P proj",
        "-r",
        "CLAUDE_CONFIG_DIR",
    ]);
    let cwd = w.root.join("proj");
    let env = format!("CLAUDE_CONFIG_DIR={work}");
    let args = [
        "new-window",
        "-d",
        "-t",
        "=P proj",
        "-P",
        "-F",
        "#{pane_id}",
        "-e",
        &env,
        "-c",
    ];
    let b = w.tmux(&[&args[..], &[cwd.to_str().unwrap()]].concat());
    let start = format!("claude --session-id {B}");
    w.tmux(&["send-keys", "-t", &b, &start, "Enter"]);
    wait_for("its input box", || {
        w.screen(&b).matches(RULE).nth(1).map(drop)
    });
    w.sleep(B, &b);
    w.ok(&["wake", B]);
    assert!(w.resumed(B)[0].starts_with(work), "{:?}", w.resumed(B));
}

/// `Ctrl+n` and `Ctrl+p` as a person presses them, over the list that the sidebar shows.
#[test]
fn the_cycle_keys_follow_the_sidebar_and_wake_nothing() {
    if no_tmux() {
        return;
    }
    const C: &str = "cccccccc-0000-4000-8000-000000000003";
    let mut w = World::new("keys");
    let (a, b) = (w.open(A), w.open(B));
    let run = format!("claude --session-id {C}");
    let c = ["new-session", "-d", "-s", "L lab", "-P", "-F", "#{pane_id}"];
    let c = w.tmux(&[&c[..], &["-c", w.root.to_str().unwrap(), &run]].concat());
    w.record(C);
    w.sleep(B, &b);
    // Each has one entry, which says when it was used: the fakes all started just now.
    for (id, dir, minutes) in [(A, "proj", 50), (B, "proj", 10), (C, "", 30)] {
        let at = (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
        let cwd = w.root.join(dir);
        let cwd = cwd.to_str().unwrap().trim_end_matches('/');
        let said = json!({"type": "user", "cwd": cwd, "sessionId": id, "timestamp": at,
            "message": {"role": "user", "content": "x"}});
        let t = format!("home/.claude/projects/{}/{id}.jsonl", cwd.replace('/', "-"));
        assert!(w.root.join(&t).exists(), "{t}");
        std::fs::write(w.root.join(t), format!("{said}\n")).unwrap();
    }
    w.start_web();
    // Also says where the dashboard is.
    w.auto_sleep("off");

    // The panes, by last use.
    let recent = || {
        let list: Value =
            serde_json::from_str(&w.http("GET", "/api/active", "")).unwrap_or_default();
        let rows = list.as_array().into_iter().flatten();
        let mut rows: Vec<_> = rows
            .flat_map(|s| s["windows"].as_array().cloned().unwrap_or_default())
            .map(|r| (r["recent_rank"].as_u64(), r["pane_id"].to_string()))
            .collect();
        rows.sort();
        let ids = rows.iter().map(|(_, pane)| pane.trim_matches('"'));
        ids.collect::<Vec<_>>().join(" ")
    };
    let by_use = format!("{b} {c} {a}");
    wait_for("the three rows", || (recent() == by_use).then_some(()));

    for (key, command) in [("C-n", "cycle-next"), ("C-p", "cycle-prev")] {
        let run = format!(
            "'{}' {command} --pane #{{pane_id}}",
            env!("CARGO_BIN_EXE_hive")
        );
        w.tmux(&["bind-key", "-n", key, "run-shell", &run]);
    }
    // The person's terminal: a pane of a session that no list shows.
    let client = "env -u TMUX tmux attach -t '=P proj'";
    w.tmux(&["new-session", "-d", "-s", "__hive_view_person", client]);
    let looks = || w.tmux(&["list-clients", "-F", "#{pane_id}"]);
    wait_for("the client", || (!looks().is_empty()).then_some(()));
    let go = |pane: &str| w.tmux(&["switch-client", "-t", pane]);
    let press = |keys: &[&str], to: &str, what: &str| {
        w.tmux(&[&["send-keys", "-t", "=__hive_view_person:"][..], keys].concat());
        let t = Instant::now();
        while looks() != to {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "{what}: on {}, recent {}",
                looks(),
                recent()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let sidebar = |text: &str| {
        std::fs::write(w.root.join("home/.hive/cache/sidebar.json"), text).unwrap();
    };

    // No sidebar yet: one stop for each session, at the window it was left on.
    go(&a);
    press(&["C-n"], &c, "no sidebar");
    press(&["C-n"], &a, "no sidebar, around");
    sidebar("{broken");
    press(&["C-n"], &c, "a file that can't be read");

    // By last use: B, C, A.
    sidebar(r#"{"view": "live", "recent_view": true}"#);
    press(&["C-n"], &a, "recent");
    press(&["C-n"], &b, "recent, around the end to one that sleeps");
    press(&["C-p"], &a, "recent, back around");
    press(&["C-p"], &c, "recent, up");
    press(&["C-n", "C-n"], &b, "two at once");
    sidebar(r#"{"view": "live", "recent_view": true, "hide_asleep": true}"#);
    press(
        &["C-n"],
        &c,
        "from one that only stays because it is on screen",
    );
    press(&["C-n"], &a, "hide sleeping");
    press(&["C-n"], &c, "around, over the one that is hidden");

    // By project: lab, then the two windows of proj.
    sidebar(r#"{"view": "live"}"#);
    press(&["C-n"], &a, "live");
    press(&["C-n"], &b, "live, the other window of the session");
    press(&["C-n"], &c, "live, around the end");
    sidebar(r#"{"view": "projects", "expanded": ["proj"]}"#);
    press(&["C-n"], &a, "projects, from a closed one");
    press(&["C-n"], &b, "projects");
    press(&["C-n"], &a, "projects, over the closed one");

    sidebar(r#"{"view": "projects", "expanded": []}"#);
    w.tmux(&["send-keys", "-t", "=__hive_view_person:", "C-n"]);
    wait_for("why nothing moved", || {
        let s = w.screen("=__hive_view_person:");
        s.contains("no other conversation to go to").then_some(())
    });
    assert_eq!(looks(), a, "every project is closed");

    // B, C, A again, without C.
    sidebar(r#"{"view": "live", "recent_view": true}"#);
    let skipped = w.root.join("home/.hive/cache/skipped.txt");
    std::fs::write(&skipped, "L lab\n").unwrap();
    press(&["C-p"], &b, "recent, over a skipped one");
    std::fs::remove_file(&skipped).unwrap();

    assert!(w.asleep(B) && w.resumed(B).is_empty(), "a visit woke it");
    std::fs::write(w.root.join("home/.hive/config.toml"), "[web]\nport = 1\n").unwrap();
    press(&["C-n"], &c, "no dashboard");
}

/// What is on the sidebar's screen is in the file that the cycle keys read: when it opens, and
/// after each change of the view or of what is open there.
#[test]
fn an_open_sidebar_saves_what_the_cycle_keys_go_by() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("bar");
    w.open(A);
    w.start_web();
    w.auto_sleep("off");
    let bar = format!("'{}' sidebar", env!("CARGO_BIN_EXE_hive"));
    let size = ["-x", "44", "-y", "40"];
    w.tmux(
        &[
            &["new-session", "-d", "-s", "__hive_view_bar"][..],
            &size,
            &[&bar],
        ]
        .concat(),
    );
    let saved = |view: &str, open: Value| {
        wait_for(&format!("{view} with {open} open"), || {
            let p: Value = serde_json::from_str(&w.read("home/.hive/cache/sidebar.json")).ok()?;
            (p["view"] == view && p["expanded"] == open).then_some(())
        });
    };
    let screen = |what: &str| {
        wait_for(what, || {
            let s = w.screen("=__hive_view_bar:");
            s.contains(what).then_some(())
        });
    };
    let press = |key: &str| w.tmux(&["send-keys", "-t", "=__hive_view_bar:", key]);
    saved("live", json!([]));
    screen("PROJ");
    press("p");
    saved("projects", json!([]));
    screen("1 project");
    press("Enter");
    saved("projects", json!(["proj"]));
    press("Enter");
    saved("projects", json!([]));
}

/// The pages: nothing is typed into the view, Wake loads Claude, and an old page's second Wake
/// starts no other.
#[test]
fn the_dashboard_wakes_it_once_and_types_nothing_into_the_view() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("web");
    let (a, b) = (w.open(A), w.open(B));
    w.sleep(A, &a);
    w.sleep(B, &b);
    w.start_web();
    wait_for("the dashboard to list it", || {
        w.http("GET", "/api/active", "").contains(A).then_some(())
    });
    for (path, mode) in [("/api/send", ""), ("/api/todo-dispatch", "send")] {
        let body = json!({"session": "P proj", "window": a, "text": "hello", "mode": mode});
        let said = w.post(path, body);
        assert!(said.contains("it is asleep"), "{path}: {said}");
    }
    assert!(w.asleep(A) && w.resumed(A).is_empty());
    for _ in 0..2 {
        let said = w.post("/api/resume", json!({"id": A}));
        assert!(said.contains(r#""ok":true"#), "{said}");
    }
    assert_eq!(w.resumed(A).len(), 1);
    assert_eq!(w.tmux(&["list-panes", "-a"]).lines().count(), 2);
    let sent = w.post(
        "/api/send",
        json!({"session": "P proj", "window": a, "text": "hello"}),
    );
    assert!(sent.contains(r#""ok":true"#), "{sent}");
    // The session is killed from a page: that is no reboot.
    assert!(w.asleep(B));
    w.post("/api/kill-session", json!({"session": "P proj"}));
    wait_for("the sleep to end", || (!w.asleep(B)).then_some(()));
}

/// After a reboot the recovery screen offers it, and brings back its view, not Claude.
#[test]
fn the_recovery_screen_brings_the_view_back() {
    if no_tmux() {
        return;
    }
    let w = World::new("recover");
    let pane = w.open(A);
    w.sleep(A, &pane);
    support::kill_server(&w.root.join("tmux"));
    w.open_tui();
    wait_for("the recovery screen", || {
        w.screen("=tui:").contains("Enter recover 1").then_some(())
    });
    w.tmux(&["send-keys", "-t", "=tui:", "Enter"]);
    wait_for("the view", || {
        w.screen("=P proj:")
            .contains("Enter loads Claude")
            .then_some(())
    });
    assert!(w.asleep(A) && w.resumed(A).is_empty());
    w.tmux(&["send-keys", "-t", "=P proj:", "Enter"]);
    wait_for("the sleep to end", || (!w.asleep(A)).then_some(()));
    assert_eq!(w.resumed(A).len(), 1);
}

/// Everything hive keeps on a conversation is the same after a sleep, a reboot and a wake: a
/// manager and its child, their modes, what is on their overlays, and their messages, read and
/// not. One that was awake comes back beside it, as before there was sleep.
#[test]
fn what_hive_keeps_on_it_survives_a_sleep_a_reboot_and_a_wake() {
    if no_tmux() {
        return;
    }
    let w = World::new("keeps");
    std::fs::write(w.root.join("hooks"), "").unwrap();
    let proj = w.root.join("proj");
    let overlays = json!({"conversations": {
        A: {"mode": "orchestrator", "parent": "proj", "pinned": true, "model": "opus"},
        B: {
            "mode": "ship", "reports_to": A, "spawned_at": "2026-01-01T00:00:00Z",
            "spawn": {"cwd": proj, "base": "main"}, "parent": "proj", "forked_from": A,
            "note": "a label", "notes": "line one\nline two", "pinned": true,
            "notify_override": true, "model": "opus", "effort": "high",
            "permission_mode": "plan", "stage": "now", "stage_at": "2026-01-01T00:00:00Z",
            "of_a_later_build": {"x": 1}
        }
    }});
    let file = w.root.join("home/.hive/cache/conversations.json");
    std::fs::write(file, overlays.to_string()).unwrap();
    w.open(A);
    let pane = w.open(B);
    w.msg(A, B, "the first");
    wait_for("the first message", || (w.pointers(B) == 1).then_some(()));
    // The pointer is in the transcript a moment before that is on record.
    let inbox = || w.read(&format!("home/.hive/cache/inbox/{B}.state.json"));
    wait_for("it to be on record", || {
        inbox().contains("\"notified\":1").then_some(())
    });
    assert!(w.as_conversation(B, &["inbox"]).contains("the first"));
    w.msg(A, B, "the second");
    wait_for("the second message", || (w.pointers(B) == 2).then_some(()));
    wait_for("it to be on record", || {
        inbox().contains("\"notified\":2").then_some(())
    });
    w.open_tui();
    wait_for("the list of what is open", || {
        let open = w.read("home/.hive/cache/open-windows.json");
        (open.contains(A) && open.contains(B)).then_some(())
    });

    let before = w.overlays()["conversations"].clone();
    assert_eq!(before[B]["mode_injected"], "ship");
    let (mail, told) = (inbox(), w.read("told").len());
    // The same, `asleep` aside.
    let same = |when: &str| {
        let mut now = w.overlays()["conversations"].clone();
        now[B].as_object_mut().unwrap().remove("asleep");
        assert_eq!(now, before, "{when}");
    };
    w.sleep(B, &pane);
    same("asleep");
    assert_eq!(inbox(), mail);
    let kids = w.ok(&["children", "--id", A]);
    assert!(kids.contains("asleep"), "{kids}");

    support::kill_server(&w.root.join("tmux"));
    wait_for("both to end", || {
        (w.records(A).is_empty() && w.records(B).is_empty()).then_some(())
    });
    same("after the reboot");
    // One that comes now starts nothing: a Claude on its own would be all there is to reopen.
    w.msg(A, B, "the third");
    let held = w.ok(&["deliver", B]);
    assert!(held.contains("until its window is back"), "{held}");
    assert!(w.asleep(B) && w.resumed(B).is_empty());
    let open = w.read("home/.hive/cache/open-windows.json");
    assert!(open.contains(A) && open.contains(B), "{open}");

    // Both come back: the manager with its Claude, the child asleep, until what waits for it
    // wakes it.
    w.open_tui();
    wait_for("the recovery screen", || {
        w.screen("=tui:").contains("Enter recover 2").then_some(())
    });
    w.tmux(&["send-keys", "-t", "=tui:", "Enter"]);
    w.record(A);
    wait_for("the third message", || (w.pointers(B) == 3).then_some(()));
    assert_eq!((w.resumed(A).len(), w.resumed(B).len()), (1, 1));
    assert!(!w.asleep(B));
    same("awake again");
    // It is told its mode again, and its manager too.
    let told = w.read("told").split_off(told);
    for mode in ["hive: ship mode is ON", "hive: orchestrator mode is ON"] {
        assert_eq!(told.matches(mode).count(), 1, "{mode}: {told}");
    }
    // What it had read stays read, and the rest is there.
    let news = w.as_conversation(B, &["inbox"]);
    assert!(!news.contains("the first"), "{news}");
    assert!(
        news.contains("the second") && news.contains("the third"),
        "{news}"
    );
    // Its report still reaches its manager, asleep by then.
    w.ok(&["sleep", A]);
    w.as_conversation(B, &["report", "--", "all done"]);
    wait_for("the manager to wake", || (!w.asleep(A)).then_some(()));
    let news = w.as_conversation(A, &["inbox"]);
    assert!(news.contains("all done"), "{news}");
    assert_eq!(w.overlays()["conversations"][A]["mode"], "orchestrator");
}

/// `hive wait` keeps the tab: its Claude ends, and comes back when what it waits for is there,
/// not with the first message.
#[test]
fn a_manager_that_waits_sleeps_in_its_tab_until_all_are_done() {
    if no_tmux() {
        return;
    }
    const C: &str = "cccccccc-0000-4000-8000-000000000003";
    let w = World::new("wait");
    let pane = w.open(A);
    w.open(B);
    w.open(C);
    w.spawned(&[B, C]);
    // Its Claude can't go now: it stays awake, and does not wait.
    let wait = ["wait", "--all", "--id", A, "--now"];
    w.set(A, "status", json!("busy"));
    let out = w.ok(&wait);
    assert!(
        out.contains("it is working") && out.contains("does not wait"),
        "{out}"
    );
    assert!(w.overlays()["conversations"][A]["wait"].is_null() && !w.asleep(A));
    w.set(A, "status", json!("idle"));

    let out = w.ok(&wait);
    assert!(out.contains("sleeps — waiting (--all)"), "{out}");
    wait_for("the view", || {
        w.screen(&pane)
            .contains("wakes when all it spawned are done")
            .then_some(())
    });
    assert!(w.asleep(A) && w.records(A).is_empty());
    assert!(!w.read("home/.hive/cache/frozen.json").contains(A));
    let kids = w.ok(&["children", "--id", A]);
    assert!(kids.contains("stopped, waiting (--all) for"), "{kids}");

    // One of two, and word from the other: both are kept.
    w.as_conversation(B, &["report", "--", "the first is done"]);
    w.msg(C, A, "half way");
    let held = w.ok(&["deliver", A]);
    assert!(held.contains("kept for when its wait is met"), "{held}");
    assert!(w.asleep(A) && w.resumed(A).is_empty());
    w.as_conversation(C, &["report", "--", "the second is done"]);
    wait_for("it to wake", || (!w.asleep(A)).then_some(()));
    wait_for("the pointer", || (w.pointers(A) == 1).then_some(()));
    assert_eq!(w.resumed(A).len(), 1);
    assert_eq!(
        w.tmux(&["list-panes", "-t", &pane, "-F", "#{pane_id}"]),
        pane
    );
    assert!(w.overlays()["conversations"][A]["wait"].is_null());
    let news = w.as_conversation(A, &["inbox"]);
    for said in ["the first is done", "half way", "the second is done"] {
        assert!(news.contains(said), "{news}");
    }
}

/// What ends a sleep also ends the wait it was for, and asking twice changes nothing.
#[test]
fn the_wait_of_a_sleeping_manager_ends_with_its_sleep() {
    if no_tmux() {
        return;
    }
    let w = World::new("ends2");
    let pane = w.open(A);
    w.open(B);
    w.spawned(&[B]);
    let wait = ["wait", "--all", "--id", A, "--now"];
    let on_record = || w.overlays()["conversations"][A]["wait"].clone();
    w.ok(&wait);
    let before = on_record();
    assert_eq!(before["armed"], true);
    // Until the view's process is there, its window runs nothing that hive knows.
    wait_for("the view", || {
        w.screen(&pane).contains("Enter loads Claude").then_some(())
    });
    let said = w.fails(&wait);
    assert!(said.contains("asleep already"), "{said}");
    assert_eq!(on_record(), before);
    // Frozen by hand it is set aside: the report does not bring it back.
    w.ok(&["freeze", "--id", A, "--", "later"]);
    assert!(on_record().is_null() && !w.asleep(A));
    w.as_conversation(B, &["report", "--", "done"]);
    w.ok(&["deliver", A]);
    assert!(w.resumed(A).is_empty());
    assert!(w.read("home/.hive/cache/frozen.json").contains(A));

    // One that an older hive froze for its wait is still thawed when that is met.
    w.edit_overlay(A, |o| o["wait"] = before.clone());
    assert!(w.ok(&["deliver", A]).contains("it runs in"));
    w.record(A);
    assert_eq!(w.resumed(A).len(), 1);
    assert!(on_record().is_null());
    assert!(!w.read("home/.hive/cache/frozen.json").contains(A));
}

/// After a reboot its wait is met, and it still leaves the list of what to reopen alone.
#[test]
fn a_waiting_manager_is_not_woken_before_anything_is_open_after_a_reboot() {
    if no_tmux() {
        return;
    }
    let w = World::new("wboot");
    w.open(A);
    w.open(B);
    w.spawned(&[B]);
    w.ok(&["wait", "--all", "--id", A, "--now"]);
    support::kill_server(&w.root.join("tmux"));
    // With nothing new in its inbox: its child is lost.
    w.ok(&["deliver", A]);
    assert!(w.asleep(A) && w.resumed(A).is_empty());
    w.open(B);
    w.as_conversation(B, &["report", "--", "done"]);
    wait_for("it to wake", || (!w.asleep(A)).then_some(()));
    assert_eq!(w.resumed(A).len(), 1);
}

/// The dashboard puts one to sleep whose cache is cold, and leaves alone what is warm, pinned,
/// in front of a person, or would lose something. In log mode it only writes that down.
#[test]
fn a_conversation_nobody_uses_is_put_to_sleep_when_the_config_says_so() {
    if no_tmux() {
        return;
    }
    const C: &str = "cccccccc-0000-4000-8000-000000000003";
    const D: &str = "dddddddd-0000-4000-8000-000000000004";
    const E: &str = "eeeeeeee-0000-4000-8000-000000000005";
    const F: &str = "ffffffff-0000-4000-8000-000000000006";
    let mut w = World::new("auto");
    let panes: Vec<String> = [A, B, C, D, E, F].iter().map(|id| w.open(id)).collect();
    for id in [A, C, D, E, F] {
        w.cold(id);
    }
    w.draft(&panes[3]);
    // F has a wakeup to come as well. Without a time it counts as this run's, and not as use.
    w.draft(&panes[5]);
    let soon = chrono::Utc::now().timestamp_millis() + 600_000;
    w.add(
        F,
        &[
            json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": "t", "name": "ScheduleWakeup", "input": {}}]}}),
            json!({"type": "user", "toolUseResult": {"scheduledFor": soon}, "message": {
                "content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]}}),
        ],
    );
    // C also stopped for a `hive wait`.
    let wait = json!({"mode": "all", "at": "2026-01-01T00:00:00Z", "baseline": 0, "armed": true});
    let all = json!({"conversations": {C: {"pinned": true, "wait": wait}}});
    let file = w.root.join("home/.hive/cache/conversations.json");
    std::fs::write(file, all.to_string()).unwrap();
    // Someone looks at E.
    w.tmux(&["select-window", "-t", &panes[4]]);
    let client = "env -u TMUX tmux attach -t '=P proj'";
    w.tmux(&["new-session", "-d", "-s", "person", client]);
    wait_for("the client", || {
        w.tmux(&["list-clients", "-F", "#{session_name}"])
            .contains("P proj")
            .then_some(())
    });
    let log = |w: &World| w.read("home/.hive/cache/auto-sleep.log");
    let draft = format!("{} stays awake (its input box holds a draft)", &D[..8]);

    w.auto_sleep("log");
    let dry = w.ok(&["sleep", "--dry-run"]);
    assert!(dry.starts_with("1 of 6 would sleep"), "{dry}");
    let (sleepers, awake) = dry.split_once("The others").unwrap();
    assert!(sleepers.contains(&A[..8]), "{dry}");
    for why in [
        "it is pinned",
        "not known",
        "holds a draft",
        "on your screen",
    ] {
        assert!(awake.contains(why), "{why}: {dry}");
    }
    let unknown = "Not known: who was on your screen";
    assert!(dry.contains(unknown), "{dry}");
    w.start_web();
    let would = format!("{} would sleep", &A[..8]);
    wait_for("the log", || {
        (log(&w).contains(&would) && log(&w).contains(&draft)).then_some(())
    });
    assert!(!w.asleep(A));
    assert_eq!(w.records(A).len(), 1);

    // The lists say what holds D back, and nothing of the others: warm, pinned, on a screen,
    // or about to sleep.
    let row = |w: &World, id: &str| -> Value {
        let list: Value = serde_json::from_str(&w.http("GET", "/api/active", "")).unwrap();
        let sessions = list.as_array().unwrap().iter();
        let mut windows = sessions.flat_map(|s| s["windows"].as_array().unwrap().clone());
        windows.find(|x| x["session_id"] == id).unwrap()
    };
    let kept = |w: &World, id: &str| row(w, id)["kept_awake"].clone();
    wait_for("the mark", || (kept(&w, D)["draft"] == true).then_some(()));
    assert_eq!(kept(&w, D)["why"], "unsent draft");
    // The wakeup is found first, and does not hide the draft.
    wait_for("both", || (kept(&w, F)["draft"] == true).then_some(()));
    let why = kept(&w, F)["why"].to_string();
    assert!(
        why.contains("a wakeup is scheduled") && why.contains("; unsent draft"),
        "{why}"
    );
    for id in [A, B, C, E] {
        assert!(kept(&w, id).is_null(), "{id}");
    }
    // Recent: the wakeup and the wait make theirs active, a draft doesn't. Another thread finds it.
    wait_for("the wakeup", || {
        (row(&w, F)["recent_group"] == 0).then_some(())
    });
    for (id, active) in [(F, true), (C, true), (D, false), (A, false)] {
        let row = row(&w, id);
        assert_eq!(row["recent_group"] == 0, active, "{row}");
    }
    let why = |w: &World, id: &str| row(w, id)["active_why"][0].as_str().map(str::to_string);
    assert!(why(&w, F).unwrap().starts_with("wakes "));
    assert_eq!(why(&w, C).as_deref(), Some("waiting for a report"));
    assert_eq!(why(&w, D), None);
    // Someone looks at D instead: the mark goes, the reason stays. E was on the screen.
    w.auto_sleep("log");
    w.tmux(&["select-window", "-t", &panes[3]]);
    wait_for("the mark to go", || {
        kept(&w, D)["draft"].is_null().then_some(())
    });
    assert_eq!(kept(&w, D)["why"], "unsent draft");
    let dry = w.ok(&["sleep", "--dry-run"]);
    assert!(dry.contains("it was on your screen 0m ago"), "{dry}");
    assert!(!dry.contains(unknown), "{dry}");
    // What the draft says is nowhere.
    for said in [w.http("GET", "/api/active", ""), log(&w), dry] {
        assert!(!said.contains("half a thought"), "{said}");
    }
    w.tmux(&["select-window", "-t", &panes[4]]);

    // Turned on. A pass comes once a minute, so the dashboard is started again.
    w.auto_sleep("on");
    w.restart_web();
    wait_for("it to sleep", || w.asleep(A).then_some(()));
    wait_for("the log", || {
        let l = log(&w);
        (l.contains("sleeps: ") && l.matches(&draft).count() == 2).then_some(())
    });
    for id in [B, C, D, E, F] {
        assert!(!w.asleep(id), "{id}: {}", log(&w));
        assert_eq!(w.records(id).len(), 1);
    }
    // Used again: what was seen is over.
    wait_for("the mark", || (kept(&w, D)["draft"] == true).then_some(()));
    let now = chrono::Utc::now().to_rfc3339();
    w.add(
        D,
        &[json!({"type": "user", "timestamp": now, "message": {"role": "user", "content": "go"}})],
    );
    wait_for("it to go", || kept(&w, D).is_null().then_some(()));
}

/// The Recent view says when it wakes as soon as its turn ended: without automatic sleep, and for
/// one that was used a moment ago.
#[test]
fn a_pending_wakeup_makes_its_row_active_until_it_is_called_off() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("timer");
    w.open(A);
    w.start_web();
    let row = |w: &World| -> Value {
        let list: Value = serde_json::from_str(&w.http("GET", "/api/active", "")).unwrap();
        list[0]["windows"][0].clone()
    };
    wait_for("the row", || (row(&w)["recent_group"] == 1).then_some(()));
    let call = |id: &str, result: Value| {
        let now = chrono::Utc::now().to_rfc3339();
        w.add(
            A,
            &[
                json!({"type": "assistant", "timestamp": now, "message": {"content": [
                    {"type": "tool_use", "id": id, "name": "ScheduleWakeup", "input": {}}]}}),
                json!({"type": "user", "timestamp": now, "toolUseResult": result, "message": {
                    "content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}}),
            ],
        );
    };
    let at = chrono::Local::now() + chrono::Duration::minutes(20);
    call("t1", json!({"scheduledFor": at.timestamp_millis()}));
    wait_for("the wakeup", || {
        (row(&w)["recent_group"] == 0).then_some(())
    });
    let said = row(&w)["active_why"][0].as_str().unwrap().to_string();
    let time = at.format("%H:%M").to_string();
    assert!(
        said.starts_with("wakes ") && said.ends_with(&time),
        "{said}"
    );
    assert!(row(&w)["kept_awake"].is_null());
    call("t2", json!({"scheduledFor": 0, "stopped": true}));
    wait_for("it to go", || (row(&w)["recent_group"] == 1).then_some(()));
    assert!(row(&w)["active_why"].is_null());
}

/// Its manager waits for all it spawned, and the child went quiet: nothing would wake either.
#[test]
fn a_waiting_manager_is_told_once_of_a_child_that_sleeps_without_a_report() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("quiet");
    w.open(A);
    let pane = w.open(B);
    w.cold(B);
    w.spawned(&[B]);
    let wait = ["wait", "--all", "--id", A, "--now"];
    assert!(w.ok(&wait).contains("sleeps — waiting"));
    w.auto_sleep("on");
    w.start_web();
    wait_for("the child to sleep", || w.asleep(B).then_some(()));
    wait_for("the manager to wake", || (!w.asleep(A)).then_some(()));
    let news = w.as_conversation(A, &["inbox"]);
    assert!(news.contains("went quiet WITHOUT reporting"), "{news}");
    // It has not ended: it is still out, and a message wakes it.
    assert!(w.overlays()["conversations"][B]["ended_at"].is_null());
    let told = |w: &World| {
        let inbox = w.read(&format!("home/.hive/cache/inbox/{A}.jsonl"));
        inbox.matches("went quiet").count()
    };
    assert_eq!(told(&w), 1);

    // It waits again, and another pass runs: C is there to see that it did.
    const C: &str = "cccccccc-0000-4000-8000-000000000003";
    assert!(w.ok(&wait).contains("sleeps — waiting"));
    w.open(C);
    w.cold(C);
    w.restart_web();
    wait_for("the next pass", || w.asleep(C).then_some(()));
    std::thread::sleep(Duration::from_secs(3));
    assert!(w.asleep(A) && w.asleep(B));
    assert_eq!(told(&w), 1);

    // Awake and asleep once more: that is news.
    w.ok(&["wake", B]);
    w.sleep(B, &pane);
    w.restart_web();
    wait_for("the manager to wake", || (!w.asleep(A)).then_some(()));
    assert_eq!(told(&w), 2);
}

/// Claude's prompts are in its transcript to the millisecond, the fake's to the second.
fn next_second() {
    std::thread::sleep(Duration::from_millis(1100));
}

/// Report, sleep, more work, report, sleep: and its row is folded away whenever it is finished.
#[test]
fn a_child_sleeps_after_each_report_and_a_follow_up_wakes_it() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("fin");
    w.open(A);
    let pane = w.open(B);
    w.spawned(&[B]);
    w.start_web();
    wait_for("its row", || (!w.row(B).is_null()).then_some(()));
    next_second();
    let said = w.in_its_turn(B, &pane, &["report", "--", "PR #7: done"]);
    assert!(said.contains("You sleep once it ends"), "{said}");
    std::thread::sleep(Duration::from_secs(1));
    assert!(!w.asleep(B), "its turn is still running");
    assert!(w.row(B)["finished"].is_null());
    w.set(B, "status", json!("idle"));
    wait_for("it to sleep", || w.asleep(B).then_some(()));
    let fold = json!({"manager": A, "project": "proj"});
    wait_for("the fold", || (w.row(B)["finished"] == fold).then_some(()));
    // The end of that turn is no ping, or it would never be folded.
    assert_eq!(w.row(B)["unseen"], false);
    assert!(w.row(A)["finished"].is_null());
    let kids = w.ok(&["children", "--id", A]);
    assert!(
        kids.contains("asleep (a message wakes it)") && kids.contains("reported"),
        "{kids}"
    );
    // Done for a manager that waits for all.
    w.as_conversation(A, &["inbox"]);
    let done = w.ok(&["wait", "--all", "--id", A, "--now"]);
    assert!(done.contains("already reported or ended"), "{done}");

    // More work: with its context, in the same window.
    next_second();
    w.msg(A, B, "one more thing");
    wait_for("the pointer", || (w.pointers(B) == 1).then_some(()));
    assert!(!w.asleep(B));
    assert_eq!(w.resumed(B).len(), 1);
    wait_for("its row to be back", || {
        let r = w.row(B);
        (r["asleep"].is_null() && r["finished"].is_null()).then_some(())
    });
    assert!(w.as_conversation(B, &["inbox"]).contains("one more thing"));
    // Asleep without another report it stays a row: it was given something.
    w.ok(&["sleep", B]);
    wait_for("its view", || (!w.row(B)["asleep"].is_null()).then_some(()));
    std::thread::sleep(Duration::from_millis(1500));
    assert!(w.row(B)["finished"].is_null(), "{}", w.row(B));
    w.ok(&["wake", B]);
    next_second();
    w.in_its_turn(B, &pane, &["report", "--", "that too"]);
    w.set(B, "status", json!("idle"));
    wait_for("it to sleep again", || w.asleep(B).then_some(()));
    wait_for("the fold", || (w.row(B)["finished"] == fold).then_some(()));
    let news = w.as_conversation(A, &["inbox", "--all"]);
    assert!(
        news.contains("PR #7: done") && news.contains("that too"),
        "{news}"
    );
    // A look at it changes nothing: Enter, and asleep again without a word.
    w.ok(&["wake", B]);
    wait_for("its row", || w.row(B)["asleep"].is_null().then_some(()));
    assert!(w.row(B)["finished"].is_null());
    w.ok(&["sleep", B]);
    wait_for("the fold", || (w.row(B)["finished"] == fold).then_some(()));
}

/// What keeps it awake at the end of that turn, and that it is not in anyone's way.
#[test]
fn a_child_that_reported_stays_awake_when_something_would_be_lost() {
    if no_tmux() {
        return;
    }
    const C: &str = "cccccccc-0000-4000-8000-000000000003";
    const D: &str = "dddddddd-0000-4000-8000-000000000004";
    const E: &str = "eeeeeeee-0000-4000-8000-000000000005";
    let w = World::new("finst");
    w.open(A);
    let panes = [B, C, D, E].map(|id| w.open(id));
    w.spawned(&[B, C, D, E]);
    w.edit_overlay(C, |o| o["pinned"] = json!(true));
    // Someone looks at D. E asks something in the same turn, and waits for the answer.
    w.tmux(&["select-window", "-t", &panes[2]]);
    let client = "env -u TMUX tmux attach -t '=P proj'";
    w.tmux(&["new-session", "-d", "-s", "person", client]);
    wait_for("the client", || {
        let on = w.tmux(&["list-clients", "-F", "#{session_name}"]);
        on.contains("P proj").then_some(())
    });
    for (id, pane) in [B, C, D, E].iter().zip(&panes) {
        w.in_its_turn(id, pane, &["report", "--", "done"]);
    }
    w.in_its_turn(E, &panes[3], &["msg", "parent", "--wait", "--", "and now?"]);
    // B's work goes on in the background.
    w.set(B, "status", json!("shell"));
    for id in [C, D, E] {
        w.set(id, "status", json!("idle"));
    }
    for (id, why) in [
        (B, "stays awake: it has work running in the background"),
        (C, "stays awake: it is pinned"),
        (D, "stays awake"),
    ] {
        let line = format!("{} {why}", &id[..8]);
        wait_for(&line, || w.log().contains(&line).then_some(()));
        assert!(!w.asleep(id), "{}", w.log());
    }
    assert!(w.log().contains("it is on a screen"), "{}", w.log());
    wait_for("the wait", || w.asleep(E).then_some(()));
    let wait = &w.overlays()["conversations"][E]["wait"];
    assert_eq!(
        (&wait["mode"], &wait["armed"]),
        (&json!("reply"), &json!(true)),
        "{}",
        w.log()
    );
    // From elsewhere, no turn of its own ends.
    let said = w.as_conversation(A, &["report", "--id", B, "--", "for it"]);
    assert!(!said.contains("You sleep"), "{said}");
}

/// A brief can still say that it closes: both steps run at the end of the same turn.
#[test]
fn a_child_that_reports_and_closes_itself_is_closed() {
    if no_tmux() {
        return;
    }
    let w = World::new("fincl");
    w.open(A);
    let pane = w.open(B);
    w.spawned(&[B]);
    w.in_its_turn(B, &pane, &["report", "--", "done"]);
    w.in_its_turn(B, &pane, &["close"]);
    w.set(B, "status", json!("idle"));
    wait_for("both steps", || {
        (w.log().matches("turn ended").count() == 2).then_some(())
    });
    let t = Instant::now();
    let there = || w.tmux(&["list-panes", "-a", "-F", "#{pane_id}"]);
    while there().lines().any(|p| p == pane) {
        assert!(t.elapsed() < Duration::from_secs(20), "{}", w.log());
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_secs(1));
    assert!(!w.asleep(B), "{}", w.log());
    assert!(w.records(B).is_empty());

    // A message to it is kept, and that is said. So for one that is set aside.
    let to = |id: &str| w.as_conversation(A, &["msg", id, "--", "one more thing"]);
    let said = to(B);
    assert!(
        said.contains("CLOSED") && said.contains("only filed"),
        "{said}"
    );
    assert!(said.contains(&format!("hive link {}", &B[..8])), "{said}");
    assert!(w.resumed(B).is_empty());
    const C: &str = "cccccccc-0000-4000-8000-000000000003";
    w.open(C);
    assert!(!to(C).contains("only filed"));
    w.ok(&["sleep", C]);
    assert!(!to(C).contains("only filed"), "a message wakes it");
    wait_for("it to wake", || (!w.asleep(C)).then_some(()));
    w.ok(&["freeze", "--id", C]);
    let said = to(C);
    let state =
        || w.read("home/.hive/cache/frozen.json") + &w.overlays()["conversations"][C].to_string();
    assert!(said.contains("FROZEN"), "{said}\n{}\n{}", w.log(), state());
}

/// A report to a manager that sleeps too wakes that one, and only that one.
#[test]
fn a_child_sleeps_while_its_report_wakes_its_manager() {
    if no_tmux() {
        return;
    }
    let w = World::new("finmg");
    w.open(A);
    let pane = w.open(B);
    w.spawned(&[B]);
    assert!(w
        .ok(&["wait", "--all", "--id", A, "--now"])
        .contains("sleeps — waiting"));
    w.in_its_turn(B, &pane, &["report", "--", "all done"]);
    w.set(B, "status", json!("idle"));
    wait_for("the child to sleep", || w.asleep(B).then_some(()));
    wait_for("the manager to wake", || (!w.asleep(A)).then_some(()));
    wait_for("the pointer", || {
        let t = std::fs::read_to_string(w.transcript(A)).unwrap();
        t.contains("[hive report]").then_some(())
    });
    assert!(w.as_conversation(A, &["inbox"]).contains("all done"));
    assert!(w.asleep(B) && w.resumed(B).is_empty());
    // Its manager asks for more, and waits for the answer: both have slept by then.
    w.ok(&["sleep", A]);
    next_second();
    w.msg(A, B, "one more thing");
    wait_for("the pointer", || (w.pointers(B) == 1).then_some(()));
    assert!(w.asleep(A) && !w.asleep(B));
}

/// A child of `hive ask` closes once it is finished for long enough. One with a worktree, one
/// that has something open, and one that did not report stay.
#[test]
fn a_finished_child_without_a_worktree_closes_by_itself() {
    if no_tmux() {
        return;
    }
    const C: &str = "cccccccc-0000-4000-8000-000000000003";
    const D: &str = "dddddddd-0000-4000-8000-000000000004";
    const E: &str = "eeeeeeee-0000-4000-8000-000000000005";
    const F: &str = "ffffffff-0000-4000-8000-000000000006";
    let mut w = World::new("findy");
    w.open(A);
    let kids = [B, C, D, E, F];
    let panes = kids.map(|id| w.open(id));
    w.spawned(&kids);
    for id in [B, D, E, F] {
        w.edit_overlay(id, |o| o["shared_checkout"] = json!(true));
    }
    w.edit_overlay(E, |o| o["pinned"] = json!(true));
    next_second();
    for id in [B, C, E, F] {
        w.as_conversation(id, &["report", "--", "done"]);
    }
    next_second();
    // F got more after its report.
    w.tmux(&["send-keys", "-t", &panes[4], "and this", "Enter"]);
    wait_for("the prompt", || {
        let t = std::fs::read_to_string(w.transcript(F)).unwrap();
        t.contains("and this").then_some(())
    });
    for id in kids {
        w.ok(&["sleep", id]);
    }
    w.unused = Some(3);
    w.start_web();
    wait_for("B to close", || (!w.asleep(B)).then_some(()));
    let log = || w.read("home/.hive/cache/finished.log");
    wait_for("E to be looked at", || {
        log().contains("it is pinned").then_some(())
    });
    std::thread::sleep(Duration::from_secs(4));
    let there = w.tmux(&["list-panes", "-a", "-F", "#{pane_id}"]);
    let there: Vec<bool> = panes
        .iter()
        .map(|p| there.lines().any(|l| l == p))
        .collect();
    assert_eq!(there, [false, true, true, true, true], "{}", log());
    assert!(w.transcript(B).exists() && w.root.join("proj").is_dir());
    // Its manager is told nothing of it, and a message to it says that nobody reads it.
    let inbox = w.read(&format!("home/.hive/cache/inbox/{A}.jsonl"));
    assert!(!inbox.contains("WITHOUT"), "{inbox}");
    let said = w.as_conversation(A, &["msg", B, "--", "one more thing"]);
    assert!(said.contains("CLOSED"), "{said}");
}

/// The worktree of a child whose Claude ended after its report still has a window, and that row
/// is folded too: while nothing came to the child, and it was the last conversation there.
#[test]
fn a_worktree_whose_finished_claude_ended_is_folded_too() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("finwt");
    w.open(A);
    let wt = w.root.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    let entry = json!({"project_key": "proj", "branch": "x", "worktree_type": "worktree",
        "path": wt, "session_name": "P [proj] x", "created_at": ""});
    let file = w.root.join("home/.hive/cache/worktrees.json");
    std::fs::write(file, json!({"worktrees": {"proj/x": entry}}).to_string()).unwrap();
    let new = [
        "new-session",
        "-d",
        "-s",
        "P [proj] x",
        "-P",
        "-F",
        "#{pane_id}",
    ];
    let pane = w.tmux(&[&new[..], &["-c", wt.to_str().unwrap()]].concat());
    let run = |w: &World, id: &str| {
        let start = format!("claude --session-id {id}");
        w.tmux(&["send-keys", "-t", &pane, &start, "Enter"]);
        w.record(id)
    };
    let end = |record: PathBuf| {
        let pid = record
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        // SAFETY: the fake Claude that was just started.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        wait_for("it to end", || (!runs(&pid.to_string())).then_some(()));
    };
    let record = run(&w, B);
    w.spawned(&[B]);
    next_second();
    w.as_conversation(B, &["report", "--", "done"]);
    end(record);
    w.start_web();
    let session = |w: &World| {
        let all: Value = serde_json::from_str(&w.http("GET", "/api/active", "")).ok()?;
        let all = all.as_array()?.clone();
        all.into_iter().find(|s| s["name"] == "P [proj] x")
    };
    let fold = json!({"manager": A, "project": "proj"});
    wait_for("the fold", || {
        (session(&w)?["finished"] == fold).then_some(())
    });
    // A message it can't read.
    w.msg(A, B, "one more thing");
    wait_for("its row", || {
        session(&w)?["finished"].is_null().then_some(())
    });
    // Read since, and then a later conversation there, which nobody spawned.
    w.as_conversation(B, &["inbox"]);
    next_second();
    w.as_conversation(B, &["report", "--", "done again"]);
    wait_for("the fold", || {
        (session(&w)?["finished"] == fold).then_some(())
    });
    const C: &str = "cccccccc-0000-4000-8000-000000000003";
    next_second();
    end(run(&w, C));
    wait_for("its row", || {
        let s = session(&w)?;
        (s["finished"].is_null() && s["windows"].is_null()).then_some(())
    });
}
