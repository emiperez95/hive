//! Links to conversations, end to end: a private `$HOME` and tmux server, the keys that
//! `hive setup` installs there, a client that is attached in a window of its own, and clicks
//! sent to that client as a terminal sends them.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
const C: &str = "cccccccc-0000-4000-8000-000000000003";
const D: &str = "dddddddd-0000-4000-8000-000000000004";
/// Where the client is attached: its screen is this pane, and what is typed here it reads.
const TERM: &str = "=term:";
const PORT: u16 = 18375;

struct World {
    root: PathBuf,
}

impl World {
    /// Two projects, and a fake `claude` that keeps a record and a transcript like the real one.
    fn new(tag: &str) -> World {
        // Canonical and short: see tests/sleep.rs.
        // Its own also when two tests give the same tag: one that removed the other's tmux
        // directory would send what still runs there to the server of whoever runs the tests.
        static WORLDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = WORLDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-lnk-{tag}{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "home/.hive/cache", "home/.claude/sessions", "tmux"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let mut projects = String::new();
        for p in ["one", "two"] {
            std::fs::create_dir_all(root.join(p)).unwrap();
            let dir = root.join(p);
            projects.push_str(&format!(
                "[projects.{p}]\nemoji = \"P\"\nproject_root = \"{}\"\n",
                dir.display()
            ));
        }
        std::fs::write(root.join("home/.hive/projects.toml"), projects).unwrap();
        let config = format!("[web]\nport = {PORT}\n");
        std::fs::write(root.join("home/.hive/config.toml"), config).unwrap();
        script(
            &root.join("bin/claude"),
            &format!(
                r#"echo "$*" >> '{root}/started'
while [ $# -gt 0 ]; do case "$1" in --session-id|--resume) id=$2; shift;; esac; shift; done
printf '{{"pid":%s,"sessionId":"%s","status":"idle","startedAt":%s000}}' $$ "$id" "$(date +%s)" > "$HOME/.claude/sessions/$$.json"
trap 'rm -f "$HOME/.claude/sessions/$$.json"' EXIT
trap 'exit 0' HUP TERM
echo "Claude runs $id"
while read -r line; do :; done"#,
                root = root.display()
            ),
        );
        World { root }
    }

    fn cmd(&self, program: &str) -> Command {
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let utf8 = match cfg!(target_os = "macos") {
            true => "en_US.UTF-8",
            false => "C.UTF-8",
        };
        let mut c = Command::new(program);
        c.env("HOME", self.root.join("home"))
            .env("PATH", path)
            .env("SHELL", "/bin/sh")
            .env("TMUX_TMPDIR", self.root.join("tmux"))
            .env("HIVE_NO_NOTIFY", "1")
            .env("LC_ALL", utf8)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CLAUDE_CONFIG_DIR");
        support::isolated(c)
    }

    fn hive(&self, args: &[&str]) -> (bool, String) {
        let out = self.cmd(env!("CARGO_BIN_EXE_hive")).args(args).output();
        let out = out.unwrap();
        let text = [&out.stdout[..], &out.stderr[..]].concat();
        let text = String::from_utf8_lossy(&text).into_owned();
        (out.status.success(), text)
    }

    fn tmux(&self, args: &[&str]) -> String {
        let out = self.cmd("tmux").args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    }

    /// The transcript of `id`, whose directory is that of project `p`.
    fn transcript(&self, id: &str, p: &str) {
        self.old_transcript(id, p, 0);
    }

    fn old_transcript(&self, id: &str, p: &str, days: i64) {
        let cwd = self.root.join(p);
        let slug = cwd.to_str().unwrap().replace('/', "-");
        let dir = self.root.join("home/.claude/projects").join(slug);
        std::fs::create_dir_all(&dir).unwrap();
        let at = (chrono::Utc::now() - chrono::Duration::days(days)).to_rfc3339();
        let lines = [
            json!({"type": "user", "cwd": cwd, "sessionId": id, "timestamp": at,
                "message": {"role": "user", "content": "what is it?"}}),
            json!({"type": "assistant", "timestamp": at, "message": {"role": "assistant",
                "content": [{"type": "text", "text": "The answer is 42"}]}}),
            json!({"type": "custom-title", "customTitle": format!("T{}", &id[..1]), "sessionId": id}),
        ];
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(dir.join(format!("{id}.jsonl")), text).unwrap();
    }

    /// A window that runs `id` in session `P <p>`; its pane.
    fn open(&self, id: &str, p: &str) -> String {
        self.transcript(id, p);
        let pane = self.window(p, "exec sh");
        let start = format!("claude --resume {id}");
        self.tmux(&["send-keys", "-t", &pane, &start, "Enter"]);
        wait_for("its Claude", || {
            self.screen(&pane)
                .contains(&format!("Claude runs {id}"))
                .then_some(())
        });
        pane
    }

    fn window(&self, p: &str, command: &str) -> String {
        let session = format!("P {p}");
        let cwd = self.root.join(p);
        let mut args = vec!["new-session", "-d", "-s", &session, "-x", "100", "-y", "29"];
        let there = self.tmux(&["list-sessions", "-F", "#{session_name}"]);
        let target = format!("={session}");
        if there.lines().any(|s| s == session) {
            args = vec!["new-window", "-d", "-t", &target];
        }
        args.extend([
            "-P",
            "-F",
            "#{pane_id}",
            "-c",
            cwd.to_str().unwrap(),
            command,
        ]);
        self.tmux(&args)
    }

    /// A window with these links on its screen, one a line: `(text, address)`.
    fn page(&self, p: &str, links: &[(&str, &str)]) -> String {
        let mut text = String::new();
        for (name, address) in links {
            text.push_str(&format!("\x1b]8;;{address}\x1b\\{name}\x1b]8;;\x1b\\\n"));
        }
        let file = self.root.join(format!("page-{p}"));
        std::fs::write(&file, text).unwrap();
        // Shows what the program in the pane gets, which has the mouse as Claude has it.
        let show = format!(
            "cat '{}'; stty -icanon -echo; printf '\\033[?1000h\\033[?1006h'; exec cat -v",
            file.display()
        );
        let pane = self.window(p, &show);
        wait_for("the page", || {
            let on = self.tmux(&["display-message", "-p", "-t", &pane, "#{mouse_any_flag}"]);
            (on == "1").then_some(())
        });
        pane
    }

    /// The keys of `hive setup`, and a client on `pane`.
    fn attach(&self, pane: &str) {
        self.tmux(&["set-option", "-g", "mouse", "on"]);
        let (ok, said) = self.hive(&["setup", "-y"]);
        assert!(ok, "{said}");
        let inner = format!("s=${{TMUX%%,*}}; unset TMUX; exec tmux -S \"$s\" attach -t '{pane}'");
        let size = ["-x", "100", "-y", "30"];
        self.tmux(&[&["new-session", "-d", "-s", "term"][..], &size, &[&inner]].concat());
        self.goes_to(pane);
    }

    fn client(&self) -> String {
        self.tmux(&["list-clients", "-F", "#{client_tty}"])
    }

    /// The pane the client shows.
    fn at(&self) -> String {
        self.tmux(&["list-clients", "-F", "#{pane_id}"])
    }

    fn goes_to(&self, pane: &str) {
        let t = Instant::now();
        while self.at() != pane {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "the client is on {}, not {pane}:\n{}",
                self.at(),
                self.seen()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn screen(&self, pane: &str) -> String {
        self.tmux(&["capture-pane", "-p", "-t", pane])
    }

    /// What the person sees: the client's whole screen, popup and status line included.
    fn seen(&self) -> String {
        self.screen(TERM)
    }

    /// The last that tmux did and said, by its own log, without what the tests ask all the time.
    fn log(&self) -> String {
        let log = self.tmux(&["show-messages", "-t", &self.client()]);
        let polls = ["capture-pane", "list-clients", "event focus"];
        let lines = log.lines().filter(|l| !polls.iter().any(|p| l.contains(p)));
        lines.take(30).collect::<Vec<_>>().join("\n") // the newest comes first
    }

    fn sees(&self, text: &str) {
        let t = Instant::now();
        while !self.seen().contains(text) {
            let s = self.seen();
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "no {text:?} in:\n{s}\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Press the button on `text`, and let it go `right` cells further on, with the modifiers
    /// of a mouse report: 4 Shift, 8 Option, 16 Ctrl.
    fn mouse(&self, text: &str, right: usize, modifiers: usize) {
        self.sees(text);
        let seen = self.seen();
        let (y, line) = seen
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(text))
            .unwrap();
        let x = line.find(text).unwrap() + 2;
        let (y, to) = (y + 1, x + right);
        // Two presses within 300 ms are a double click to tmux, also on two links. It sends that
        // as a key of its own a moment later, and any key takes a message off the status line.
        std::thread::sleep(Duration::from_millis(350));
        self.raw(&format!("\x1b[<{modifiers};{x};{y}M"));
        if right > 0 {
            self.raw(&format!("\x1b[<{};{to};{y}M", 32 + modifiers));
        }
        self.raw(&format!("\x1b[<{modifiers};{to};{y}m"));
    }

    fn drag(&self, text: &str, right: usize) {
        self.mouse(text, right, 0);
    }

    fn click(&self, text: &str) {
        self.mouse(text, 0, 0);
    }

    fn raw(&self, bytes: &str) {
        self.tmux(&["send-keys", "-t", TERM, "-l", bytes]);
    }

    fn key(&self, keys: &[&str]) {
        self.tmux(&[&["send-keys", "-t", TERM][..], keys].concat());
    }

    fn started(&self) -> usize {
        let log = std::fs::read_to_string(self.root.join("started")).unwrap_or_default();
        log.lines().count()
    }

    /// All panes but the client's own.
    fn panes(&self) -> Vec<String> {
        let all = self.tmux(&["list-panes", "-a", "-F", "#{session_name}|#{pane_id}"]);
        let mut panes: Vec<String> = all
            .lines()
            .filter(|l| !l.starts_with("term|"))
            .map(str::to_string)
            .collect();
        panes.sort();
        panes
    }

    /// What hive keeps of these conversations, `{id: {…}}`.
    fn overlays(&self, all: Value) {
        let p = self.root.join("home/.hive/cache/conversations.json");
        std::fs::write(p, json!({ "conversations": all }).to_string()).unwrap();
    }

    fn asleep(&self, p: &str) -> Value {
        json!({"asleep": {"at": chrono::Utc::now().to_rfc3339(),
            "session_name": format!("P {p}"), "cwd": self.root.join(p)}})
    }

    /// foreman holds `id`: its daemon is a process with its name and `serve`.
    fn held(&self, id: &str) -> support::Group {
        let home = self.root.join("home/.local/state/foreman");
        std::fs::create_dir_all(&home).unwrap();
        script(&self.root.join("bin/foreman"), "sleep 600");
        let daemon = support::Group::start(self.cmd("foreman").arg("serve"));
        let held = json!({"pid": daemon.id(), "conversations": {id: {"key": "two/lane",
            "project": "two", "cwd": self.root.join("two"), "lane": "lane"}}});
        std::fs::write(home.join("held.json"), held.to_string()).unwrap();
        daemon
    }

    fn web(&self) -> Web {
        let any = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = any.local_addr().unwrap().port();
        drop(any);
        let mut web = self.cmd(env!("CARGO_BIN_EXE_hive"));
        web.args(["web", "--port", &port.to_string(), "--bind", "127.0.0.1"]);
        let process = support::Group::start(&mut web);
        wait_for("the dashboard", || {
            std::net::TcpStream::connect(("127.0.0.1", port)).ok()
        });
        Web {
            port,
            _process: process,
        }
    }

    fn cache(&self, file: &str) -> Value {
        let p = self.root.join("home/.hive/cache").join(file);
        serde_json::from_str(&std::fs::read_to_string(p).unwrap_or_default()).unwrap_or_default()
    }
}

struct Web {
    port: u16,
    _process: support::Group,
}

impl Web {
    /// The status line of the answer, and its body.
    fn ask(&self, method: &str, path: &str, body: &str) -> (String, String) {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let len = body.len();
        write!(
            s,
            "{method} {path} HTTP/1.0\r\nHost: localhost\r\nContent-Length: {len}\r\n\r\n{body}"
        )
        .unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let out = String::from_utf8_lossy(&out).into_owned();
        let (head, body) = out.split_once("\r\n\r\n").unwrap();
        let status = head.lines().next().unwrap().to_string();
        (status, body.to_string())
    }
}

impl Drop for World {
    fn drop(&mut self) {
        support::kill_server(&self.root.join("tmux"));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let t = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(t.elapsed() < Duration::from_secs(20), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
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

fn link(id: &str) -> String {
    format!("http://localhost:{PORT}/c/{id}")
}

#[test]
fn a_click_goes_to_the_window_and_a_key_goes_back() {
    if no_tmux() {
        return;
    }
    let w = World::new("go");
    let b = w.open(B, "two");
    let c = w.open(C, "one");
    let links = [("to-two", link(B)), ("to-one", link(C))];
    let links: Vec<(&str, &str)> = links.iter().map(|(t, a)| (*t, a.as_str())).collect();
    let page = w.page("one", &links);
    w.attach(&page);
    w.key(&["C-b", "b"]);
    w.sees("no link was followed here yet");

    // Across sessions, and inside one.
    for (text, pane) in [("to-two", &b), ("to-one", &c)] {
        w.click(text);
        w.goes_to(pane);
        w.key(&["C-b", "b"]);
        w.goes_to(&page);
    }
    // Forth again, like tmux's own keys for it.
    w.key(&["C-b", "b"]);
    w.goes_to(&c);
    assert_eq!(w.started(), 2, "nothing was started by it");
    // Back by another way: there is nowhere to go.
    w.tmux(&["switch-client", "-c", &w.client(), "-t", &page]);
    w.goes_to(&page);
    w.key(&["C-b", "b"]);
    w.sees("you are where the link was");
    // The window it was in is closed.
    w.click("to-two");
    w.goes_to(&b);
    w.tmux(&["kill-pane", "-t", &page]);
    w.key(&["C-b", "b"]);
    w.sees("the window you came from is closed");
    assert_eq!(w.at(), b);
}

#[test]
fn only_the_client_that_was_clicked_in_moves() {
    if no_tmux() {
        return;
    }
    let w = World::new("two");
    let b = w.open(B, "two");
    // In a session of its own: clients of one session always show the same window.
    std::fs::create_dir_all(w.root.join("three")).unwrap();
    let c = w.window("three", "exec sh");
    let page = w.page("one", &[("to-two", &link(B))]);
    w.attach(&page);
    let first = w.client();
    let inner = format!("s=${{TMUX%%,*}}; unset TMUX; exec tmux -S \"$s\" attach -t '{c}'");
    let size = ["-x", "100", "-y", "30"];
    w.tmux(&[&["new-session", "-d", "-s", "other"][..], &size, &[&inner]].concat());
    let clients = || -> Vec<(String, String)> {
        let all = w.tmux(&["list-clients", "-F", "#{client_tty} #{pane_id}"]);
        let pairs = all.lines().filter_map(|l| l.split_once(' '));
        pairs.map(|(t, p)| (t.into(), p.into())).collect()
    };
    let second = wait_for("the second client", || {
        let all = clients();
        all.into_iter().find(|(t, _)| *t != first)
    });
    w.click("to-two");
    wait_for("the first to move", || {
        clients()
            .contains(&(first.clone(), b.clone()))
            .then_some(())
    });
    assert!(clients().contains(&second), "the other one stayed");
    // And it has no way back of its own yet.
    w.tmux(&["send-keys", "-t", "=other:", "C-b", "b"]);
    wait_for("its message", || {
        let s = w.screen("=other:");
        s.contains("no link was followed here yet").then_some(())
    });
    assert!(clients().contains(&second));
}

#[test]
fn every_other_click_is_what_it_was() {
    if no_tmux() {
        return;
    }
    let w = World::new("other");
    let b = w.open(B, "two");
    let links = [
        ("web-link", "https://example.com/x"),
        ("plain", ""),
        ("to-two", &link(B)),
    ];
    let page = w.page("one", &links);
    w.attach(&page);
    let gets = |n: usize| {
        wait_for("the program to get the click", || {
            let s = w.screen(&page);
            let (down, up) = (s.matches('M').count(), s.matches('m').count());
            ((down, up) == (n, n)).then_some(())
        })
    };
    w.click("web-link");
    gets(1);
    w.click("plain");
    gets(2);
    // A drag that starts on a link selects text, and goes nowhere.
    w.drag("to-two", 3);
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(w.at(), page);
    // Of a click on a link the program gets the press alone, and the window it opens nothing.
    let count = || {
        let s = w.screen(&page);
        (s.matches('M').count(), s.matches('m').count())
    };
    let (presses, releases) = count();
    let before = w.screen(&b);
    w.click("to-two");
    w.goes_to(&b);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(w.screen(&b), before);
    assert_eq!(count(), (presses + 1, releases));
}

/// Claude does in Ghostty what the program of this test does: it opens a link that is clicked.
#[test]
fn a_program_that_opens_links_itself_does_not_open_ours() {
    if no_tmux() {
        return;
    }
    let w = World::new("opens");
    let b = w.open(B, "two");
    let text = format!(
        "\x1b]8;;{}\x1b\\to-two\x1b]8;;\x1b\\\n\x1b]8;;https://example.com/x\x1b\\web-link\x1b]8;;\x1b\\\n",
        link(B)
    );
    // Of another program on this machine, or no full id: not ours, so its own.
    let near = [
        ("other-port", format!("http://localhost:3000/c/{B}")),
        ("short-id", format!("http://localhost:{PORT}/c/abc")),
        ("more-path", format!("{}/x", link(B))),
    ];
    let more = near
        .iter()
        .map(|(n, a)| format!("\x1b]8;;{a}\x1b\\{n}\x1b]8;;\x1b\\\n"));
    let text = text + &more.collect::<String>();
    std::fs::write(w.root.join("links"), text).unwrap();
    // It notes each release, by what a mouse report of one ends with: an `m`.
    script(
        &w.root.join("bin/opener"),
        &format!(
            r#"cat '{root}/links'; stty raw -echo; printf '\033[?1003h\033[?1006h'
while c=$(dd bs=1 count=1 2>/dev/null); do [ "$c" = m ] && echo open >> '{root}/opened'; done"#,
            root = w.root.display()
        ),
    );
    let page = w.window("one", "opener");
    wait_for("the program", || {
        let on = w.tmux(&["display-message", "-p", "-t", &page, "#{mouse_any_flag}"]);
        (on == "1").then_some(())
    });
    w.attach(&page);
    let opened = || {
        let log = std::fs::read_to_string(w.root.join("opened")).unwrap_or_default();
        log.lines().count()
    };
    for modifiers in [0, 4, 8, 12, 16, 20, 24, 28] {
        w.mouse("to-two", 0, modifiers);
        w.goes_to(&b);
        w.key(&["C-b", "b"]);
        w.goes_to(&page);
    }
    assert_eq!(opened(), 0);
    // Any other link is the program's, also right after ours.
    for (n, modifiers) in [0, 8, 16].into_iter().enumerate() {
        w.mouse("web-link", 0, modifiers);
        wait_for("the program to open it", || {
            (opened() == n + 1).then_some(())
        });
    }
    for (n, (name, _)) in near.iter().enumerate() {
        w.click(name);
        wait_for(name, || (opened() == n + 4).then_some(()));
    }
    assert_eq!(w.at(), page);
}

#[test]
fn a_sleeping_one_is_shown_and_not_woken() {
    if no_tmux() {
        return;
    }
    let w = World::new("slp");
    // What `hive sleep` leaves: the record, and the view in a window.
    w.transcript(B, "two");
    w.overlays(json!({ B: w.asleep("two") }));
    let view = format!("'{}' sleep-view {B}; exec sh", env!("CARGO_BIN_EXE_hive"));
    let b = w.window("two", &view);
    let page = w.page("one", &[("to-two", &link(B))]);
    w.attach(&page);
    w.click("to-two");
    w.goes_to(&b);
    w.sees("Enter loads Claude");
    assert_eq!(w.started(), 0);
    assert!(!w.cache("conversations.json")["conversations"][B]["asleep"].is_null());
}

#[test]
fn a_closed_one_is_shown_in_a_popup_and_enter_reopens_it() {
    if no_tmux() {
        return;
    }
    let w = World::new("cls");
    w.transcript(B, "two");
    let page = w.page("one", &[("to-two", &link(B))]);
    w.attach(&page);
    let panes = w.panes();

    w.click("to-two");
    w.sees("The answer is 42");
    w.sees("closed · last used");
    w.sees("Enter reopens it");
    // A click in it does nothing.
    w.raw("\x1b[<0;50;15M\x1b[<0;50;15m");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!((w.panes(), w.started(), w.at()), (panes, 0, page.clone()));
    w.key(&["Escape"]);
    wait_for("the popup to close", || {
        (!w.seen().contains("The answer is 42")).then_some(())
    });

    w.click("to-two");
    w.sees("Enter reopens it");
    w.key(&["Enter"]);
    wait_for("its Claude", || (w.started() == 1).then_some(()));
    wait_for("the client to go there", || (w.at() != page).then_some(()));
    w.sees(&format!("Claude runs {B}"));
    w.key(&["C-b", "b"]);
    w.goes_to(&page);
    // It runs now, so the same link goes to its window.
    w.click("to-two");
    w.sees(&format!("Claude runs {B}"));
    assert_eq!(w.started(), 1);
}

#[test]
fn enter_goes_to_one_that_was_opened_meanwhile() {
    if no_tmux() {
        return;
    }
    let w = World::new("mean");
    w.transcript(B, "two");
    let page = w.page("one", &[("to-two", &link(B))]);
    w.attach(&page);
    w.click("to-two");
    w.sees("Enter reopens it");
    let b = w.open(B, "two");
    w.key(&["Enter"]);
    w.goes_to(&b);
    w.sees(&format!("Claude runs {B}"));
    assert_eq!(w.started(), 1, "only the one that was opened by hand");
}

/// A popup and the page ask for the same closed conversation at the same time.
#[test]
fn two_that_reopen_it_at_once_start_one_claude() {
    if no_tmux() {
        return;
    }
    let w = World::new("race");
    w.transcript(B, "two");
    // A Claude that is slow to start is not seen by the next look.
    let fake = w.root.join("bin/claude");
    let slow = std::fs::read_to_string(&fake)
        .unwrap()
        .replace("while [ $# -gt 0 ]", "sleep 1\nwhile [ $# -gt 0 ]");
    std::fs::write(&fake, slow).unwrap();
    let page = w.page("one", &[]);
    w.attach(&page);
    let web = w.web();
    let client = w.client();
    let body = json!({ "id": B }).to_string();
    std::thread::scope(|s| {
        for _ in 0..2 {
            s.spawn(|| assert!(w.hive(&["link-open", "--client", &client, B]).0));
            s.spawn(|| {
                let (_, said) = web.ask("POST", "/api/resume", &body);
                assert!(said.contains(r#""ok":true"#), "{said}");
            });
        }
    });
    assert_eq!(w.started(), 1);
    w.sees(&format!("Claude runs {B}"));
}

#[test]
fn a_reopen_that_fails_is_said_in_the_popup() {
    if no_tmux() {
        return;
    }
    let w = World::new("fail");
    w.transcript(B, "two");
    let page = w.page("one", &[("to-two", &link(B))]);
    w.attach(&page);
    w.click("to-two");
    w.sees("Enter reopens it");
    let _daemon = w.held(B);
    w.key(&["Enter"]);
    w.sees("is in foreman (two/lane)");
    w.sees("Enter reopens it");
    assert_eq!((w.started(), w.at()), (0, page.clone()));
    w.key(&["Escape"]);
    wait_for("the popup to close", || {
        (!w.seen().contains("Enter reopens it")).then_some(())
    });
}

/// After a reboot, say: it sleeps and no window shows it.
#[test]
fn enter_wakes_a_sleeping_one_that_has_no_window() {
    if no_tmux() {
        return;
    }
    let w = World::new("wake");
    w.transcript(B, "two");
    w.overlays(json!({ B: w.asleep("two") }));
    let current = w.window("two", "exec sh");
    let page = w.page("one", &[("to-two", &link(B))]);
    w.attach(&page);
    w.click("to-two");
    w.sees("● asleep");
    assert_eq!(w.started(), 0);
    w.key(&["Enter"]);
    w.sees(&format!("Claude runs {B}"));
    assert_ne!(w.at(), current);
    assert_eq!(w.started(), 1);
    assert!(w.cache("conversations.json")["conversations"][B]["asleep"].is_null());
}

/// Lists leave it out: it is old, and no project claims its folder.
#[test]
fn an_old_one_is_found_by_every_way() {
    if no_tmux() {
        return;
    }
    let w = World::new("old");
    std::fs::create_dir_all(w.root.join("away")).unwrap();
    w.old_transcript(D, "away", 90);
    let printed = format!("[Td]({})\n", link(D));
    assert_eq!(w.hive(&["link", &D[..8]]), (true, printed));
    let web = w.web();
    let (_, list) = web.ask("GET", "/api/conversations", "");
    assert!(!list.contains(D), "{list}");
    let (_, one) = web.ask("GET", &format!("/api/conversation?id={D}"), "");
    assert!(one.contains(D) && one.contains("closed"), "{one}");
    let (_, none) = web.ask("GET", &format!("/api/conversation?id={A}"), "");
    assert_eq!(none, "null");
    let page = w.page("one", &[("to-old", &link(D))]);
    w.attach(&page);
    w.click("to-old");
    w.sees("closed · last used");
    assert_eq!(w.started(), 0);
}

#[test]
fn setup_knows_its_keys_again_and_leaves_another_ones_alone() {
    if no_tmux() {
        return;
    }
    let w = World::new("keys");
    w.window("one", "exec sh");
    let own = "set -g mouse on\nbind-key B run-shell \"hive link-back --client x\"\n";
    let conf = w.root.join("home/.tmux.conf");
    std::fs::write(&conf, own).unwrap();
    let setup = |says: &[&str]| {
        let (ok, said) = w.hive(&["setup", "-y"]);
        for s in says {
            assert!(ok && said.contains(s), "no {s:?} in {said}");
        }
    };
    let has = |verb: &str| w.tmux(&["list-keys"]).matches(verb).count();
    let keys = || (has(" link-click "), has(" link-back "));
    let text = || std::fs::read_to_string(&conf).unwrap();
    let all_set = "[ok]      tmux keys of links";
    // Each key of the person's own, the second time too.
    w.tmux(&["bind-key", "b", "display-message", "mine"]);
    w.tmux(&["bind-key", "-n", "MouseUp1Pane", "display-message", "mine"]);
    let skipped = ["[skipped] tmux prefix+b", "[skipped] tmux MouseUp1Pane"];
    setup(&skipped);
    assert_eq!((keys(), has("mine")), ((7, 0), 2));
    let before = text();
    setup(&[&skipped[..], &[all_set]].concat());
    assert_eq!((keys(), has("mine"), text()), ((7, 0), 2, before));

    w.tmux(&["unbind-key", "b"]);
    w.tmux(&["unbind-key", "-n", "MouseUp1Pane"]);
    setup(&["their file is not up to date"]);
    assert_eq!(keys(), (8, 1));
    setup(&[all_set]);
    // The address has the port in it.
    let config = w.root.join("home/.hive/config.toml");
    std::fs::write(config, "[web]\nport = 1234\n").unwrap();
    setup(&["their file is not up to date"]);
    assert_eq!((keys(), has("localhost:1234/c/")), ((8, 1), 8));
    setup(&[all_set]);

    let file = w.root.join("home/.hive/link-keys.tmux");
    assert!(file.exists() && text().starts_with(own));
    assert!(w.hive(&["uninstall", "-y"]).0);
    assert_eq!((keys(), file.exists()), ((0, 0), false));
    assert_eq!(text().trim_end(), own.trim_end());
}

/// Nothing is written that would lose the person's config, or bind a key they use.
#[test]
fn setup_leaves_the_config_alone_when_it_cant_tell() {
    if no_tmux() {
        return;
    }
    let w = World::new("cant");
    let conf = w.root.join("home/.tmux.conf");
    let file = w.root.join("home/.hive/link-keys.tmux");
    // No tmux runs: the one that it starts to list the keys knows those of the config.
    std::fs::write(&conf, "bind-key b display mine\n").unwrap();
    let (ok, said) = w.hive(&["setup", "-y"]);
    assert!(ok && said.contains("from the next tmux start"), "{said}");
    assert!(said.contains("[skipped] tmux prefix+b"), "{said}");
    let keys = std::fs::read_to_string(&file).unwrap();
    assert!(
        keys.contains("link-click") && !keys.contains("link-back"),
        "{keys}"
    );
    w.window("one", "exec sh");
    let list = w.tmux(&["list-keys"]);
    assert_eq!(
        (
            list.matches(" link-click ").count(),
            list.matches("mine").count()
        ),
        (8, 1)
    );

    // A config that is no text is not written over.
    std::fs::remove_file(&file).unwrap();
    let text = b"set -g status-left \"\xff\"\nbind-key b display mine\n";
    std::fs::write(&conf, text).unwrap();
    let (_, said) = w.hive(&["setup", "-y"]);
    assert!(
        said.contains("The link keys are not all installed") && said.contains("can't be read"),
        "{said}"
    );
    assert_eq!(
        (std::fs::read(&conf).unwrap(), file.exists()),
        (text.to_vec(), false)
    );
}

/// The first version passed the release on, and its lines were pasted into `~/.tmux.conf`.
#[test]
fn setup_replaces_the_older_click() {
    if no_tmux() {
        return;
    }
    let w = World::new("old");
    w.window("one", "exec sh");
    let click = "bind-key -n MouseUp1Pane if-shell -F \
        '#{m|r:^http://localhost:[0-9]+/c/[0-9a-fA-F-]+$,#{mouse_hyperlink}}' { send-keys -M ; \
        run-shell -b \"'/x/hive' link-click --client '#{client_tty}' '#{mouse_hyperlink}'\" } \
        { send-keys -M }";
    let back = "bind-key b run-shell -b \"'/x/hive' link-back --client '#{client_tty}'\"";
    let conf = w.root.join("home/.tmux.conf");
    let text = format!("set -g mouse on\n# Links\n{click}\n{back}\nset -g base-index 1\n");
    std::fs::write(&conf, text).unwrap();
    w.tmux(&["source-file", conf.to_str().unwrap()]);
    assert!(
        w.tmux(&["list-keys"]).contains("/x/hive' link-click"),
        "the old form is bound"
    );

    let (ok, said) = w.hive(&["setup", "-y"]);
    assert!(
        ok && said.contains("an older version of them to replace"),
        "{said}"
    );
    let now = std::fs::read_to_string(&conf).unwrap();
    let source = w.root.join("home/.hive/link-keys.tmux");
    let want = format!(
        "set -g mouse on\n# Links\nsource-file '{}'\nset -g base-index 1\n",
        source.display()
    );
    assert!(now.starts_with(&want), "{now}");
    assert!(
        !now.contains("link-click") && !now.contains("link-back"),
        "{now}"
    );
    let keys = w.tmux(&["list-keys"]);
    assert!(!keys.contains("/x/hive"), "{keys}");
    assert_eq!(keys.matches(" link-click ").count(), 8);
    let line = keys.lines().find(|l| l.contains(" MouseUp1Pane ")).unwrap();
    let before = line.split("link-click").next().unwrap();
    assert!(
        !before.contains("send-keys"),
        "the program would get the release: {line}"
    );
    // A tmux that starts anew reads the same.
    w.tmux(&["unbind-key", "-n", "MouseUp1Pane"]);
    w.tmux(&["source-file", conf.to_str().unwrap()]);
    assert_eq!(w.tmux(&["list-keys"]).matches(" link-click ").count(), 8);
}

#[test]
fn a_frozen_one_is_shown_and_enter_thaws_it() {
    if no_tmux() {
        return;
    }
    let w = World::new("frz");
    w.transcript(B, "two");
    let entry = json!({"session_name": "P two", "cwd": w.root.join("two"),
        "claude_session_id": B, "note": "until #(touch x) monday",
        "frozen_at": chrono::Utc::now().to_rfc3339()});
    let file = w.root.join("home/.hive/cache/frozen.json");
    std::fs::write(file, json!({"frozen": {B: entry}}).to_string()).unwrap();
    let page = w.page("one", &[("to-two", &link(B))]);
    w.attach(&page);
    w.click("to-two");
    w.sees("until #(touch x) monday");
    assert_eq!(w.started(), 0);
    w.key(&["Enter"]);
    wait_for("the thaw", || {
        (w.started() == 1 && !w.cache("frozen.json").to_string().contains(B)).then_some(())
    });
    w.sees(&format!("Claude runs {B}"));
}

#[test]
fn a_link_that_is_not_to_a_conversation_here_opens_nothing() {
    if no_tmux() {
        return;
    }
    let w = World::new("bad");
    w.transcript(B, "two");
    w.transcript(D, "two");
    let _daemon = w.held(B);
    // A child that runs on another machine.
    w.overlays(json!({C: {"remote": "pc"}}));

    let trap = w.root.join("trap");
    let t = trap.display();
    let hostile = [
        format!("{}'; touch {t}; '", link(A)),
        format!("{}$(touch {t})", link(A)),
        format!("{}#(touch {t})", link(A)),
        format!("{}\" ; run-shell \"touch {t}", link(A)),
        format!("http://localhost:{PORT}/c/`touch {t}`"),
        format!("http://localhost:1/c/{D}"),
        format!("http://localhost:{PORT}/c/{}", &D[..8]),
    ];
    let names: Vec<String> = (0..hostile.len()).map(|i| format!("bad-{i}")).collect();
    let (unknown, held, away, good) = (link(A), link(B), link(C), link(D));
    let mut links = vec![
        ("unknown", unknown.as_str()),
        ("held", &held),
        ("away", &away),
        ("good", &good),
    ];
    links.extend(
        names
            .iter()
            .zip(&hostile)
            .map(|(n, h)| (n.as_str(), h.as_str())),
    );
    let page = w.page("one", &links);
    w.attach(&page);
    let panes = w.panes();
    for (text, says) in [
        ("unknown", "no conversation aaaaaaaa"),
        ("held", "in foreman (two/lane)"),
        ("away", "is on pc"),
    ] {
        w.click(text);
        w.sees(says);
    }
    // The one that the last two name does open, by its own link. So long is waited for theirs.
    let took = Instant::now();
    w.click("good");
    w.sees("The answer is 42");
    let took = took.elapsed() + Duration::from_millis(200);
    w.key(&["Escape"]);
    wait_for("the popup to close", || {
        (!w.seen().contains("The answer is 42")).then_some(())
    });
    for name in &names {
        w.click(name);
        std::thread::sleep(took);
        assert!(!w.seen().contains("The answer is 42"), "{name} opened it");
        assert!(!trap.exists(), "{name} ran a command");
    }
    assert_eq!((w.panes(), w.started(), w.at()), (panes, 0, page.clone()));
    assert!(!w.seen().contains("The answer is 42"));
}

#[test]
fn a_link_is_printed_and_the_dashboard_has_its_page() {
    if no_tmux() {
        return;
    }
    let w = World::new("web");
    w.transcript(B, "two");
    w.transcript(D, "one");
    w.overlays(json!({C: {"remote": "pc"}}));
    let printed = format!("[Tb]({})\n", link(B));
    for id in [B, &B[..8]] {
        assert_eq!(w.hive(&["link", id]), (true, printed.clone()));
    }
    let more = format!("[Td]({})\n[cccccccc]({})\n", link(D), link(C));
    assert_eq!(w.hive(&["link", D, "cccc"]), (true, more));
    // Nothing is printed of a list with a wrong one.
    let (ok, said) = w.hive(&["link", B, A]);
    assert!(
        !ok && said.contains("no conversation") && !said.contains("http"),
        "{said}"
    );
    let mut own = w.cmd(env!("CARGO_BIN_EXE_hive"));
    let own = own.arg("link").env("CLAUDE_CODE_SESSION_ID", B).output();
    assert_eq!(String::from_utf8_lossy(&own.unwrap().stdout), printed);

    let web = w.web();
    let (status, page) = web.ask("GET", &format!("/c/{B}"), "");
    assert!(
        status.contains(" 200 ") && page.contains("startAtLink"),
        "{status}"
    );
    for no in ["/c/".to_string(), "/c/bbbbbbbb".into(), format!("/c/{B}/x")] {
        let (status, _) = web.ask("GET", &no, "");
        assert!(status.contains(" 404 "), "{no}: {status}");
    }
    assert_eq!(w.started(), 0);
    assert!(w.panes().is_empty(), "a page opens no window");
}
