//! The daily greeting, end to end: a private `$HOME`, a private tmux server, `hive web` and a
//! fake `claude` that logs how it was started and keeps a record and a transcript as Claude does.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI. Times of day are in
//! the unit tests of `common/greeting.rs`; here a greeting is due all day.

mod support;

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const RULE: &str = "────────────────────────────────";
/// What a shell would run or cut, if it were not handed over as a prompt.
const TOLD: &str =
    "---\nSay what's new, \"today\": $(touch pwned) `touch pwned`\n\n- and the rest\n";

struct World {
    root: PathBuf,
    path: String,
    webs: Vec<Child>,
    port: u16,
}

impl World {
    fn new(tag: &str) -> World {
        // Canonical: a pane's cwd is the resolved path. Short: a socket path is limited.
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-gr-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "bin",
            "home/.hive/cache",
            "home/.claude/sessions",
            "tmux",
            "proj/docs",
            "work",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let fake = root.join("bin/claude");
        // Works for two seconds, then is idle. With a file `dies` it ends right after its start.
        std::fs::write(
            &fake,
            format!(
                r#"#!/bin/sh
root='{root}'
{{ printf '%s|%s' "${{CLAUDE_CONFIG_DIR:-default}}" "$PWD"; for a in "$@"; do printf '|%s' "$a"; done; printf '\036'; }} >> "$root/started"
cfg="${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}"
if [ -e "$root/dies" ]; then sleep 1; echo "cannot start today"; exit 1; fi
while [ $# -gt 0 ]; do
  case "$1" in --session-id|--resume) id=$2; shift;; --name) name=$2; shift;; esac
  shift
done
slug=$(printf %s "$PWD" | tr / -)
mkdir -p "$cfg/sessions" "$cfg/projects/$slug"
t="$cfg/projects/$slug/$id.jsonl"
now=$(date -u +%Y-%m-%dT%H:%M:%SZ)
[ -z "$name" ] || printf '{{"type":"custom-title","customTitle":"%s","sessionId":"%s"}}\n' "$name" "$id" >> "$t"
[ -n "$name" ] || printf '{{"type":"custom-title","customTitle":"old %s"}}\n' "$id" >> "$t"
printf '{{"type":"user","cwd":"%s","sessionId":"%s","timestamp":"%s","message":{{"role":"user","content":"hi"}}}}\n' "$PWD" "$id" "$now" >> "$t"
record() {{ printf '{{"pid":%s,"sessionId":"%s","status":"%s","startedAt":%s000}}' $$ "$id" "$1" "$(date +%s)" > "$cfg/sessions/$$.json"; }}
trap 'trap "" HUP; rm -f "$cfg/sessions/$$.json"' EXIT
trap 'exit 0' HUP TERM
if [ -n "$name" ]; then record busy; sleep 2; fi
printf '{{"type":"assistant","timestamp":"%s","message":{{"role":"assistant","content":[{{"type":"text","text":"Good morning"}}]}}}}\n' "$now" >> "$t"
[ -n "$name" ] && printf '{{"type":"ai-title","aiTitle":"Something else"}}\n' >> "$t"
record idle
printf '\n{RULE}\n❯ \n{RULE}\n'
while read -r line; do :; done
"#,
                root = root.display(),
            ),
        )
        .unwrap();
        Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
        let r = root.display();
        std::fs::write(
            root.join("home/.hive/projects.toml"),
            format!(
                "[projects.proj]\nemoji = \"P\"\nproject_root = \"{r}/proj\"\n\
                 startup_command = \"claude -c\"\n\
                 [projects.work]\nemoji = \"W\"\nproject_root = \"{r}/work\"\n\
                 auth_profile = \"work\"\n"
            ),
        )
        .unwrap();
        std::fs::write(root.join("proj/docs/greeting.md"), TOLD).unwrap();
        std::fs::write(root.join("work/hello.md"), "- hello").unwrap();
        let path = format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let any = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = any.local_addr().unwrap().port();
        let w = World {
            root,
            path,
            webs: Vec::new(),
            port,
        };
        w.trust(&["proj"], "home/.claude.json");
        w.trust(&["work"], "home/.claude-work/.claude.json");
        w.config(
            "[greeting]\nproject = \"proj\"\nprompt_file = \"docs/greeting.md\"\nafter = \"00:00\"",
        );
        w
    }

    fn trust(&self, dirs: &[&str], file: &str) {
        let yes = json!({"hasTrustDialogAccepted": true});
        let all: serde_json::Map<String, Value> = dirs
            .iter()
            .map(|d| (self.root.join(d).display().to_string(), yes.clone()))
            .collect();
        let file = self.root.join(file);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, json!({ "projects": all }).to_string()).unwrap();
    }

    fn config(&self, greeting: &str) {
        let text = format!(
            "[web]\nport = {}\n[sleep]\nafter_minutes = 0\n{greeting}\n",
            self.port
        );
        std::fs::write(self.root.join("home/.hive/config.toml"), text).unwrap();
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
        assert!(ok, "hive {args:?} failed: {out}");
        out
    }

    fn dry(&self) -> String {
        self.ok(&["greeting", "--dry-run"])
    }

    fn tmux(&self, args: &[&str]) -> String {
        let out = self.cmd("tmux").args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    }

    fn start_web(&mut self, port: u16) {
        let child = self
            .cmd(env!("CARGO_BIN_EXE_hive"))
            .args(["web", "--port", &port.to_string(), "--bind", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.webs.push(child);
    }

    fn stop_webs(&mut self) {
        for mut web in self.webs.drain(..) {
            let _ = web.kill();
            let _ = web.wait();
        }
    }

    /// The dashboard started again: it looks at once, and then every minute.
    fn web(&mut self) {
        self.stop_webs();
        self.start_web(self.port);
        let port = self.port;
        wait_for("web server up", || {
            std::net::TcpStream::connect(("127.0.0.1", port)).ok()
        });
    }

    /// The window of conversation `id` in the dashboard's list.
    fn row(&self, id: &str) -> Option<Value> {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        write!(s, "GET /api/active HTTP/1.0\r\nHost: localhost\r\n\r\n").unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let out = String::from_utf8_lossy(&out).into_owned();
        let list: Value = serde_json::from_str(out.split_once("\r\n\r\n")?.1).ok()?;
        let sessions = list.as_array()?.iter();
        let mut windows =
            sessions.flat_map(|s| s["windows"].as_array().cloned().unwrap_or_default());
        windows.find(|w| w["session_id"] == id)
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.root.join(file)).unwrap_or_default()
    }

    fn log(&self) -> String {
        self.read("home/.hive/cache/greeting.log")
    }

    /// The greetings that were started, each as profile, folder and arguments.
    fn started(&self) -> Vec<Vec<String>> {
        let log = self.read("started");
        let all = log.split('\x1e').filter(|l| l.contains("|--name|"));
        all.map(|l| l.split('|').map(str::to_string).collect())
            .collect()
    }

    fn tries(&self, project: &str) -> Vec<Value> {
        let all: Value =
            serde_json::from_str(&self.read("home/.hive/cache/greetings.json")).unwrap_or_default();
        let tries = all["projects"][project]["tries"].as_array().cloned();
        tries.unwrap_or_default()
    }

    fn write_tries(&self, tries: &[Value]) {
        let all = json!({"projects": {"proj": {"tries": tries}}});
        let file = self.root.join("home/.hive/cache/greetings.json");
        std::fs::write(file, all.to_string()).unwrap();
    }

    fn overlay(&self, id: &str) -> Value {
        let all: Value = serde_json::from_str(&self.read("home/.hive/cache/conversations.json"))
            .unwrap_or_default();
        all["conversations"][id].clone()
    }

    /// Today's greeting, once it is settled.
    fn opened(&self, project: &str) -> String {
        wait_for("the greeting", || {
            let tries = self.tries(project);
            let t = tries
                .iter()
                .find(|t| t["opened"] == true && t["day"] == *today())?;
            Some(t["id"].as_str().unwrap().to_string())
        })
    }

    fn panes(&self) -> Vec<String> {
        let all = self.tmux(&["list-panes", "-a", "-F", "#{pane_id}"]);
        all.lines().map(str::to_string).collect()
    }

    /// A window in the project's session that runs conversation `id`; its pane.
    fn open(&self, id: &str) -> String {
        let cwd = self.root.join("proj").display().to_string();
        let there = self.tmux(&["list-sessions", "-F", "#{session_name}"]);
        let mut args = vec!["new-session", "-d", "-s", "P proj", "-x", "100", "-y", "30"];
        if !there.is_empty() {
            args = vec!["new-window", "-d", "-t", "=P proj"];
        }
        args.extend(["-P", "-F", "#{pane_id}", "-c", &cwd]);
        let pane = self.tmux(&args);
        let start = format!("claude --session-id {id}");
        self.tmux(&["send-keys", "-t", &pane, &start, "Enter"]);
        wait_for("its input box", || {
            let s = self.tmux(&["capture-pane", "-p", "-t", &pane]);
            s.matches(RULE).nth(1).map(drop)
        });
        pane
    }

    fn transcript(&self, id: &str) -> PathBuf {
        let slug = self.root.join("proj").to_str().unwrap().replace('/', "-");
        let dir = self.root.join("home/.claude/projects").join(slug);
        dir.join(format!("{id}.jsonl"))
    }

    /// The last turn of `id` was `ago` minutes ago, with a prompt cache that lives an hour.
    fn last_turn(&self, id: &str, ago: i64) {
        let at = |m: i64| (chrono::Utc::now() - chrono::Duration::minutes(ago + m)).to_rfc3339();
        let reply = |n: &str, m: i64| {
            json!({"type": "assistant", "timestamp": at(m), "message": {"id": n,
                "role": "assistant", "content": [{"type": "text", "text": "42"}],
                "usage": {"input_tokens": 1, "cache_creation_input_tokens": 9,
                    "cache_creation": {"ephemeral_1h_input_tokens": 9}}}})
        };
        let ask = |m: i64| json!({"type": "user", "timestamp": at(m), "message": {"role": "user", "content": "?"}});
        let cwd = self.root.join("proj");
        let first = json!({"type": "user", "cwd": cwd, "sessionId": id, "timestamp": at(20),
            "message": {"role": "user", "content": "hi"}});
        let lines = [first, ask(10), reply("a", 9), ask(1), reply("b", 0)];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(self.transcript(id), text).unwrap();
    }

    /// Every Claude that runs now was started a day ago, by its record.
    fn started_long_ago(&self) {
        let day_ago = (chrono::Utc::now() - chrono::Duration::days(1)).timestamp_millis();
        for f in std::fs::read_dir(self.root.join("home/.claude/sessions")).unwrap() {
            let p = f.unwrap().path();
            let mut r: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
            r["startedAt"] = json!(day_ago);
            std::fs::write(p, r.to_string()).unwrap();
        }
    }

    fn sleep_after(&self, minutes: u32) {
        let file = self.root.join("home/.hive/config.toml");
        let text = std::fs::read_to_string(&file).unwrap();
        let text = text.replace("after_minutes = 0", &format!("after_minutes = {minutes}"));
        std::fs::write(file, text).unwrap();
    }

    /// Does `pane` show the input box of a Claude?
    fn shows(&self, pane: &str) -> bool {
        let s = self.tmux(&["capture-pane", "-p", "-t", pane]);
        s.matches(RULE).count() == 2 && !s.contains("Enter loads Claude")
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.stop_webs();
        support::kill_server(&self.root.join("tmux"));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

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

fn today() -> String {
    chrono::Local::now().format("%F").to_string()
}

fn a_try(day: &str, id: &str, opened: bool) -> Value {
    json!({"day": day, "id": id, "at": format!("{day}T05:00:00Z"), "opened": opened})
}

const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";

#[test]
fn it_opens_once_by_itself_with_the_date_as_its_title_and_pings() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("once");
    // A person looks at another window of the same session.
    w.open(A);
    let client = "env -u TMUX tmux attach -t '=P proj'";
    w.tmux(&["new-session", "-d", "-s", "person", client]);
    let looks = || w.tmux(&["list-clients", "-F", "#{session_name} #{pane_id}"]);
    let before = wait_for("the client", || {
        Some(looks()).filter(|s| s.contains("P proj"))
    });
    w.web();
    let id = w.opened("proj");
    let name = format!("Greeting {}", today());

    let all = w.started();
    assert_eq!(all.len(), 1, "{all:?}");
    let proj = w.root.join("proj").display().to_string();
    assert_eq!(all[0][..2], ["default".to_string(), proj]);
    let args = all[0][2..].join("|");
    let flags = format!(
        "--permission-mode|auto|--model|sonnet|--effort|medium|--session-id|{id}|--name|{name}|"
    );
    let told = args.strip_prefix(&flags).expect(&args);
    assert!(told.starts_with("[hive greeting] ") && told.contains("docs/greeting.md"));
    assert!(told.ends_with(TOLD.trim()), "{told}");
    assert!(!w.root.join("proj/pwned").exists(), "the file was run");

    // Its title, also after an answer, and it pings: a turn ended that nobody looked at.
    wait_for("the ping", || (w.row(&id)?["unseen"] == true).then_some(()));
    let row = w.row(&id).unwrap().to_string();
    assert!(
        row.contains(&name) && !row.contains("Something else"),
        "{row}"
    );
    let listed = w.ok(&["conversations", "--list"]);
    assert!(listed.contains(&name), "{listed}");
    let looks = w.tmux(&["list-clients", "-F", "#{session_name} #{pane_id}"]);
    assert_eq!(looks, before, "the person's screen moved");
    let o = w.overlay(&id);
    assert!(o["reports_to"].is_null() && o["mode"].is_null());
    assert_eq!(
        (&o["model"], &o["effort"]),
        (&json!("sonnet"), &json!("medium"))
    );
    assert_eq!(o["permission_mode"], "auto");

    // Another dashboard later that day opens none, and by hand it is only gone to.
    w.web();
    wait_for("the list", || w.row(&id));
    std::thread::sleep(Duration::from_secs(3));
    let said = w.ok(&["greeting", "--no-switch"]);
    assert!(said.contains(&name) && !said.contains("Opened"), "{said}");
    assert_eq!(w.started().len(), 1);
    let dry = w.dry();
    assert!(dry.contains("was opened") && dry.contains("due"), "{dry}");
    assert!(!dry.contains("Nothing opens by itself"), "{dry}");
}

#[test]
fn two_dashboards_and_a_person_at_once_open_one() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("two");
    let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = other.local_addr().unwrap().port();
    drop(other);
    w.start_web(w.port);
    w.start_web(port);
    let said = w.ok(&["greeting", "--no-switch"]);
    assert!(said.contains(&format!("Greeting {}", today())), "{said}");
    w.opened("proj");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(w.started().len(), 1, "{}", w.log());
    assert_eq!(w.tries("proj").len(), 1);
}

#[test]
fn a_start_that_fails_is_tried_three_times_and_leaves_no_window() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("fails");
    w.open(A);
    let before = w.panes();
    std::fs::write(w.root.join("dies"), "").unwrap();
    for n in 1..=3 {
        w.web();
        wait_for("the failure", || {
            let tries = w.tries("proj");
            (tries.len() == n && !tries[n - 1]["failed"].is_null()).then_some(())
        });
        let tries = w.tries("proj");
        let why = tries[n - 1]["failed"].as_str().unwrap();
        assert!(why.contains("cannot start today"), "{why}");
        assert_eq!(w.panes(), before, "a window was left");
        assert!(w.overlay(tries[n - 1]["id"].as_str().unwrap())["model"].is_null());
        if n < 3 {
            let dry = w.dry();
            assert!(dry.contains("the next try comes in"), "{dry}");
            // The pause is not over: a new dashboard waits too.
            w.web();
            std::thread::sleep(Duration::from_secs(2));
            assert_eq!(w.started().len(), n);
            let mut tries = w.tries("proj");
            let ago = chrono::Utc::now() - chrono::Duration::minutes(16);
            tries[n - 1]["at"] = json!(ago.to_rfc3339());
            w.stop_webs();
            w.write_tries(&tries);
        }
    }
    w.web();
    wait_for("the log", || {
        w.log().contains("not tried again today").then_some(())
    });
    let dry = w.dry();
    assert!(dry.contains("it failed 3 times today"), "{dry}");
    assert_eq!(w.started().len(), 3);
    let all: Value = serde_json::from_str(&w.read("home/.hive/cache/greetings.json")).unwrap();
    let told = all["projects"]["proj"]["told"].as_str().unwrap();
    assert!(
        told.starts_with(&today()) && told.contains("3 times"),
        "{told}"
    );
    // By hand it is, once it can.
    std::fs::remove_file(w.root.join("dies")).unwrap();
    assert!(w.ok(&["greeting", "--no-switch"]).contains("Opened"));
    assert_eq!(w.started().len(), 4);
}

#[test]
fn a_hive_that_ended_in_the_middle_of_a_start_leaves_one_greeting() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("middle");
    // Its Claude came up: that is today's.
    w.open(A);
    w.write_tries(&[a_try(&today(), A, false)]);
    w.web();
    assert_eq!(w.opened("proj"), A);
    assert!(w.started().is_empty());
    // It did not: a failed try, just now.
    w.stop_webs();
    // Not an id of another test file: whether it starts is asked of all processes here.
    let mut lost = a_try(&today(), "9ee71149-0000-4000-8000-000000000009", false);
    lost["at"] = json!(chrono::Utc::now().to_rfc3339());
    w.write_tries(&[lost]);
    w.web();
    wait_for("the try to be settled", || {
        let why = w.tries("proj")[0]["failed"].as_str()?.to_string();
        why.contains("ended while it was starting").then_some(())
    });
    assert!(w.started().is_empty(), "before its pause");
}

#[test]
fn after_a_reboot_it_waits_until_something_is_open() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("reboot");
    let was = json!({"windows": {A: {"session_name": "P proj", "cwd": w.root.join("proj"),
        "claude_session_id": A, "first_seen": chrono::Utc::now().to_rfc3339(),
        "last_seen": chrono::Utc::now().to_rfc3339()}}})
    .to_string();
    let list = w.root.join("home/.hive/cache/open-windows.json");
    std::fs::write(&list, &was).unwrap();
    w.web();
    wait_for("the log", || w.log().contains("`R` in hive").then_some(()));
    assert!(w.dry().contains("`R` in hive"));
    assert!(w.started().is_empty() && w.tries("proj").is_empty());
    assert_eq!(std::fs::read_to_string(&list).unwrap(), was);
    // The person brought a window back.
    w.open(A);
    w.web();
    w.opened("proj");
    assert_eq!(w.started().len(), 1);
}

#[test]
fn earlier_ones_that_nobody_uses_are_closed_and_their_transcripts_stay() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("old");
    w.sleep_after(180);
    let ids: Vec<String> = (0..11)
        .map(|n| format!("cccccc{n:02}-0000-4000-8000-000000000000"))
        .collect();
    let [idle, asleep, draft, looked_at, pinned, unknown, waits, warm, used, split, parent] =
        &ids[..]
    else {
        unreachable!()
    };
    let panes: Vec<String> = ids.iter().map(|id| w.open(id)).collect();
    let other = w.open(A);
    for id in ids
        .iter()
        .filter(|id| *id != unknown)
        .chain([&A.to_string()])
    {
        // Its cache lives an hour, and it counts as used for three.
        let ago = match id {
            id if id == warm => 30,
            id if id == used => 120,
            _ => 300,
        };
        w.last_turn(id, ago);
    }
    w.started_long_ago();
    w.ok(&["sleep", asleep]);
    w.ok(&["sleep", waits]);
    // A person's shell beside an earlier one.
    w.tmux(&["split-window", "-d", "-t", &panes[9]]);
    let tty = w.tmux(&["display-message", "-p", "-t", &panes[2], "#{pane_tty}"]);
    w.tmux(&["send-keys", "-t", &panes[2], "-R"]);
    std::fs::write(tty, format!("{RULE}\r\n❯ half a thought\r\n{RULE}\r\n")).unwrap();
    wait_for("the draft", || {
        let s = w.tmux(&["capture-pane", "-p", "-t", &panes[2]]);
        s.contains("half a thought").then_some(())
    });
    let file = w.root.join("home/.hive/cache/conversations.json");
    let mut all: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    all["conversations"][pinned]["pinned"] = json!(true);
    all["conversations"][waits]["wait"] = json!({"mode": "all", "at": "x", "armed": true});
    let now = chrono::Utc::now().to_rfc3339();
    all["conversations"][B] = json!({"reports_to": parent, "spawned_at": now});
    std::fs::write(&file, all.to_string()).unwrap();
    w.tmux(&["select-window", "-t", &panes[3]]);
    let client = "env -u TMUX tmux attach -t '=P proj'";
    w.tmux(&["new-session", "-d", "-s", "person", client]);
    wait_for("the client", || {
        let on = w.tmux(&["list-clients", "-F", "#{session_name}"]);
        on.contains("P proj").then_some(())
    });
    let tries: Vec<Value> = ids.iter().map(|id| a_try("2026-12-20", id, true)).collect();
    w.write_tries(&tries);
    let before = w.panes();

    w.web();
    w.opened("proj");
    wait_for("the last of them", || {
        (w.log().matches(": earlier ").count() == ids.len()).then_some(())
    });
    let said = |id: &str| {
        let log = w.log();
        let line = log
            .lines()
            .find(|l| l.contains(&format!("earlier {} ", &id[..8])));
        line.unwrap_or_default().to_string()
    };
    for (id, why) in [
        (idle, "closed"),
        (asleep, "closed"),
        (draft, "holds a draft"),
        (looked_at, "on a screen"),
        (pinned, "pinned"),
        (unknown, "not known"),
        (waits, "until another conversation answers"),
        (warm, "its cache is warm"),
        (used, "it was used 1"),
        (split, "another pane"),
        (parent, "still out"),
    ] {
        assert!(said(id).contains(why), "{id}, {why}: {}", w.log());
    }
    let left = w.panes();
    let gone: Vec<&String> = before.iter().filter(|p| !left.contains(p)).collect();
    assert_eq!(gone, [&panes[0], &panes[1]], "{}", w.log());
    assert!(left.contains(&other));
    for id in &ids {
        assert!(w.transcript(id).exists());
    }
    assert!(w.overlay(idle)["asleep"].is_null() && w.overlay(asleep)["asleep"].is_null());
    assert!(!w.log().contains("half a thought"));
}

/// Before the hour, and with the one that the person looks at left alone.
#[test]
fn by_hand_it_opens_now_and_again_once_it_is_gone() {
    if no_tmux() {
        return;
    }
    let w = World::new("hand");
    w.config(
        "[greeting]\nproject = \"proj\"\nprompt_file = \"docs/greeting.md\"\nafter = \"23:59\"",
    );
    // An earlier one sleeps, and its view is on the screen.
    let pane = w.open(A);
    w.last_turn(A, 300);
    w.ok(&["sleep", A]);
    let client = "env -u TMUX tmux attach -t '=P proj'";
    w.tmux(&["new-session", "-d", "-s", "person", client]);
    wait_for("the client", || {
        let on = w.tmux(&["list-clients", "-F", "#{session_name}"]);
        on.contains("P proj").then_some(())
    });
    w.write_tries(&[a_try("2026-12-20", A, true)]);
    let run = || w.ok(&["greeting", "--no-switch"]);
    assert!(run().contains("Opened"));
    assert!(w.panes().contains(&pane), "{}", w.log());
    assert!(w.log().contains("on a screen"), "{}", w.log());
    let id = w.opened("proj");

    // Its window is closed: it is still today's, and nobody asked to see it.
    wait_for("its window", || {
        let all = w.tmux(&["list-panes", "-a", "-F", "#{pane_id}"]);
        let p = all.lines().find(|p| **p != *pane && w.shows(p))?;
        w.tmux(&["kill-pane", "-t", p]);
        Some(())
    });
    wait_for("it to end", || {
        let said = run();
        said.contains("was closed").then_some(())
    });
    assert_eq!((w.started().len(), w.tries("proj").len()), (1, 2));
    // And without its transcript there is none.
    std::fs::remove_file(w.transcript(&id)).unwrap();
    assert!(run().contains("Opened"));
    assert_eq!(w.started().len(), 2);
    let said = run();
    assert!(
        !said.contains("Opened") && !said.contains(&id[..8]),
        "{said}"
    );
}

/// Two projects with one name have one session too: the folder and the profile are the key's.
#[test]
fn a_project_that_shares_its_name_gets_its_own_folder_and_profile() {
    if no_tmux() {
        return;
    }
    let w = World::new("names");
    let r = w.root.display();
    let twins = format!(
        "[projects.proj]\nemoji = \"P\"\ndisplay_name = \"Same\"\nproject_root = \"{r}/proj\"\n\
         [projects.work]\nemoji = \"P\"\ndisplay_name = \"Same\"\nproject_root = \"{r}/work\"\n\
         auth_profile = \"work\"\n"
    );
    std::fs::write(w.root.join("home/.hive/projects.toml"), twins).unwrap();
    w.config(
        "[[greeting]]\nproject = \"proj\"\nprompt_file = \"docs/greeting.md\"\n\
         [[greeting]]\nproject = \"work\"\nprompt_file = \"hello.md\"",
    );
    w.ok(&["greeting", "proj", "--no-switch"]);
    w.ok(&["greeting", "work", "--no-switch"]);
    let all = w.started();
    assert!(
        all[0][0] == "default" && all[0][1].ends_with("/proj"),
        "{all:?}"
    );
    assert!(
        all[1][0].ends_with("/.claude-work") && all[1][1].ends_with("/work"),
        "{all:?}"
    );
}

#[test]
fn several_open_each_under_its_profile_and_a_wrong_one_stops_no_other() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("more");
    w.config(
        "[[greeting]]\nproject = \"proj\"\nprompt_file = \"docs/greeting.md\"\nafter = \"soon\"\n\
         [[greeting]]\nproject = \"work\"\nprompt_file = \"hello.md\"\nafter = \"00:00\"\n\
         model = \"opus\"\neffort = \"high\"",
    );
    w.web();
    w.opened("work");
    let all = w.started();
    assert_eq!(all.len(), 1, "{all:?}");
    assert!(all[0][0].ends_with("/home/.claude-work"), "{all:?}");
    let args = all[0].join("|");
    assert!(args.contains("--model|opus|--effort|high|") && args.ends_with("\n- hello"));
    wait_for("the log", || {
        w.log().contains("after = \"soon\"").then_some(())
    });
    assert!(w.dry().contains("off: in config.toml, after"));
    let (ok, said) = w.hive(&["greeting", "--no-switch"]);
    assert!(!ok && said.contains("proj, work"), "{said}");
    let (ok, said) = w.hive(&["greeting", "proj", "--no-switch"]);
    assert!(!ok && said.contains("after = \"soon\""), "{said}");
}

#[test]
fn what_keeps_it_from_opening_is_said_and_costs_no_try() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("cannot");
    let cannot = |w: &World, why: &str| {
        let (ok, said) = w.hive(&["greeting", "--no-switch"]);
        assert!(!ok && said.contains(why), "{why}: {said}");
        assert!(w.dry().contains(why), "{why}: {}", w.dry());
        assert!(w.tries("proj").is_empty() && w.started().is_empty());
    };
    let file = w.root.join("proj/docs/greeting.md");
    std::fs::remove_file(&file).unwrap();
    cannot(&w, "greeting.md");
    // Out of the project, through a link.
    std::os::unix::fs::symlink(w.root.join("work/hello.md"), &file).unwrap();
    cannot(&w, "leads out of the project");
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, " \n").unwrap();
    cannot(&w, "is empty");
    std::fs::write(&file, TOLD).unwrap();
    w.trust(&["work"], "home/.claude.json");
    cannot(&w, "never told to trust");
    // The dashboard says it too, and a broken record is left as it is.
    w.web();
    wait_for("the log", || {
        w.log().contains("never told to trust").then_some(())
    });
    w.trust(&["proj"], "home/.claude.json");
    w.stop_webs();
    let record = w.root.join("home/.hive/cache/greetings.json");
    std::fs::write(&record, "{broken").unwrap();
    let (ok, said) = w.hive(&["greeting", "--no-switch"]);
    assert!(
        !ok && said.contains("greetings.json can't be read"),
        "{said}"
    );
    w.web();
    wait_for("the log", || {
        w.log()
            .contains("greetings.json can't be read")
            .then_some(())
    });
    assert_eq!(std::fs::read_to_string(&record).unwrap(), "{broken");
    assert!(w.started().is_empty());

    // All put right: it opens.
    w.stop_webs();
    std::fs::remove_file(&record).unwrap();
    w.web();
    w.opened("proj");
    assert_eq!(w.started().len(), 1);

    // A config that can't be read is not one without a greeting.
    w.stop_webs();
    std::fs::remove_file(&record).unwrap();
    w.config("[greeting");
    for args in [&["greeting", "--dry-run"][..], &["greeting", "--no-switch"]] {
        let (ok, said) = w.hive(args);
        assert!(!ok && said.contains("config.toml can't be read"), "{said}");
    }
    w.web();
    wait_for("the log", || {
        w.log().contains("config.toml can't be read").then_some(())
    });

    // Not set up: nothing opens, and it says how.
    w.stop_webs();
    w.config("");
    w.web();
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(w.started().len(), 1);
    assert!(w.dry().contains("[greeting]"));
}
