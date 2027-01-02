//! What must not be lost: a window that is not the one meant, an entry another hive has just
//! written, commits that exist only in a worktree, what a file that can't be read still holds. A
//! private `$HOME`, a private tmux server and a fake `claude`.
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
printf '{"pid":%s,"sessionId":"%s","status":"idle","startedAt":%s000}' $$ "$id" "$(date +%s)" > "$cfg/sessions/$$.json"
printf '────────\n❯ \n────────\n'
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
            // Not with stderr: that has a warning when a state file can't be read.
            let all = self
                .cmd(HIVE)
                .args(["overview", "--json"])
                .output()
                .unwrap();
            let all: serde_json::Value = serde_json::from_slice(&all.stdout).unwrap();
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
            "{method} {path} HTTP/1.0\r\nHost: localhost\r\nContent-Length: {len}\r\n\r\n{body}"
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

    /// Claude's hook at a prompt of conversation `id`, in `pane`.
    fn hook(&self, id: &str, pane: &str) {
        let socket = support::server_socket(&self.root.join("tmux")).unwrap();
        let mut hook = self
            .cmd(HIVE)
            .args(["hook", "UserPromptSubmit"])
            .env("TMUX", format!("{},1,0", socket.display()))
            .env("TMUX_PANE", pane)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let event = serde_json::json!({
            "session_id": id, "cwd": self.root.join("front"), "prompt": "hi",
            "permission_mode": "plan",
        });
        let mut stdin = hook.stdin.take().unwrap();
        stdin.write_all(event.to_string().as_bytes()).unwrap();
        drop(stdin);
        assert!(hook.wait().unwrap().success());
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

/// What a manager runs once the human approved the merge: all of it goes, the branches that were
/// made there too, or nothing does.
#[test]
fn a_manager_removes_a_merged_child_with_its_worktree_and_branches_or_not_at_all() {
    if no_tmux() {
        return;
    }
    let w = World::new("merged");
    let wt = w.feat();
    let front = w.root.join("front");
    let close = ["close", "--id", A, "--delete-worktree"];
    let pane = w.claude(FEAT, A, &wt);
    // Nothing is closed while something would be lost.
    let refused = |why: &str| {
        let (ok, out) = w.hive(&close, "");
        assert!(!ok && out.contains("nothing was closed"), "{out}");
        assert!(out.contains(why), "{out}");
        assert!(w.panes().contains(&pane) && wt.is_dir());
    };
    std::fs::write(wt.join("new"), "x").unwrap();
    refused("uncommitted changes");
    std::fs::remove_file(wt.join("new")).unwrap();
    git(&wt, &["commit", "-q", "--allow-empty", "-m", "precious"]);
    refused("1 commit(s) on feat");
    git(&wt, &["push", "-q", "origin", "feat"]);
    let other = w.claude("elsewhere", B, &wt);
    refused("another Claude is running there");
    w.tmux(&["kill-pane", "-t", &other]);

    // One follow-up was merged, another waits for its review, and one exists only here.
    for (branch, pushed) in [("second", true), ("open", true), ("local", false)] {
        git(&wt, &["checkout", "-q", "-b", branch, "feat"]);
        git(&wt, &["commit", "-q", "--allow-empty", "-m", branch]);
        if pushed {
            git(&wt, &["push", "-q", "origin", branch]);
        }
    }
    git(&wt, &["checkout", "-q", "feat"]);
    git(&front, &["branch", "-q", "not-its", "main"]);
    git(&front, &["merge", "-q", "--no-ff", "-m", "pr", "second"]);
    git(&front, &["push", "-q", "origin", "main"]);
    // It sleeps by then, as a child that reported does.
    w.ok(&["sleep", A]);
    let out = w.ok(&close);
    assert!(out.contains("Removed branch 'second'"), "{out}");
    assert!(
        out.contains("'open'") && out.contains("the remote was not asked"),
        "{out}"
    );
    assert!(
        out.contains("'local'") && out.contains("not on any remote"),
        "{out}"
    );
    assert!(!wt.exists() && !w.panes().contains(&pane), "{out}");
    let left = git(&front, &["branch", "--format=%(refname:short)"]);
    let left: Vec<&str> = left.lines().collect();
    assert_eq!(left, ["local", "main", "not-its", "open"], "{out}");
}

/// A child that was closed before, or whose view is gone, leaves its worktree to be removed.
#[test]
fn the_worktree_of_a_closed_child_goes_by_the_same_command() {
    if no_tmux() {
        return;
    }
    let w = World::new("clgone");
    let close = ["close", "--id", A, "--delete-worktree"];
    for how in ["closed", "asleep"] {
        let wt = w.feat();
        let pane = w.claude(FEAT, A, &wt);
        if how == "asleep" {
            w.ok(&["sleep", A]);
        }
        w.tmux(&["kill-pane", "-t", &pane]);
        let out = w.ok(&close);
        assert!(!wt.exists(), "{how}: {out}");
        git(&w.root.join("front"), &["push", "-q", "origin", ":feat"]);
    }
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

/// foreman runs one there, without a window.
#[test]
fn close_keeps_a_worktree_where_foreman_runs_a_conversation() {
    if no_tmux() {
        return;
    }
    let w = World::new("fore");
    let feat = w.feat();
    w.script("foreman", "sleep 600\n");
    let daemon = w.root.join("bin/foreman");
    let daemon = support::Group::start(&mut w.cmd(daemon.to_str().unwrap()));
    let state = w.root.join("home/.local/state/foreman");
    std::fs::create_dir_all(&state).unwrap();
    let held = serde_json::json!({ "pid": daemon.id(), "conversations": {
        B: { "key": "front/@bbbbbbbb", "project": "front", "cwd": feat },
    }});
    std::fs::write(state.join("held.json"), held.to_string()).unwrap();
    w.claude(FEAT, A, &feat);
    let said = w.close_with_worktree(A);
    assert!(said.contains("foreman runs a conversation there"), "{said}");
    assert!(feat.exists());
    let (_, said) = w.hive(&["wt", "delete", "front", "feat"], "n\n");
    assert!(
        said.contains("foreman runs a conversation there: front/@bbbbbbbb"),
        "{said}"
    );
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
    // One that sleeps there is in no window after a reboot.
    let overlays = w.root.join("home/.hive/cache/conversations.json");
    let asleep = serde_json::json!({ "at": "2026-12-30T10:00:00Z", "cwd": agent });
    let one = serde_json::json!({ "conversations": { A: { "asleep": asleep } } });
    std::fs::write(&overlays, one.to_string()).unwrap();
    prune();
    assert!(agent.is_dir());
    std::fs::write(&overlays, r#"{"conversations": {}}"#).unwrap();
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

// ── 5. A file that can't be read is not an empty one ────────────────────────────────

/// Every state file a person would miss, and a text for it with one slip.
fn slips(w: &World) -> Vec<(PathBuf, String)> {
    let cache = w.root.join("home/.hive/cache");
    let toml = w.root.join("home/.hive/projects.toml");
    let projects = std::fs::read_to_string(&toml).unwrap();
    let entry = r#""session_name": "s", "cwd": "/x", "claude_session_id""#;
    vec![
        // The quote that closes the first emoji.
        (toml, projects.replacen("\"F\"", "\"F", 1)),
        (
            cache.join("frozen.json"),
            format!("{{\"frozen\": {{\n\"{D}\": {{{entry}: \"{D}\"}},,\n}}}}"),
        ),
        (
            cache.join("worktrees.json"),
            "{\"worktrees\": {\n\"front/old\": {\"project_key\": \"front\"".to_string(),
        ),
        (
            cache.join("conversations.json"),
            format!("{{\"conversations\": {{\n\"{D}\": {{\"notes\": \"mine\" }}}}"),
        ),
        (
            cache.join("open-windows.json"),
            format!("{{\"windows\": {{\n\"{D}\": {{{entry}: \"{D}\""),
        ),
        (
            cache.join("todos.txt"),
            "s\tfirst\nline without its session\ns\tlast\n".to_string(),
        ),
        (
            cache.join("todos-done.txt"),
            "s\tdone\nline without its session\n".to_string(),
        ),
    ]
}

fn break_all(w: &World) -> Vec<(PathBuf, String)> {
    let files = slips(w);
    for (file, text) in &files {
        std::fs::write(file, text).unwrap();
    }
    files
}

/// Break only `name`.
fn break_only(w: &World, name: &str) -> (PathBuf, String) {
    let mut files = slips(w).into_iter();
    let (file, text) = files.find(|(f, _)| f.ends_with(name)).unwrap();
    std::fs::write(&file, &text).unwrap();
    (file, text)
}

/// `answer` names the file and the place, and the file is what it was.
fn left_alone((file, text): &(PathBuf, String), answer: &str) {
    let name = file.file_name().unwrap().to_str().unwrap();
    assert!(answer.contains(name), "{name} is not named: {answer}");
    assert!(answer.contains("line "), "{name}, but where? {answer}");
    assert_eq!(&std::fs::read_to_string(file).unwrap(), text, "{answer}");
}

fn refused(w: &World, args: &[&str]) -> String {
    let (ok, out) = w.hive(args, "");
    assert!(!ok, "hive {args:?} went on: {out}");
    out
}

#[test]
fn a_project_registry_with_a_typo_is_not_saved_over() {
    let w = World::new("btoml");
    let file = break_only(&w, "projects.toml");
    let add = ["project", "add", "new", "--emoji", "X", "--path", "/x"];
    for args in [&add[..], &["project", "archive", "net"]] {
        let out = refused(&w, args);
        left_alone(&file, &out);
        assert!(out.contains("line 2: "), "{out}");
    }
    // Reading goes on.
    w.ok(&["project", "list"]);
    // No file at all is where everyone starts.
    std::fs::remove_file(&file.0).unwrap();
    w.ok(&add);
    // One that is there and is not text.
    std::fs::write(&file.0, b"\xff\xfe").unwrap();
    let out = refused(&w, &["project", "archive", "new"]);
    assert!(
        out.contains("projects.toml") && out.contains("UTF-8"),
        "{out}"
    );
    assert_eq!(std::fs::read(&file.0).unwrap(), b"\xff\xfe");
    // A link to a disk that is not there now.
    std::fs::remove_file(&file.0).unwrap();
    std::os::unix::fs::symlink(w.root.join("away/projects.toml"), &file.0).unwrap();
    let out = refused(&w, &add);
    assert!(
        out.contains("projects.toml") && file.0.is_symlink(),
        "{out}"
    );
}

#[test]
fn a_todo_list_with_a_line_that_is_none_is_not_saved_over() {
    let w = World::new("btodo");
    let active = break_only(&w, "todos.txt");
    let done_file = active.0.with_file_name("todos-done.txt");
    for args in [&["todo", "add", "x"][..], &["todo", "done"]] {
        left_alone(&active, &refused(&w, &[args, &["--session", "s"]].concat()));
        assert!(!done_file.exists(), "half of it was saved");
    }
    // What can be read still shows.
    assert!(w.ok(&["todo", "list", "--session", "s"]).contains("first"));
}

#[test]
fn a_done_list_with_a_line_that_is_none_is_not_saved_over() {
    let w = World::new("bdone");
    let done = break_only(&w, "todos-done.txt");
    w.ok(&["todo", "add", "x", "--session", "s"]);
    for args in [&["todo", "done"][..], &["todo", "clear"]] {
        left_alone(&done, &refused(&w, &[args, &["--session", "s"]].concat()));
    }
    assert!(w.ok(&["todo", "list", "--session", "s"]).contains('x'));
}

#[test]
fn a_freeze_that_cannot_be_written_down_leaves_the_window() {
    if no_tmux() {
        return;
    }
    let w = World::new("bfrz");
    let pane = w.claude("s", A, &w.root.join("front"));
    let file = break_only(&w, "frozen.json");
    left_alone(&file, &refused(&w, &["freeze", "--now", "--id", A]));
    assert_eq!(w.panes(), [pane]);
}

/// The file breaks while the thaw is opening its window.
#[test]
fn a_thaw_that_cannot_be_written_down_says_that_the_window_is_back() {
    if no_tmux() {
        return;
    }
    for name in ["frozen.json", "conversations.json"] {
        let w = World::new(&format!("bthaw{}", &name[..1]));
        let front = w.root.join("front");
        w.claude("s", A, &front);
        w.claude("s", B, &front);
        w.ok(&["stage", "later", "--now", "--id", A]);
        w.hold("send-keys");
        let thaw = w
            .cmd(HIVE)
            .args(["stage", "now", "--id", A])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        w.wait_held();
        let file = break_only(&w, name);
        w.release();
        let out = thaw.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(!out.status.success(), "{said}");
        assert!(said.contains("runs again in 'F front'"), "{said}");
        left_alone(&file, &said);
        w.wait_live(A);
        // The one that could be changed was.
        if name == "conversations.json" {
            assert!(w.frozen(A).is_null(), "{said}");
        } else {
            let all = w.cache("conversations.json");
            assert!(all["conversations"][A]["stage"] != "later", "{all}");
        }
    }
}

#[test]
fn a_worktree_that_cannot_be_registered_is_not_made_or_not_removed() {
    if no_tmux() {
        return;
    }
    let w = World::new("bwt");
    let new = ["wt", "new", "front", "feat", "--no-startup", "--no-switch"];
    let wt = w.root.join("wt/feat");
    let file = break_only(&w, "worktrees.json");
    left_alone(&file, &refused(&w, &new));
    assert!(!wt.exists(), "made, and nothing lists it");
    std::fs::remove_file(&file.0).unwrap();

    // It breaks while a hook runs, after which something is in the worktree.
    let hooks = w.root.join("home/.hive/projects/front/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = format!(
        "echo made > '{}/by-hook'\nprintf '{{' > '{}'\necho '{{\"db\": \"front_feat\"}}'\n",
        wt.display(),
        file.0.display()
    );
    std::fs::write(hooks.join("post-copy.sh"), hook).unwrap();
    let out = refused(&w, &new);
    left_alone(&(file.0.clone(), "{".to_string()), &out);
    assert!(out.contains("hive wt import front"), "{out}");
    assert!(wt.join("by-hook").exists(), "{out}");
    w.tmux(&["has-session", "-t", &format!("={FEAT}")]);
    // What it says to do works.
    std::fs::remove_file(&file.0).unwrap();
    w.ok(&["wt", "import", "front"]);
    let all = w.cache("worktrees.json")["worktrees"].clone();
    assert_eq!(all["front/feat"]["session_name"], FEAT, "{all}");
}

/// A child is recorded before it starts, and its worktree is made before that.
#[test]
fn nothing_is_started_that_the_overlay_cannot_record() {
    if no_tmux() {
        return;
    }
    let w = World::new("bspawn");
    let pane = w.claude("s", A, &w.root.join("front"));
    let file = break_only(&w, "conversations.json");
    let spawn = ["spawn", "front", "feat", "--from", A, "--", "do it"];
    left_alone(&file, &refused(&w, &spawn));
    assert!(!w.root.join("wt/feat").exists());
    left_alone(
        &file,
        &refused(&w, &["ask", "net", "--from", A, "--", "do it"]),
    );
    left_alone(&file, &refused(&w, &["report", "--id", A, "--", "done"]));
    left_alone(&file, &refused(&w, &["mode", "ship", "--id", A]));
    left_alone(&file, &refused(&w, &["children", "--id", A]));
    assert_eq!(w.panes(), [pane]);
}

/// Taken for one of this machine, the message would lie in an inbox here that nobody reads.
#[test]
fn a_message_is_not_sent_when_where_its_reader_runs_cannot_be_read() {
    let w = World::new("bmsg");
    let file = break_only(&w, "conversations.json");
    let msg = |to: &str| refused(&w, &["msg", to, "--id", A, "--", "hi"]);
    left_alone(&file, &msg(B));
    left_alone(&file, &msg("parent"));
    assert!(messages(&w).is_empty(), "{:?}", messages(&w));
}

/// The files with messages in them; an inbox has locks too.
fn messages(w: &World) -> Vec<PathBuf> {
    let inbox = w.root.join("home/.hive/cache/inbox");
    let files = std::fs::read_dir(inbox).into_iter().flatten();
    let files = files.map(|f| f.unwrap().path());
    files
        .filter(|f| f.extension().is_some_and(|e| e == "jsonl"))
        .collect()
}

#[test]
fn a_worktree_stays_when_the_records_about_it_cannot_be_read() {
    if no_tmux() {
        return;
    }
    let w = World::new("bdel");
    let wt = w.feat();
    let pane = w.claude(FEAT, A, &wt);
    let panes = w.panes();
    let cache = w.root.join("home/.hive/cache");
    let whole = std::fs::read(cache.join("worktrees.json")).unwrap();
    let close = ["close", "--now", "--delete-worktree", "--id", A];

    // Whose checkout it is, which children are out, which worktree it is.
    for name in ["conversations.json", "frozen.json", "worktrees.json"] {
        let file = break_only(&w, name);
        left_alone(&file, &refused(&w, &close));
        if name == "worktrees.json" {
            let delete = ["wt", "delete", "front", "feat", "--force"];
            left_alone(&file, &refused(&w, &delete));
        }
        assert!(wt.is_dir() && w.panes() == panes, "{pane} with {name}");
        std::fs::remove_file(&file.0).unwrap();
    }

    // It breaks while the worktree is deleted: the rest is done, and it says what is left.
    std::fs::write(cache.join("worktrees.json"), whole).unwrap();
    w.ok(&["todo", "add", "gone with it", "--session", FEAT]);
    let hooks = w.root.join("home/.hive/projects/front/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = format!("printf '{{' > '{}/worktrees.json'\n", cache.display());
    std::fs::write(hooks.join("pre-delete.sh"), hook).unwrap();
    let out = refused(&w, &["wt", "delete", "front", "feat", "--force"]);
    left_alone(&(cache.join("worktrees.json"), "{".to_string()), &out);
    assert!(!wt.exists() && out.contains("its record stays"), "{out}");
    assert!(out.contains("gone with it"), "its todos were kept: {out}");
}

#[test]
fn removing_a_project_drops_its_todos_from_both_lists_or_from_none() {
    let w = World::new("bdrop");
    let list = |done: bool, session: &str| {
        let mut args = vec!["todo", "list", "--session", session];
        args.extend(done.then_some("--done"));
        w.ok(&args)
    };
    for (project, session) in [("front", "F front"), ("net", "N net")] {
        for text in ["one", "two"] {
            w.ok(&["todo", "add", text, "--session", session]);
        }
        w.ok(&["todo", "done", "--session", session]);
        assert!(list(true, session).contains("one"), "{project}");
    }
    let out = w.ok(&["project", "remove", "net"]);
    assert!(out.contains("[N net] two"), "{out}");
    assert_eq!(list(false, "N net") + &list(true, "N net"), "");
    assert!(list(false, "F front").contains("two") && list(true, "F front").contains("one"));

    let file = break_only(&w, "todos-done.txt");
    let out = w.ok(&["project", "remove", "front"]);
    assert!(out.contains("todos stay"), "{out}");
    left_alone(&file, &out);
    assert!(list(false, "F front").contains("two"));
}

#[test]
fn todos_changed_at_the_same_moment_all_keep_their_change() {
    let w = World::new("todos");
    std::thread::scope(|s| {
        for i in 0..16 {
            let w = &w;
            s.spawn(move || w.ok(&["todo", "add", &format!("t{i}"), "--session", "s"]));
        }
    });
    let all = w.ok(&["todo", "list", "--session", "s"]);
    assert_eq!(all.lines().count(), 16, "{all}");
    // It would be a line that is no todo.
    let out = refused(&w, &["todo", "add", "x", "--session", "a\nb"]);
    assert!(out.contains("line break"), "{out}");
    assert_eq!(w.ok(&["todo", "list", "--session", "s"]), all);
}

/// Hooks write it from every window at once: one that lost the race would leave a file that
/// nothing writes over any more.
#[test]
fn hooks_at_the_same_moment_all_get_into_the_list_of_open_windows() {
    if no_tmux() {
        return;
    }
    let w = World::new("hooks");
    let pane = w.claude("s", A, &w.root.join("front"));
    std::thread::scope(|s| {
        for i in 0..12 {
            let (w, pane) = (&w, &pane);
            s.spawn(move || w.hook(&frozen_id(i), pane));
        }
    });
    let all = w.cache("open-windows.json")["windows"].clone();
    assert_eq!(all.as_object().map_or(0, |o| o.len()), 12, "{all}");
}

#[test]
fn the_dashboard_adds_finishes_reopens_and_deletes_todos() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("wtodo");
    w.start_web();
    let act = |action: &str, more: serde_json::Value| {
        let mut body = serde_json::json!({ "session": "s", "action": action });
        let more = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(more);
        let got = w.post("/api/todos", body);
        assert_eq!(got["ok"], true, "{action}: {got}");
        (got["todos"].to_string(), got["done"].to_string())
    };
    let at = |i: usize| serde_json::json!({ "index": i });
    let is = |a: &str, b: &str| (a.to_string(), b.to_string());
    act("add", serde_json::json!({ "text": "a" }));
    let two = act("add", serde_json::json!({ "text": "b" }));
    assert_eq!(two, is(r#"["a","b"]"#, "[]"));
    assert_eq!(act("done", at(0)), is(r#"["b"]"#, r#"["a"]"#));
    // Past the end of either list: nothing changes.
    for action in ["done", "delete", "reopen"] {
        assert_eq!(act(action, at(7)), is(r#"["b"]"#, r#"["a"]"#));
    }
    assert_eq!(act("reopen", at(0)), is(r#"["b","a"]"#, "[]"));
    assert_eq!(act("delete", at(0)), is(r#"["a"]"#, "[]"));
    assert_eq!(w.ok(&["todo", "list", "--session", "s"]).trim(), "1\ta");
}

/// "Not in `frozen.json`" ends a wait and files a child as ended: not when nobody could look.
#[test]
fn nothing_is_concluded_from_frozen_entries_that_cannot_be_read() {
    let w = World::new("bwait");
    let file = break_only(&w, "frozen.json");
    let overlay = w.root.join("home/.hive/cache/conversations.json");
    let text = serde_json::json!({ "conversations": {
        A: { "wait": { "mode": "all", "at": "2026-01-01T00:00:00Z", "armed": true } },
        B: { "reports_to": A, "spawned_at": "2026-01-01T00:00:00Z" },
    }})
    .to_string();
    std::fs::write(&overlay, &text).unwrap();
    left_alone(&file, &w.ok(&["children", "--id", A]));
    left_alone(&file, &refused(&w, &["deliver", A]));
    left_alone(&file, &refused(&w, &["relay", "feed", "--manager", A]));
    assert_eq!(std::fs::read_to_string(&overlay).unwrap(), text);
    // A question that can't be waited for is not sent.
    std::fs::remove_file(&overlay).unwrap();
    left_alone(
        &file,
        &refused(&w, &["msg", B, "--id", A, "--wait", "--", "hi"]),
    );
    assert!(messages(&w).is_empty(), "{:?}", messages(&w));
}

/// The second half of `hive wait`, at the end of the turn, finds `frozen.json` broken: the wait
/// it recorded holds messages back for a freeze that doesn't come.
#[test]
fn a_wait_that_cannot_freeze_is_taken_back() {
    if no_tmux() {
        return;
    }
    let w = World::new("bhalf");
    let pane = w.claude("s", A, &w.root.join("front"));
    let overlay = w.root.join("home/.hive/cache/conversations.json");
    let now = "2026-01-01T00:00:00Z";
    let text = serde_json::json!({ "conversations": {
        A: { "wait": { "mode": "all", "at": now, "armed": false } },
        B: { "reports_to": A, "spawned_at": now },
    }});
    std::fs::write(&overlay, text.to_string()).unwrap();
    let file = break_only(&w, "frozen.json");
    left_alone(&file, &refused(&w, &["wait", "--all", "--now", "--id", A]));
    let all = w.cache("conversations.json")["conversations"].clone();
    assert!(all[A]["wait"].is_null(), "{all}");
    assert_eq!(all[B]["reports_to"], A, "{all}");
    assert_eq!(w.panes(), [pane]);
}

/// Every refresh of the dashboard and every hook writes some of these files.
#[test]
fn the_dashboard_and_the_hooks_go_on_and_write_over_nothing() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("bweb");
    let front = w.root.join("front");
    let pane = w.claude("s", A, &front);
    let files = break_all(&w);
    w.start_web();
    let on_a = w.listed(A);

    let state = w.root.join("home/.hive/cache/state.json");
    std::fs::write(state, "{\"sessions\": {").unwrap();
    w.hook(A, &pane);
    // Rebuilt by the hooks themselves, so it is written anew.
    assert!(w.cache("state.json")["sessions"][A].is_object());

    let named = |name: &str| files.iter().find(|(f, _)| f.ends_with(name)).unwrap();
    let id = |more: serde_json::Value| {
        let mut body = serde_json::json!({ "id": A, "key": A, "session": "s" });
        let more = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(more);
        body
    };
    for (path, body, name) in [
        (
            "/api/stage",
            id(serde_json::json!({ "stage": "later" })),
            "conversations.json",
        ),
        (
            "/api/mode",
            id(serde_json::json!({ "mode": "ship" })),
            "conversations.json",
        ),
        (
            "/api/conv-notes",
            id(serde_json::json!({ "notes": "x" })),
            "conversations.json",
        ),
        ("/api/freeze", on_a, "frozen.json"),
        ("/api/thaw", id(serde_json::json!({})), "frozen.json"),
        (
            "/api/discard-frozen",
            id(serde_json::json!({})),
            "frozen.json",
        ),
        (
            "/api/todos",
            id(serde_json::json!({ "action": "add", "text": "x" })),
            "todos.txt",
        ),
        (
            "/api/todos",
            id(serde_json::json!({ "action": "done", "index": 0 })),
            "todos.txt",
        ),
        (
            "/api/todos",
            id(serde_json::json!({ "action": "delete", "index": 0 })),
            "todos.txt",
        ),
        (
            "/api/todos",
            id(serde_json::json!({ "action": "reopen", "index": 0 })),
            "todos.txt",
        ),
    ] {
        let no = w.post(path, body);
        assert!(no["ok"].is_null(), "{path}: {no}");
        left_alone(named(name), no["error"].as_str().unwrap_or_default());
    }
    // A few more refreshes, with a window closed: that changes the list of open ones.
    let b = w.claude("s", B, &front);
    w.listed(B);
    w.tmux(&["kill-pane", "-t", &b]);
    wait_for("the dashboard to drop it", || {
        let active = w.http("GET", "/api/active", "");
        (!active.to_string().contains(B)).then_some(())
    });
    for (file, text) in &files {
        assert_eq!(&std::fs::read_to_string(file).unwrap(), text, "{file:?}");
    }
    assert_eq!(w.panes(), [pane]);
}

/// After a reboot it is the only list of what to reopen. Each hook tops it up, and each
/// refresh of the dashboard makes it the windows that are open now.
#[test]
fn a_list_of_open_windows_that_cannot_be_read_is_not_started_anew() {
    if no_tmux() {
        return;
    }
    let mut w = World::new("bopen");
    let pane = w.claude("s", A, &w.root.join("front"));
    let (file, text) = break_only(&w, "open-windows.json");
    let now = || std::fs::read_to_string(&file).unwrap();
    w.hook(A, &pane);
    assert_eq!(now(), text, "by the hook");
    w.start_web();
    w.listed(A);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(now(), text, "by the dashboard");
    // Moved away, it is written again.
    std::fs::remove_file(&file).unwrap();
    wait_for("the open windows to be recorded", || {
        let all = w.cache("open-windows.json");
        all["windows"][A].is_object().then_some(())
    });
}

/// The TUI keeps a change that wasn't saved off the screen, and says why.
#[test]
fn the_tui_says_why_a_change_was_not_saved() {
    if no_tmux() {
        return;
    }
    let w = World::new("btui");
    w.claude("s", A, &w.root.join("front"));
    let files = break_all(&w);
    w.tmux(&["new-session", "-d", "-x", "200", "-y", "40", "-s", "tui"]);
    let tui = w.tmux(&["list-panes", "-t", "=tui:", "-F", "#{pane_id}"]);
    let keys = |k: &[&str]| w.tmux(&[&["send-keys", "-t", &tui], k].concat());
    let shows = |what: &str| {
        wait_for(what, || {
            let screen = w.tmux(&["capture-pane", "-p", "-t", &tui]);
            screen.contains(what).then_some(screen)
        })
    };
    keys(&[HIVE, "Enter"]);
    // Its projects are missing from the lists: it says why, and nothing prints over the screen.
    let screen = shows("~/.hive/projects.toml can't be read: line 2: ");
    assert!(!screen.contains("Warning"), "{screen}");
    shows(&A[..8]);
    // After a reboot this is all there would be to reopen from.
    keys(&["R"]);
    shows("open-windows.json can't be read: ");
    keys(&["Down", "P"]);
    shows("not saved: ~/.hive/cache/conversations.json can't be read: ");
    keys(&["z"]);
    shows("freeze note");
    keys(&["Enter"]);
    shows("not frozen: ~/.hive/cache/frozen.json can't be read: ");
    // What was typed stays in its box.
    keys(&["Down"]);
    for (key, label) in [("a", "+ todo: "), ("e", "note: ")] {
        keys(&["Right"]);
        shows("Esc back");
        keys(&[key]);
        shows(label);
        keys(&["-l", "milk"]);
        keys(&["Enter"]);
        shows("not saved: ");
        keys(&["-l", "!"]);
        shows(&format!("{label}milk!"));
        keys(&["Escape"]);
        std::thread::sleep(Duration::from_millis(300));
        keys(&["Escape"]);
        shows("/ search");
    }
    let screen = shows("");
    assert!(!screen.contains("Warning"), "{screen}");
    for (file, text) in &files {
        assert_eq!(&std::fs::read_to_string(file).unwrap(), text, "{file:?}");
    }
}
