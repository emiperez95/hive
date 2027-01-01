//! Links to conversations, end to end: a private `$HOME` and tmux server, the keys that
//! `hive setup` installs there, a client that is attached in a window of its own, and clicks
//! sent to that client as a terminal sends them.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
const C: &str = "cccccccc-0000-4000-8000-000000000003";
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
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-lnk-{tag}-{}", std::process::id()));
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
        let cwd = self.root.join(p);
        let slug = cwd.to_str().unwrap().replace('/', "-");
        let dir = self.root.join("home/.claude/projects").join(slug);
        std::fs::create_dir_all(&dir).unwrap();
        let at = chrono::Utc::now().to_rfc3339();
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

    fn sees(&self, text: &str) {
        let t = Instant::now();
        while !self.seen().contains(text) {
            let s = self.seen();
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "no {text:?} in:\n{s}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Press the button on `text`, and let it go `right` cells further on.
    fn drag(&self, text: &str, right: usize) {
        self.sees(text);
        let seen = self.seen();
        let (y, line) = seen
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(text))
            .unwrap();
        let x = line.find(text).unwrap() + 2;
        let y = y + 1;
        self.raw(&format!("\x1b[<0;{x};{y}M"));
        if right > 0 {
            self.raw(&format!("\x1b[<32;{};{y}M", x + right));
        }
        self.raw(&format!("\x1b[<0;{};{y}m", x + right));
    }

    fn click(&self, text: &str) {
        self.drag(text, 0);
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

    fn cache(&self, file: &str) -> Value {
        let p = self.root.join("home/.hive/cache").join(file);
        serde_json::from_str(&std::fs::read_to_string(p).unwrap_or_default()).unwrap_or_default()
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
    let page = w.page("one", &[("to-two", &link(B)), ("to-one", &link(C))]);
    w.attach(&page);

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
    // The program gets the click on a link as well, and the window it opens gets none of it.
    let before = w.screen(&b);
    w.click("to-two");
    w.goes_to(&b);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(w.screen(&b), before);
}

#[test]
fn a_sleeping_one_is_shown_and_not_woken() {
    if no_tmux() {
        return;
    }
    let w = World::new("slp");
    // What `hive sleep` leaves: the record, and the view in a window.
    w.transcript(B, "two");
    let asleep = json!({"conversations": {B: {"asleep": {"at": chrono::Utc::now().to_rfc3339(),
        "session_name": "P two", "cwd": w.root.join("two")}}}});
    let file = w.root.join("home/.hive/cache/conversations.json");
    std::fs::write(file, asleep.to_string()).unwrap();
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
    // A click in it does nothing, and neither does a second one on the link.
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
    // Held by foreman: its daemon is a process with its name and `serve`.
    w.transcript(B, "two");
    let home = w.root.join("home/.local/state/foreman");
    std::fs::create_dir_all(&home).unwrap();
    script(&w.root.join("bin/foreman"), "sleep 600");
    let daemon = support::Group::start(w.cmd("foreman").arg("serve"));
    let held = json!({"pid": daemon.id(), "conversations": {B: {"key": "two/lane", "project": "two",
        "cwd": w.root.join("two"), "lane": "lane"}}});
    std::fs::write(home.join("held.json"), held.to_string()).unwrap();
    // A child that runs on another machine.
    let away = json!({"conversations": {C: {"remote": "pc"}}});
    let file = w.root.join("home/.hive/cache/conversations.json");
    std::fs::write(file, away.to_string()).unwrap();

    let trap = w.root.join("trap");
    let t = trap.display();
    let hostile = [
        format!("{}'; touch {t}; '", link(A)),
        format!("{}$(touch {t})", link(A)),
        format!("{}#(touch {t})", link(A)),
        format!("{}\" ; run-shell \"touch {t}", link(A)),
        format!("http://localhost:{PORT}/c/`touch {t}`"),
        format!("http://localhost:1/c/{B}"),
        format!("http://localhost:{PORT}/c/{}", &B[..8]),
    ];
    let names: Vec<String> = (0..hostile.len()).map(|i| format!("bad-{i}")).collect();
    let (unknown, held, away) = (link(A), link(B), link(C));
    let mut links = vec![
        ("unknown", unknown.as_str()),
        ("held", &held),
        ("away", &away),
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
    for name in &names {
        w.click(name);
        std::thread::sleep(Duration::from_millis(300));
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
    let printed = format!("[Tb]({})\n", link(B));
    for id in [B, &B[..8]] {
        assert_eq!(w.hive(&["link", id]), (true, printed.clone()));
    }
    let (ok, said) = w.hive(&["link", A]);
    assert!(!ok && said.contains("no conversation"), "{said}");

    let port = {
        let any = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        any.local_addr().unwrap().port()
    };
    let mut web = w.cmd(env!("CARGO_BIN_EXE_hive"));
    web.args(["web", "--port", &port.to_string(), "--bind", "127.0.0.1"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _web = support::Group::start(&mut web);
    wait_for("the dashboard", || {
        std::net::TcpStream::connect(("127.0.0.1", port)).ok()
    });
    let get = |path: &str| {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(s, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    };
    let page = get(&format!("/c/{B}"));
    assert!(page.contains("200") && page.contains("CONV_PATH"));
    for no in ["/c/".to_string(), "/c/bbbbbbbb".into(), format!("/c/{B}/x")] {
        assert!(
            get(&no).starts_with("HTTP/1.0 404") || get(&no).contains(" 404 "),
            "{no}"
        );
    }
    assert_eq!(w.started(), 0);
    assert!(w.panes().is_empty(), "a page opens no window");
}
