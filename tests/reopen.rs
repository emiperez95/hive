//! Reopening a closed conversation through the dashboard, end to end: where it lands and
//! what its window is called. A private `$HOME`, a private tmux server and a fake `claude`.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

mod support;

const BRANCH: &str = "feat/automated-audits";
const SESSION: &str = "M [music] feat/automated-audits";

struct World {
    root: PathBuf,
    port: u16,
    web: Option<Child>,
}

impl World {
    /// Project `music` with one registered worktree, on a branch with a slash.
    fn new() -> World {
        // Canonical: transcripts are filed under the resolved path. Short: a socket path
        // is limited.
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-reopen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "home/.hive/cache", "tmux", "music"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let w = World {
            root,
            port,
            web: None,
        };
        std::fs::create_dir_all(w.worktree()).unwrap();
        let fake = w.root.join("bin/claude");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nprintf '%s|%s|%s\\n' \"${{CLAUDE_CONFIG_DIR:-default}}\" \"$PWD\" \"$*\" >> '{}'\nsleep 600\n",
                w.root.join("started").display()
            ),
        )
        .unwrap();
        Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
        std::fs::write(
            w.root.join("home/.hive/projects.toml"),
            format!(
                "[projects.music]\nemoji = \"M\"\nproject_root = \"{}/music\"\n",
                w.root.display()
            ),
        )
        .unwrap();
        w.cache_file(
            "worktrees.json",
            serde_json::json!({ "worktrees": { format!("music/{BRANCH}"): {
                "project_key": "music", "branch": BRANCH, "worktree_type": "worktree",
                "path": w.worktree(), "session_name": SESSION, "created_at": "",
            }}}),
        );
        w
    }

    fn worktree(&self) -> PathBuf {
        self.root.join("wt/music").join(BRANCH)
    }

    fn profile(&self) -> PathBuf {
        self.root.join("home/.claude-work")
    }

    fn cache_file(&self, name: &str, v: serde_json::Value) {
        std::fs::write(self.root.join("home/.hive/cache").join(name), v.to_string()).unwrap();
    }

    /// A transcript in the work profile, launched in the worktree, opening with
    /// `snapshots` entries of 17KB that name no directory (what a fork copies).
    fn transcript(&self, id: &str, title: &str, snapshots: usize) {
        let wt = self.worktree();
        let slug = wt.to_str().unwrap().replace('/', "-");
        let dir = self.profile().join("projects").join(slug);
        std::fs::create_dir_all(&dir).unwrap();
        let mut body = format!(
            "{}\n",
            serde_json::json!({ "type": "custom-title", "customTitle": title, "sessionId": id })
        );
        for _ in 0..snapshots {
            body.push_str(&format!(
                "{}\n",
                serde_json::json!({ "type": "file-history-snapshot", "snapshot": "x".repeat(17 * 1024) })
            ));
        }
        body.push_str(&format!(
            "{}\n",
            serde_json::json!({
                "type": "user", "cwd": wt, "sessionId": id, "entrypoint": "cli",
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "message": { "role": "user", "content": "hi" },
            })
        ));
        std::fs::write(dir.join(format!("{id}.jsonl")), body).unwrap();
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
            // Without a UTF-8 locale tmux prints the glyph in a pane's title as `_`.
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

    fn tmux(&self, args: &[&str]) -> String {
        let out = self.cmd("tmux").args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// `<name>|<automatic-rename>` of every window of the worktree's session.
    fn windows(&self) -> Vec<String> {
        self.tmux(&[
            "list-windows",
            "-t",
            &format!("={SESSION}"),
            "-F",
            "#{window_name}|#{automatic-rename}",
        ])
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn start_web(&mut self) {
        let port = self.port.to_string();
        self.web = Some(
            self.cmd(env!("CARGO_BIN_EXE_hive"))
                .args(["web", "--port", &port, "--bind", "127.0.0.1"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        wait_for("web server up", || {
            std::net::TcpStream::connect(("127.0.0.1", self.port)).ok()
        });
    }

    fn post(&self, path: &str, body: serde_json::Value) -> serde_json::Value {
        let body = body.to_string();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        write!(
            s,
            "POST {path} HTTP/1.0\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        let out = String::from_utf8_lossy(&out).into_owned();
        let json = out.split_once("\r\n\r\n").map_or("", |x| x.1);
        serde_json::from_str(json).unwrap_or_else(|_| panic!("{path} answered {out:?}"))
    }

    /// The line the fake claude logged when it resumed `id`.
    fn resumed(&self, id: &str) -> String {
        wait_for("claude to resume", || {
            std::fs::read_to_string(self.root.join("started"))
                .ok()?
                .lines()
                .find(|l| l.contains(id))
                .map(str::to_string)
        })
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(mut c) = self.web.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        support::kill_server(&self.root.join("tmux"));
        let _ = std::fs::remove_dir_all(&self.root);
    }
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

fn no_tmux() -> bool {
    let missing = Command::new("tmux").arg("-V").output().is_err();
    if missing {
        assert!(std::env::var_os("CI").is_none(), "tmux is not installed");
        eprintln!("skipped: tmux is not installed");
    }
    missing
}

const FORK: &str = "107e1f46-1111-4111-8111-111111111111";
const PLAIN: &str = "71f98227-1111-4111-8111-111111111111";
/// A flag, a format and a style, to tmux.
const ODD: &str = "-x #S #[derive]";
const FROZEN: &str = "a0598b12-1111-4111-8111-111111111111";

#[test]
fn a_reopened_conversation_lands_in_its_worktrees_session_under_its_title() {
    if no_tmux() {
        return;
    }
    let mut w = World::new();
    w.transcript(FORK, "Summary", 22);
    w.transcript(PLAIN, ODD, 0);
    w.transcript(FROZEN, "Mistral", 0);
    w.cache_file(
        "frozen.json",
        serde_json::json!({ "frozen": { FROZEN: {
            "session_name": SESSION, "window_name": "claude", "window_index": "1",
            "cwd": w.worktree(), "claude_session_id": FROZEN,
            "claude_config_dir": w.profile(), "note": "",
            "frozen_at": chrono::Utc::now().to_rfc3339(),
        }}}),
    );
    w.start_web();
    let ok = serde_json::json!({ "ok": true, "session": SESSION });
    let started = |id: &str| {
        format!(
            "{}|{}|--resume {id}",
            w.profile().display(),
            w.worktree().display()
        )
    };

    // Frozen while tmux still called its window `claude`; its session is gone.
    let thaw = w.post("/api/thaw", serde_json::json!({ "key": FROZEN }));
    assert_eq!(thaw, ok);
    assert_eq!(w.resumed(FROZEN), started(FROZEN));
    assert_eq!(w.windows(), ["Mistral|0"]);

    // Its cwd is 374KB into the transcript, and the session has to be created again.
    w.tmux(&["kill-session", "-t", &format!("={SESSION}")]);
    let resume = |id: &str| w.post("/api/resume", serde_json::json!({ "id": id }));
    assert_eq!(resume(FORK), ok);
    assert_eq!(w.resumed(FORK), started(FORK));
    assert_eq!(w.windows(), ["Summary|0"]);

    // Into the running session, with a title made of what tmux would read as its own.
    assert_eq!(resume(PLAIN), ok);
    assert_eq!(w.resumed(PLAIN), started(PLAIN));
    assert_eq!(w.windows(), ["Summary|0".into(), format!("{ODD}|0")]);

    // A window opened by hand has the name tmux made up, until a hook sees the title.
    let pane = w.tmux(&[
        "new-window",
        "-d",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        &format!("={SESSION}"),
    ]);
    // `-T` is a format too, hence the doubled `#`.
    w.tmux(&["select-pane", "-t", &pane, "-T", "✳ -x ##S #[derive]"]);
    assert!(w.windows()[2].ends_with("|1"), "{:?}", w.windows());
    let mut hook = w
        .cmd(env!("CARGO_BIN_EXE_hive"))
        .args(["hook", "UserPromptSubmit"])
        .env("TMUX_PANE", &pane)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let event = serde_json::json!({
        "session_id": "b0000000-1111-4111-8111-111111111111", "cwd": w.worktree(),
        "hook_event_name": "UserPromptSubmit", "prompt": "hi",
    });
    writeln!(hook.stdin.take().unwrap(), "{event}").unwrap();
    assert!(hook.wait().unwrap().success());
    assert_eq!(w.windows()[2], format!("{ODD}|0"));
}

/// What keeps the tests off the tmux server of whoever runs them. Nothing is started.
fn isolated_with(tmpdir: &str) {
    let mut c = Command::new("tmux");
    c.env_remove("TMUX").env("TMUX_TMPDIR", tmpdir);
    support::isolated(c);
}

#[test]
#[should_panic(expected = "must remove $TMUX")]
fn a_command_that_keeps_tmux_is_refused() {
    support::isolated(Command::new("tmux"));
}

#[test]
#[should_panic(expected = "TMUX_TMPDIR must be")]
fn a_tmux_directory_that_is_gone_is_refused() {
    isolated_with("/tmp/hive-no-such-directory");
}

/// The descriptors it may not pass on are marked, not closed: one of them reports this.
#[test]
fn an_isolated_program_that_is_not_there_is_an_error() {
    let mut c = Command::new("/hive-no-such-program");
    c.env_remove("TMUX")
        .env("TMUX_TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let e = support::isolated(c).spawn().unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
}

fn refusal(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let panic = std::panic::catch_unwind(f).expect_err("it was accepted");
    panic.downcast_ref::<String>().unwrap().clone()
}

/// `kill_server` ends what `server_socket` gives it and looks nowhere else. Only the
/// second is called here: if the refusal broke, a kill would reach the real server.
#[test]
fn a_shared_tmux_server_is_refused_also_through_a_link() {
    let own =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("own-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&own);
    // SAFETY: no arguments, cannot fail.
    let sockets = own.join(format!("tmux-{}", unsafe { libc::getuid() }));
    std::fs::create_dir_all(&sockets).unwrap();
    let link = own.join("link");
    std::os::unix::fs::symlink("/tmp", &link).unwrap();

    let shared = "is a shared tmux directory";
    for dir in [
        "/tmp".into(),
        "/tmp/../tmp/".into(),
        std::env::temp_dir(),
        link.clone(),
    ] {
        let kill = refusal(|| drop(support::server_socket(&dir)));
        assert!(kill.contains(shared), "{dir:?}: {kill}");
        let command = refusal(|| isolated_with(dir.to_str().unwrap()));
        assert!(command.contains(shared), "{dir:?}: {command}");
    }
    // The directory of the tmux the tests were started under.
    let inherited = refusal(|| drop(support::own_dir_in(&own, Some(own.clone()))));
    assert!(inherited.contains(shared), "{inherited}");
    assert!(support::own_dir_in(&own, Some(link.clone())).is_some());

    // Its own directory: the socket when there is one, and nothing once it is gone.
    assert_eq!(support::server_socket(&own), None);
    let socket = sockets.join("default");
    std::fs::write(&socket, "").unwrap();
    let real = own.canonicalize().unwrap();
    let found = support::server_socket(&own).unwrap();
    assert_eq!(found, real.join(socket.strip_prefix(&own).unwrap()));

    // The socket, or its directory, is a link to another one.
    let elsewhere = own.join("elsewhere");
    std::fs::rename(&sockets, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &sockets).unwrap();
    let linked = "a link to another server's socket";
    assert!(refusal(|| drop(support::server_socket(&own))).contains(linked));
    std::fs::remove_file(&sockets).unwrap();
    std::fs::create_dir(&sockets).unwrap();
    std::os::unix::fs::symlink(elsewhere.join("default"), &socket).unwrap();
    assert!(refusal(|| drop(support::server_socket(&own))).contains(linked));

    std::fs::remove_dir_all(&own).unwrap();
    assert_eq!(support::server_socket(&own), None);
}

/// hive names the socket of its private server itself, so that tmux never looks for one: not
/// when the directory is there (it could go before tmux looks), nor when it is gone. The
/// `tmux` here only notes how it was called.
#[test]
fn hive_names_the_socket_of_a_private_server() {
    let root =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("names-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for d in ["bin", "home", "there"] {
        std::fs::create_dir_all(root.join(d)).unwrap();
    }
    let root = root.canonicalize().unwrap();
    let (fake, log) = (root.join("bin/tmux"), root.join("calls"));
    let script = format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display());
    std::fs::write(&fake, script).unwrap();
    let ok = Command::new("chmod").arg("+x").arg(&fake).status();
    assert!(ok.unwrap().success());
    for dir in ["there", "gone"] {
        let _ = std::fs::remove_file(&log);
        let out = support::hive_cmd()
            .args(["overview", "--json"])
            .env("HOME", root.join("home"))
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join("bin").display()),
            )
            .env("TMUX_TMPDIR", root.join(dir))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let calls = std::fs::read_to_string(&log).unwrap();
        // SAFETY: no arguments, cannot fail.
        let uid = unsafe { libc::getuid() };
        let socket = format!("-S {}/{dir}/tmux-{uid}/default ", root.display());
        assert!(!calls.is_empty());
        assert!(calls.lines().all(|l| l.starts_with(&socket)), "{calls}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}
