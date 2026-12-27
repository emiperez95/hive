//! What must not be lost: a window that is not the one meant, an entry another hive has just
//! written, commits that exist only in a worktree. A private `$HOME`, a private tmux server
//! and a fake `claude`.
//!
//! The `tmux` that hive finds is a wrapper of the real one that can be told to do something
//! right before a kill, or to hold one call back ([`World::before_kill`], [`World::hold`]):
//! that puts the other hive, or tmux renumbering, exactly in between.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

mod support;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const HIVE: &str = env!("CARGO_BIN_EXE_hive");
const A: &str = "aaaaaaaa-1111-4111-8111-111111111111";
const B: &str = "bbbbbbbb-1111-4111-8111-111111111111";
const C: &str = "cccccccc-1111-4111-8111-111111111111";
const D: &str = "dddddddd-1111-4111-8111-111111111111";
const E: &str = "eeeeeeee-1111-4111-8111-111111111111";
/// The session of worktree `front/feat`.
const FEAT: &str = "F [front] feat";

struct World {
    root: PathBuf,
    /// The real tmux.
    tmux: String,
    web: Option<(Child, u16)>,
}

impl World {
    /// Project `front`: a git repo whose `main` is on a remote.
    fn new(tag: &str) -> World {
        // Canonical: a pane's cwd is the resolved path. Short: a socket path is limited.
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-safe-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "home/.hive/cache", "tmux", "front", "net"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let tmux = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v tmux"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let w = World {
            root,
            tmux: tmux.trim().to_string(),
            web: None,
        };
        let r = w.root.display();
        // Like Claude: its session record and its transcript.
        w.script(
            "claude",
            r#"cfg="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
id=
while [ $# -gt 0 ]; do
  case "$1" in --session-id|--resume) id=$2; shift;; esac
  shift
done
slug=$(printf %s "$PWD" | tr / -)
mkdir -p "$cfg/sessions" "$cfg/projects/$slug"
t="$cfg/projects/$slug/$id.jsonl"
[ -e "$t" ] || printf '{"type":"user","cwd":"%s","sessionId":"%s","timestamp":"%s","message":{"role":"user","content":"hi"}}\n' "$PWD" "$id" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$t"
printf '{"pid":%s,"sessionId":"%s","status":"idle"}' $$ "$id" > "$cfg/sessions/$$.json"
sleep 600
"#,
        );
        w.script(
            "tmux",
            &format!(
                r#"case " $* " in *" kill-window "*)
  if mv '{r}/before-kill' '{r}/before-kill.ran' 2>/dev/null; then sh '{r}/before-kill.ran'; fi;;
esac
if [ -e '{r}/broken' ]; then
  case " $* " in *" list-panes "*) echo 'lost server' >&2; exit 1;; esac
fi
word=$(cat '{r}/hold' 2>/dev/null)
if [ -n "$word" ]; then
  case " $* " in *" $word "*)
    if mkdir '{r}/held' 2>/dev/null; then
      while [ -e '{r}/hold' ]; do sleep 0.05; done
    fi;;
  esac
fi
exec '{}' "$@"
"#,
                w.tmux
            ),
        );
        std::fs::write(
            w.root.join("home/.hive/projects.toml"),
            format!(
                "[projects.front]\nemoji = \"F\"\nproject_root = \"{r}/front\"\n\
                 worktrees_dir = \"{r}/wt\"\n\n\
                 [projects.net]\nemoji = \"N\"\nproject_root = \"{r}/net\"\n\
                 worktrees_dir = \"{r}/wtn\"\n"
            ),
        )
        .unwrap();
        for p in ["front", "net"] {
            let (dir, remote) = (w.root.join(p), w.root.join(format!("{p}.git")));
            let remote = remote.to_str().unwrap();
            git(&w.root, &["init", "-q", "--bare", "-b", "main", remote]);
            git(&dir, &["init", "-q", "-b", "main"]);
            git(&dir, &["commit", "-q", "--allow-empty", "-m", "x"]);
            git(&dir, &["remote", "add", "origin", remote]);
            git(&dir, &["push", "-q", "origin", "main"]);
        }
        w
    }

    fn script(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let file = self.root.join("bin").join(name);
        std::fs::write(&file, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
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

    /// `hive <args>`, answering `input` to a prompt.
    fn hive(&self, args: &[&str], input: &str) -> (bool, String) {
        let mut c = self
            .cmd(HIVE)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = c.stdin.take().unwrap().write_all(input.as_bytes());
        let out = c.wait_with_output().unwrap();
        let (o, e) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        (out.status.success(), format!("{o}{e}"))
    }

    fn ok(&self, args: &[&str]) -> String {
        let (ok, out) = self.hive(args, "");
        assert!(ok, "hive {args:?} failed: {out}");
        out
    }

    /// The real tmux, past the wrapper.
    fn tmux(&self, args: &[&str]) -> String {
        let out = self.cmd(&self.tmux).args(args).output().unwrap();
        assert!(out.status.success(), "tmux {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A window of `session` running conversation `id` in `dir`; its pane.
    fn claude(&self, session: &str, id: &str, dir: &Path) -> String {
        let run = format!("claude --resume {id}");
        let has = self
            .cmd(&self.tmux)
            .args(["has-session", "-t", &format!("={session}")])
            .output()
            .unwrap();
        let target = format!("={session}:");
        let how: &[&str] = if has.status.success() {
            &["new-window", "-d", "-t", &target]
        } else {
            &["new-session", "-d", "-x", "200", "-y", "50", "-s", session]
        };
        let rest = ["-P", "-F", "#{pane_id}", "-c", dir.to_str().unwrap(), &run];
        let pane = self.tmux(&[how, &rest].concat());
        self.wait_live(id);
        pane
    }

    fn wait_live(&self, id: &str) {
        wait_for("the conversation to be seen", || {
            let all = self.ok(&["overview", "--json"]);
            let all: serde_json::Value = serde_json::from_str(&all).unwrap();
            let live = |c: &serde_json::Value| c["id"] == id && c["state"] != "closed";
            all["projects"]
                .as_array()?
                .iter()
                .flat_map(|p| p["places"].as_array().unwrap())
                .flat_map(|p| p["conversations"].as_array().unwrap())
                .any(live)
                .then_some(())
        });
    }

    /// Every pane there is.
    fn panes(&self) -> Vec<String> {
        let out = self
            .cmd(&self.tmux)
            .args(["list-panes", "-a", "-F", "#{pane_id}"])
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&out.stdout);
        out.lines().map(str::to_string).collect()
    }

    /// The first two windows of `session` trade places, as when tmux renumbers them.
    fn swap(&self, session: &str) {
        let swap = self.swap_args(session);
        self.tmux(&swap.iter().map(String::as_str).collect::<Vec<_>>());
    }

    fn swap_args(&self, session: &str) -> Vec<String> {
        let index = "#{window_index}";
        let list = self.tmux(&["list-windows", "-t", &format!("={session}"), "-F", index]);
        let at: Vec<String> = list.lines().map(|i| format!("={session}:{i}")).collect();
        ["swap-window", "-d", "-s", &at[0], "-t", &at[1]]
            .map(str::to_string)
            .to_vec()
    }

    /// Have the two windows of `session` trade places right before hive's next kill.
    fn before_kill(&self, session: &str) {
        let swap = self.swap_args(session);
        let words: Vec<String> = swap.iter().map(|w| format!("'{w}'")).collect();
        let line = format!("'{}' {}", self.tmux, words.join(" "));
        std::fs::write(self.root.join("before-kill"), line).unwrap();
    }

    /// Hold the next tmux call with `word` in it until [`World::release`].
    fn hold(&self, word: &str) {
        std::fs::write(self.root.join("hold"), word).unwrap();
    }

    fn wait_held(&self) {
        wait_for("the tmux call to be held", || {
            self.root.join("held").exists().then_some(())
        });
    }

    fn release(&self) {
        let _ = std::fs::remove_file(self.root.join("hold"));
        let _ = std::fs::remove_dir(self.root.join("held"));
    }

    fn cache(&self, file: &str) -> serde_json::Value {
        let file = self.root.join("home/.hive/cache").join(file);
        serde_json::from_str(&std::fs::read_to_string(file).unwrap_or_default()).unwrap_or_default()
    }

    fn frozen(&self, id: &str) -> serde_json::Value {
        self.cache("frozen.json")["frozen"][id].clone()
    }

    fn start_web(&mut self) {
        let any = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = any.local_addr().unwrap().port();
        drop(any);
        let child = self
            .cmd(HIVE)
            .args(["web", "--port", &port.to_string(), "--bind", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.web = Some((child, port));
        wait_for("web server up", || {
            std::net::TcpStream::connect(("127.0.0.1", port)).ok()
        });
    }

    fn http(&self, method: &str, path: &str, body: &str) -> serde_json::Value {
        let port = self.web.as_ref().unwrap().1;
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let len = body.len();
        write!(
            s,
            "{method} {path} HTTP/1.0\r\nHost: x\r\nContent-Length: {len}\r\n\r\n{body}"
        )
        .unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let out = String::from_utf8_lossy(&out).into_owned();
        let json = out.split_once("\r\n\r\n").map_or("", |x| x.1);
        serde_json::from_str(json).unwrap_or_else(|_| panic!("{path} answered {out:?}"))
    }

    fn post(&self, path: &str, body: serde_json::Value) -> serde_json::Value {
        self.http("POST", path, &body.to_string())
    }

    /// The window that `/api/active` shows for `id`, once it does: what a page posts.
    fn listed(&self, id: &str) -> serde_json::Value {
        wait_for("the dashboard to list it", || {
            let active = self.http("GET", "/api/active", "");
            let windows = active.as_array()?.iter().flat_map(|s| {
                let name = s["name"].clone();
                s["windows"].as_array().unwrap().iter().map(move |w| {
                    serde_json::json!({
                        "session": name, "window_index": w["window_index"],
                        "window_name": w["window_name"], "cwd": w["cwd"],
                        "session_id": w["session_id"],
                    })
                })
            });
            windows.into_iter().find(|w| w["session_id"] == id)
        })
    }

    /// Worktree `front/feat`, registered, on a branch that is on the remote.
    fn feat(&self) -> PathBuf {
        self.ok(&["wt", "new", "front", "feat", "--no-startup", "--no-switch"]);
        let wt = self.root.join("wt/feat");
        git(&wt, &["push", "-q", "origin", "feat"]);
        wt
    }

    /// `hive close --delete-worktree` of a conversation of `front/feat`.
    fn close_with_worktree(&self, id: &str) -> String {
        self.ok(&["close", "--now", "--delete-worktree", "--id", id])
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.release();
        if let Some((mut c, _)) = self.web.take() {
            let _ = c.kill();
            let _ = c.wait();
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
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

// ── 1. A kill hits the window it was meant for ──────────────────────────────────────

#[test]
fn closing_and_freezing_hit_their_own_window_when_tmux_renumbers() {
    if no_tmux() {
        return;
    }
    let w = World::new("cli");
    let front = w.root.join("front");
    let a = w.claude("s", A, &front);
    let b = w.claude("s", B, &front);
    let c = w.claude("s", C, &front);

    w.before_kill("s");
    w.ok(&["close", "--now", "--id", A]);
    assert_eq!(
        w.panes(),
        [b.clone(), c.clone()],
        "{a} was the one to close"
    );

    w.before_kill("s");
    w.ok(&["freeze", "--now", "--id", B, "--", "later"]);
    assert_eq!(w.panes(), [c], "{b} was the one to freeze");
    assert_eq!(w.frozen(B)["note"], "later");
}

/// The list the dashboard acts on is held back while the windows change under it.
#[test]
fn the_dashboard_closes_the_conversation_it_was_asked_to_or_nothing() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("web");
    let front = w.root.join("front");
    let a = w.claude("s", A, &front);
    let b = w.claude("s", B, &front);
    let c = w.claude("s", C, &front);
    w.start_web();
    let (on_a, on_c) = (w.listed(A), w.listed(C));
    w.hold("list-panes");
    w.wait_held();

    w.swap("s");
    // The index it is named by is another window's by now.
    let ok = serde_json::json!({ "ok": true });
    assert_eq!(w.post("/api/freeze", on_a), ok);
    assert_eq!(w.panes(), [b.as_str(), &c], "{a} was the one to freeze");
    assert!(w.frozen(A).is_object());

    w.swap("s");
    let close = |id: &str| w.post("/api/close-window", serde_json::json!({ "id": id }));
    assert_eq!(close(B), ok);
    assert_eq!(w.panes(), [c.as_str()], "{b} was the one to close");

    // The window is still there, with another conversation in it.
    let other = format!("claude --resume {D}");
    w.tmux(&["respawn-pane", "-k", "-t", &c, &other]);
    w.wait_live(D);
    let no = close(C);
    let why = no["error"].as_str().unwrap_or_default();
    assert!(why.contains("nothing was closed"), "{no}");
    let no = w.post("/api/freeze", on_c);
    let why = no["error"].as_str().unwrap_or_default();
    assert!(why.contains("nothing was frozen"), "{no}");
    assert!(w.frozen(C).is_null());
    assert_eq!(w.panes(), [c]);
}

/// `Del` and `z` keep the row they were pressed on while they ask; tmux may renumber
/// meanwhile, and another Claude may take the window over.
#[test]
fn the_tui_closes_and_freezes_the_row_it_asked_about() {
    if no_tmux() {
        return;
    }
    let w = World::new("tui");
    let front = w.root.join("front");
    let a = w.claude("s", A, &front);
    let b = w.claude("s", B, &front);
    w.tmux(&["new-session", "-d", "-x", "160", "-y", "40", "-s", "tui"]);
    let tui = w.tmux(&["list-panes", "-t", "=tui:", "-F", "#{pane_id}"]);
    let keys = |k: &[&str]| w.tmux(&[&["send-keys", "-t", &tui], k].concat());
    let shows = |what: &str| {
        let t = Instant::now();
        loop {
            let screen = w.tmux(&["capture-pane", "-p", "-t", &tui]);
            if screen.contains(what) {
                return screen;
            }
            assert!(t.elapsed() < Duration::from_secs(20), "no {what}: {screen}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    // The row under the cursor is the one the prompt names, by its window.
    let first = w.tmux(&["display-message", "-p", "-t", &a, "#{window_index}"]);
    let row = |asked: &str| {
        if asked.contains(&format!("win {first}")) {
            (A, a.clone(), b.clone())
        } else {
            (B, b.clone(), a.clone())
        }
    };
    keys(&[HIVE, "Enter"]);
    shows(&A[..8]);

    // Taken over by another conversation: refused, and it says so.
    keys(&["Down", "DC"]);
    let (id, mine, other) = row(&shows("Close this conversation?"));
    let claude = format!("claude --resume {C}");
    w.tmux(&["respawn-pane", "-k", "-t", &mine, &claude]);
    w.wait_live(C);
    keys(&["y"]);
    shows("not closed");
    assert!(w.panes().contains(&mine) && w.panes().contains(&other));

    // Back to what it was, then renumbered while the note is typed.
    let claude = format!("claude --resume {id}");
    w.tmux(&["respawn-pane", "-k", "-t", &mine, &claude]);
    w.wait_live(id);
    // Their rows: the notice names one of them too.
    shows(&format!("● {}", &A[..8]));
    shows(&format!("● {}", &B[..8]));
    keys(&["Down", "z"]);
    shows("note");
    keys(&["-l", "parked"]);
    shows("parked");
    w.swap("s");
    keys(&["Enter"]);
    let t = Instant::now();
    let gone = loop {
        let left = w.panes();
        if let Some(p) = [&a, &b].into_iter().find(|p| !left.contains(p)) {
            break p;
        }
        let screen = shows("");
        assert!(!screen.contains("not frozen"), "{screen}");
        assert!(t.elapsed() < Duration::from_secs(20), "{screen}");
        std::thread::sleep(Duration::from_millis(50));
    };
    let frozen = if *gone == a { A } else { B };
    wait_for("its entry", || {
        (w.frozen(frozen)["note"] == "parked").then_some(())
    });
}

// ── 2. Two writers of one state file ────────────────────────────────────────────────

#[test]
fn a_freeze_during_a_thaw_keeps_its_entry() {
    if no_tmux() {
        return;
    }
    let w = World::new("thaw");
    let front = w.root.join("front");
    w.claude("s", A, &front);
    w.claude("s", B, &front);
    w.claude("s", C, &front);
    w.ok(&["freeze", "--now", "--id", A, "--", "first"]);
    // The thaw has read frozen.json and is opening its window.
    w.hold("send-keys");
    let mut thaw = w
        .cmd(HIVE)
        .args(["stage", "now", "--id", A])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    w.wait_held();
    w.ok(&["freeze", "--now", "--id", B, "--", "why it waits"]);
    w.release();
    assert!(thaw.wait().unwrap().success());
    assert_eq!(w.frozen(B)["note"], "why it waits");
    assert!(w.frozen(A).is_null(), "it was thawed");
}

#[test]
fn a_worktree_registered_while_another_is_made_stays_registered() {
    if no_tmux() {
        return;
    }
    let w = World::new("reg");
    // A slow hook, as a real one is (`npm install`): another worktree is made meanwhile.
    let hooks = w.root.join("home/.hive/projects/front/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-worktree.sh");
    std::fs::write(
        &hook,
        format!("'{HIVE}' wt new net other --no-startup --no-switch >&2\n"),
    )
    .unwrap();
    w.feat();
    let all = w.cache("worktrees.json")["worktrees"].clone();
    assert!(all["front/feat"].is_object(), "{all}");
    assert!(all["net/other"].is_object(), "{all}");
}

fn many_projects(w: &World, n: usize) {
    let file = w.root.join("home/.hive/projects.toml");
    let mut text = std::fs::read_to_string(&file).unwrap();
    for i in 0..n {
        text.push_str(&format!(
            "\n[projects.p{i}]\nemoji = \"P\"\nproject_root = \"{}/p{i}\"\n",
            w.root.display()
        ));
    }
    std::fs::write(&file, text).unwrap();
}

fn archived(w: &World) -> usize {
    let text = std::fs::read_to_string(w.root.join("home/.hive/projects.toml")).unwrap();
    text.matches("archived = true").count()
}

#[test]
fn projects_changed_at_the_same_moment_all_keep_their_change() {
    let w = World::new("toml");
    many_projects(&w, 24);
    std::thread::scope(|s| {
        for i in 0..24 {
            let w = &w;
            s.spawn(move || w.ok(&["project", "archive", &format!("p{i}")]));
        }
    });
    assert_eq!(archived(&w), 24);
}

/// `n` worktrees and as many frozen conversations, all registered. Each worktree is of a
/// project of its own: git can fail when two are removed from one repo at the same moment.
fn many_entries(w: &World, n: usize) {
    many_projects(w, n);
    let front = w.root.join("front");
    let (mut worktrees, mut frozen) = (serde_json::Map::new(), serde_json::Map::new());
    for i in 0..n {
        let (repo, path) = (
            w.root.join(format!("p{i}")),
            w.root.join(format!("wt/p{i}")),
        );
        let at = path.to_str().unwrap();
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&repo, &["worktree", "add", "-q", "-b", "b", at]);
        worktrees.insert(
            format!("p{i}/b"),
            serde_json::json!({
                "project_key": format!("p{i}"), "branch": "b", "worktree_type": "worktree",
                "path": path, "session_name": format!("P [p{i}] b"), "created_at": "",
            }),
        );
        frozen.insert(
            frozen_id(i),
            serde_json::json!({
                "session_name": "s", "cwd": front, "claude_session_id": frozen_id(i),
                "frozen_at": "2026-01-01T00:00:00Z",
            }),
        );
    }
    let cache = w.root.join("home/.hive/cache");
    let worktrees = serde_json::json!({ "worktrees": worktrees }).to_string();
    std::fs::write(cache.join("worktrees.json"), worktrees).unwrap();
    let frozen = serde_json::json!({ "frozen": frozen }).to_string();
    std::fs::write(cache.join("frozen.json"), frozen).unwrap();
}

fn frozen_id(i: usize) -> String {
    format!("{i:08x}-1111-4111-8111-111111111111")
}

/// Take out entry `i` of both files.
fn drop_entry(w: &World, i: usize) {
    w.ok(&["stage", "done", "--id", &frozen_id(i)]);
    let out = w.ok(&["wt", "delete", &format!("p{i}"), "b", "--force"]);
    assert!(out.contains("Deleted worktree"), "{out}");
}

#[test]
fn entries_taken_out_at_the_same_moment_all_go() {
    let w = World::new("many");
    many_entries(&w, 12);
    std::thread::scope(|s| {
        for i in 0..12 {
            let w = &w;
            s.spawn(move || drop_entry(w, i));
        }
    });
    let left = |file: &str, key: &str| w.cache(file)[key].as_object().unwrap().len();
    assert_eq!(left("frozen.json", "frozen"), 0);
    assert_eq!(left("worktrees.json", "worktrees"), 0);
}

/// A holder that never lets go: the change is made all the same, after a short wait.
#[test]
fn a_stuck_lock_neither_hangs_hive_nor_drops_the_change() {
    use std::os::unix::io::AsRawFd;
    let w = World::new("stuck");
    many_entries(&w, 1);
    let locks = ["projects.lock", "frozen.lock", "worktrees.lock"].map(|l| {
        let f = std::fs::File::create(w.root.join("home/.hive/cache").join(l)).unwrap();
        // SAFETY: an open descriptor, held to the end of the test.
        assert_eq!(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) }, 0);
        f
    });
    let t = Instant::now();
    w.ok(&["project", "archive", "net"]);
    drop_entry(&w, 0);
    assert!(w.frozen(&frozen_id(0)).is_null());
    assert!(w.cache("worktrees.json")["worktrees"]["p0/b"].is_null());
    assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
    assert_eq!(archived(&w), 1);
    drop(locks);
}

// ── 3. A worktree goes only when nothing exists only there ──────────────────────────

#[test]
fn close_keeps_a_worktree_with_commits_that_exist_only_there() {
    if no_tmux() {
        return;
    }
    let w = World::new("head");
    let wt = w.feat();
    // Its own branch is pushed and the tree is clean: only HEAD has something more.
    git(&wt, &["checkout", "-q", "--detach"]);
    git(&wt, &["commit", "-q", "--allow-empty", "-m", "precious"]);
    let precious = git(&wt, &["rev-parse", "HEAD"]);
    w.claude(FEAT, A, &wt);
    let out = w.close_with_worktree(A);
    assert!(out.contains("Kept worktree front/feat"), "{out}");
    assert!(out.contains("1 commit(s)") && out.contains("HEAD"), "{out}");
    assert_eq!(git(&wt, &["rev-parse", "HEAD"]), precious);

    // On another branch.
    git(&wt, &["checkout", "-q", "-b", "aside"]);
    w.claude(FEAT, B, &wt);
    let out = w.close_with_worktree(B);
    assert!(out.contains("Kept worktree front/feat"), "{out}");
    assert!(wt.is_dir());

    // Pushed: nothing is only here any more, so it goes.
    git(&wt, &["push", "-q", "origin", "aside"]);
    w.claude(FEAT, C, &wt);
    let out = w.close_with_worktree(C);
    assert!(!out.contains("Kept"), "{out}");
    assert!(!wt.exists());
}

#[test]
fn close_keeps_a_worktree_with_anything_else_to_lose() {
    if no_tmux() {
        return;
    }
    let w = World::new("more");
    let wt = w.feat();
    let kept = |id: &str, why: &str| {
        w.claude(FEAT, id, &wt);
        let out = w.close_with_worktree(id);
        assert!(out.contains("Kept worktree front/feat"), "{out}");
        assert!(out.contains(why), "{out}");
        assert!(wt.is_dir());
    };
    std::fs::write(wt.join("untracked"), "x").unwrap();
    // A repo can be told not to mention new files.
    git(&wt, &["config", "status.showUntrackedFiles", "no"]);
    kept(A, "uncommitted changes");
    assert!(wt.join("untracked").exists());
    let (_, out) = w.hive(&["wt", "delete", "front", "feat"], "y\n");
    assert!(wt.join("untracked").exists(), "{out}");
    std::fs::remove_file(wt.join("untracked")).unwrap();

    // tmux stops answering right after the close: who else runs there is not known.
    let broken = w.root.join("broken");
    let line = format!("touch '{}'", broken.display());
    std::fs::write(w.root.join("before-kill"), line).unwrap();
    kept(B, "couldn't tell whether a Claude runs there");
    std::fs::remove_file(broken).unwrap();

    // A submodule's commits are in the worktree's own git directory.
    let sub = w.root.join("net.git");
    let add = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
    git(&wt, &[&add[..], &[sub.to_str().unwrap(), "sub"]].concat());
    git(&wt, &["commit", "-q", "-m", "sub"]);
    git(&wt, &["push", "-q", "origin", "feat"]);
    kept(E, "submodules");
    git(&wt, &["rm", "-q", "-f", "sub"]);
    git(&wt, &["commit", "-q", "-m", "no sub"]);
    git(&wt, &["push", "-q", "origin", "feat"]);

    // What is checked out is pushed, the registered branch is not.
    git(&wt, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    git(&wt, &["checkout", "-q", "--detach", "origin/feat"]);
    kept(C, "1 commit(s) on feat");
    git(&wt, &["branch", "-q", "-m", "feat", "renamed"]);
    kept(D, "couldn't tell whether its commits are pushed");
}

#[test]
fn close_keeps_a_worktree_where_another_conversation_runs() {
    if no_tmux() {
        return;
    }
    let w = World::new("live");
    let wt = w.feat();
    // In its session, from another directory.
    w.claude(FEAT, A, &wt);
    let b = w.claude(FEAT, B, &w.root.join("front"));
    let out = w.close_with_worktree(A);
    assert!(out.contains("Kept worktree front/feat"), "{out}");
    assert!(w.panes().contains(&b), "{b} was ended with the worktree");
    assert!(wt.is_dir());

    // In its directory, from another session.
    w.tmux(&["kill-pane", "-t", &b]);
    w.claude(FEAT, A, &wt);
    w.claude("elsewhere", C, &wt);
    let out = w.close_with_worktree(A);
    assert!(out.contains("Kept worktree front/feat"), "{out}");
    assert!(wt.is_dir());
}

#[test]
fn wt_delete_needs_force_for_commits_that_exist_only_there() {
    if no_tmux() {
        return;
    }
    let w = World::new("wtd");
    let wt = w.feat();
    git(&wt, &["checkout", "-q", "--detach"]);
    git(&wt, &["commit", "-q", "--allow-empty", "-m", "precious"]);
    w.claude(FEAT, A, &wt);
    let (ok, out) = w.hive(&["wt", "delete", "front", "feat"], "y\n");
    assert!(!ok && out.contains("--force"), "{out}");
    assert!(wt.is_dir());
    assert!(!w.panes().is_empty(), "its session was ended: {out}");

    // On a branch they outlive the worktree. What runs there is named before the question.
    git(&wt, &["checkout", "-q", "-b", "aside"]);
    let (_, out) = w.hive(&["wt", "delete", "front", "feat"], "n\n");
    assert!(out.contains("Claude") && out.contains("Aborted"), "{out}");
    let (ok, out) = w.hive(&["wt", "delete", "front", "feat"], "y\n");
    assert!(ok && !wt.exists(), "{out}");
    git(&w.root.join("front"), &["rev-parse", "--verify", "aside"]);
}

/// Its folder was removed by hand: git's record still names what was committed there.
#[test]
fn wt_delete_looks_for_commits_also_when_the_folder_is_gone() {
    if no_tmux() {
        return;
    }
    let w = World::new("gone");
    let wt = w.feat();
    git(&wt, &["checkout", "-q", "--detach"]);
    git(&wt, &["commit", "-q", "--allow-empty", "-m", "precious"]);
    let precious = git(&wt, &["rev-parse", "HEAD"]);
    std::fs::remove_dir_all(&wt).unwrap();
    let (ok, out) = w.hive(&["wt", "delete", "front", "feat"], "y\n");
    assert!(!ok && out.contains(&precious), "{out}");
    git(&w.root.join("front"), &["branch", "kept", &precious]);
    let (ok, out) = w.hive(&["wt", "delete", "front", "feat"], "y\n");
    assert!(ok, "{out}");
    assert!(w.cache("worktrees.json")["worktrees"]["front/feat"].is_null());
}

#[test]
fn a_forced_wt_delete_still_deletes() {
    if no_tmux() {
        return;
    }
    let w = World::new("force");
    let wt = w.feat();
    git(&wt, &["checkout", "-q", "--detach"]);
    git(&wt, &["commit", "-q", "--allow-empty", "-m", "x"]);
    std::fs::write(wt.join("untracked"), "x").unwrap();
    w.claude(FEAT, A, &wt);
    w.ok(&["wt", "delete", "front", "feat", "--force"]);
    assert!(!wt.exists());
    assert!(w.panes().is_empty());
}

/// An agent's worktree whose folder is gone: the record is all that names its commits.
#[test]
fn prune_keeps_a_record_that_is_all_that_names_a_commit() {
    let w = World::new("prune");
    let front = w.root.join("front");
    let agent = front.join(".claude/worktrees/wf_1");
    let path = agent.to_str().unwrap();
    git(&front, &["worktree", "add", "-q", "--detach", path]);
    git(&agent, &["commit", "-q", "--allow-empty", "-m", "precious"]);
    std::fs::remove_dir_all(&agent).unwrap();
    let list = || git(&front, &["worktree", "list", "--porcelain"]);
    let out = w.ok(&["wt", "prune", "front", "--yes"]);
    assert!(list().contains("wf_1"), "{out}");
    assert!(out.contains("1 commit(s)"), "{out}");
    // Held by a branch, the record is not needed.
    let head = list();
    let head = head.lines().rfind(|l| l.starts_with("HEAD ")).unwrap();
    git(&front, &["branch", "kept", &head[5..]]);
    let out = w.ok(&["wt", "prune", "front", "--yes"]);
    assert!(!list().contains("wf_1"), "{out}");
}

/// The plan can wait for its answer for long: what came to be meanwhile stays.
#[test]
fn prune_looks_again_after_its_question() {
    if no_tmux() {
        return;
    }
    let w = World::new("late");
    let front = w.root.join("front");
    let agent = |n: usize| front.join(format!(".claude/worktrees/wf_{n}"));
    for n in 1..=4 {
        let path = agent(n);
        let path = path.to_str().unwrap();
        git(&front, &["worktree", "add", "-q", "--detach", path]);
    }
    git(&front, &["branch", "wf/late"]);
    // A stale record with nothing to lose, so that the plan is to drop the stale ones.
    std::fs::remove_dir_all(agent(3)).unwrap();
    let mut prune = w
        .cmd(HIVE)
        .args(["wt", "prune", "front", "--idle-hours", "0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (mut said, mut byte) = (String::new(), [0]);
    let mut out = prune.stdout.take().unwrap();
    while !said.contains("Proceed?") {
        assert_eq!(out.read(&mut byte).unwrap(), 1, "it ended: {said}");
        said.push(byte[0] as char);
    }
    assert!(said.contains("delete  wf/late"), "{said}");
    assert!(said.contains("drop 1 stale"), "{said}");
    let commit = ["commit", "-q", "--allow-empty", "-m", "late"];
    git(&agent(1), &commit);
    w.claude("s", A, &agent(2));
    git(&agent(4), &commit);
    let late = git(&agent(4), &["rev-parse", "HEAD"]);
    std::fs::remove_dir_all(agent(4)).unwrap();
    git(&agent(1), &["branch", "-f", "wf/late", "HEAD"]);
    prune.stdin.take().unwrap().write_all(b"y\n").unwrap();
    out.read_to_string(&mut said).unwrap();
    prune.wait().unwrap();
    assert!(agent(1).is_dir(), "its commit is only there: {said}");
    assert!(agent(2).is_dir(), "a Claude runs in it: {said}");
    let list = git(&front, &["worktree", "list", "--porcelain"]);
    assert!(list.contains(&late), "the record was all that named it");
    git(&front, &["rev-parse", "--verify", "wf/late"]);
}

#[test]
fn prune_keeps_a_worktree_with_a_claude_in_it() {
    if no_tmux() {
        return;
    }
    let w = World::new("busy");
    let front = w.root.join("front");
    let agent = front.join(".claude/worktrees/wf_1");
    let path = agent.to_str().unwrap();
    git(&front, &["worktree", "add", "-q", "--detach", path]);
    let pane = w.claude("s", A, &agent);
    let prune = || w.ok(&["wt", "prune", "front", "--yes", "--idle-hours", "0"]);
    let out = prune();
    assert!(out.contains("a Claude is running in it"), "{out}");
    assert!(agent.is_dir());
    w.tmux(&["kill-pane", "-t", &pane]);
    let out = prune();
    assert!(!agent.exists(), "{out}");
}

// ── 4. Where a thaw starts ──────────────────────────────────────────────────────────

#[test]
fn a_freeze_takes_the_directory_from_hive_and_not_from_the_request() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("cwd");
    let sh = w.tmux(&[
        "new-session",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-s",
        "shell",
        "sleep 600",
    ]);
    let front = w.root.join("front");
    w.claude("s", A, &front);
    w.claude("s", B, &front);
    let c = w.claude("s", C, &front);
    w.start_web();
    let (mut on_a, mut on_b, mut on_c) = (w.listed(A), w.listed(B), w.listed(C));
    let ok = serde_json::json!({ "ok": true });

    on_a["cwd"] = "/etc".into();
    assert_eq!(w.post("/api/freeze", on_a), ok);
    assert_eq!(w.frozen(A)["cwd"], front.to_str().unwrap());
    // A page that no longer sends it.
    on_b.as_object_mut().unwrap().remove("cwd");
    assert_eq!(w.post("/api/freeze", on_b), ok);
    assert_eq!(w.frozen(B)["cwd"], front.to_str().unwrap());
    // One that names no conversation: hive says which one its window holds.
    on_c.as_object_mut().unwrap().remove("session_id");
    assert_eq!(w.post("/api/freeze", on_c.clone()), ok);
    assert_eq!(w.frozen(C)["cwd"], front.to_str().unwrap());
    assert!(!w.panes().contains(&c));
    // ...and a window that hive knows nothing about is left alone.
    on_c["session"] = "shell".into();
    let no = w.post("/api/freeze", on_c);
    assert!(no["error"].is_string(), "{no}");
    assert_eq!(w.panes(), [sh]);
}
