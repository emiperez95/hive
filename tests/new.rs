//! `hive new`, and the Alfred workflow's script that calls it: a private `$HOME`, a private
//! tmux server and a fake `claude` that records the arguments it got. `open` and `osascript`
//! are fakes too, so no test moves the Ghostty of whoever runs it.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

mod support;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct World {
    root: PathBuf,
}

impl World {
    fn new(tag: &str) -> World {
        // Canonical and short: a pane's cwd is the resolved path, a socket path is limited.
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-new-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "bin",
            "home/.hive/cache",
            "home/.local/bin",
            "tmux",
            "front",
            "net",
            "started",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let r = root.display();
        // Its folder and its arguments, each ended by a NUL; whole when it appears.
        script(
            &root.join("bin/claude"),
            &format!(
                "for a in \"$PWD\" \"$@\"; do printf '%s\\0' \"$a\"; done > '{r}/tmp.'$$\n\
                 mv '{r}/tmp.'$$ '{r}/started/'$$\nsleep 600"
            ),
        );
        // `open` fails, as without Ghostty, until a test says what it does.
        script(
            &root.join("bin/open"),
            &format!(
                "echo \"open $*\" >> '{r}/gui'\n[ -x '{r}/ghostty' ] || exit 1\nexec '{r}/ghostty'"
            ),
        );
        script(
            &root.join("bin/osascript"),
            &format!("echo osascript >> '{r}/gui'\n[ ! -e '{r}/refused' ]"),
        );
        std::fs::write(
            root.join("home/.hive/projects.toml"),
            format!(
                "[projects.front]\nemoji = \"🗂️\"\ndisplay_name = \"Front\"\n\
                 project_root = \"{r}/front\"\n\n\
                 [projects.net]\nemoji = \"N\"\nproject_root = \"{r}/net\"\n\n\
                 [projects.gone]\nemoji = \"G\"\nproject_root = \"{r}/nowhere\"\n"
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            env!("CARGO_BIN_EXE_hive"),
            root.join("home/.local/bin/hive"),
        )
        .unwrap();
        World { root }
    }

    /// `program` with the environment Alfred gives a script (no locale, no profile, a bare
    /// PATH), and nothing else but the fakes and the private tmux server.
    fn cmd(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut c = Command::new(program);
        let bare = "/usr/bin:/bin:/usr/sbin:/sbin";
        // By name, not `env_clear`: `isolated` checks that $TMUX was removed.
        for (name, _) in std::env::vars_os() {
            c.env_remove(name);
        }
        c.env_remove("TMUX")
            .env("HOME", self.root.join("home"))
            .env(
                "PATH",
                format!("{}:{bare}", self.root.join("bin").display()),
            )
            .env("SHELL", "/bin/sh")
            .env("TMUX_TMPDIR", self.root.join("tmux"))
            .env("HIVE_NO_NOTIFY", "1")
            // A shell that ends with the server would write it into a folder being removed.
            .env("HISTFILE", "/dev/null")
            .current_dir(&self.root);
        support::isolated(c)
    }

    fn hive(&self, args: &[&str], input: &str) -> Output {
        run(
            self.cmd(env!("CARGO_BIN_EXE_hive"))
                .arg("new")
                .args(args)
                .env("HIVE_TERMINAL", "ghostty"),
            input,
        )
    }

    /// The workflow's own script; what it prints becomes a notification.
    fn alfred(&self, project: &str, text: &str, env: &[(&str, &str)]) -> String {
        let out = ok(run(
            self.cmd("/bin/bash")
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/assets/alfred/new-conversation"
                ))
                .arg(text)
                .env("hive_project", project)
                .envs(env.iter().copied()),
            "",
        ));
        String::from_utf8(out.stdout).unwrap()
    }

    /// Run `f`, then what the one `claude` it started was given: its folder, then its
    /// arguments.
    fn started(&self, f: impl FnOnce()) -> Vec<String> {
        let files = || -> BTreeSet<PathBuf> {
            std::fs::read_dir(self.root.join("started"))
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect()
        };
        let before = files();
        f();
        let new = wait_for("claude to start", || {
            files().difference(&before).next().cloned()
        });
        let text = std::fs::read_to_string(new).unwrap();
        text.split_terminator('\0').map(str::to_string).collect()
    }

    fn tmux(&self, args: &[&str]) -> String {
        let out = self
            .cmd(tmux_path())
            .env("LC_CTYPE", "UTF-8")
            .arg("-u")
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn session(&self, name: &str, dir: &str) {
        let dir = self.root.join(dir);
        self.tmux(&["new-session", "-d", "-s", name, "-c", dir.to_str().unwrap()]);
    }

    fn windows(&self, session: &str) -> usize {
        self.tmux(&["list-windows", "-t", &format!("={session}")])
            .lines()
            .count()
    }

    /// The window that the attached client shows.
    fn client_window(&self) -> String {
        self.tmux(&["list-clients", "-F", "#{window_id}"])
    }

    /// The session that the attached client shows.
    fn client(&self) -> String {
        self.tmux(&["list-clients", "-F", "#{client_session}"])
    }

    /// A terminal attached to `session`: one that runs in a pane of the same server.
    fn attach(&self, session: &str) {
        self.tmux(&["new-session", "-d", "-s", "term", &attach_command(session)]);
        wait_for("the client", || (self.client() == session).then_some(()));
    }

    fn gui(&self) -> String {
        std::fs::read_to_string(self.root.join("gui")).unwrap_or_default()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        support::kill_server(&self.root.join("tmux"));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const FRONT: &str = "🗂️ Front";

/// The bare PATH of these tests does not have it.
fn tmux_path() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("tmux"))
        .find(|p| p.is_file())
        .unwrap()
}

/// By the socket's path, which has no fallback to another server.
fn attach_command(session: &str) -> String {
    let tmux = tmux_path();
    let tmux = tmux.display();
    format!("s=${{TMUX%%,*}}; unset TMUX; exec {tmux} -S \"$s\" attach -t '={session}'")
}

fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn run(c: &mut Command, input: &str) -> Output {
    use std::io::Write;
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // One that reads nothing may be gone already.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn ok(o: Output) -> Output {
    assert!(o.status.success(), "{o:?}");
    o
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

/// Skips where tmux is missing, and fails there in CI.
fn no_tmux() -> bool {
    let missing = Command::new("tmux").arg("-V").output().is_err();
    if missing {
        assert!(std::env::var_os("CI").is_none(), "tmux is not installed");
        eprintln!("skipped: tmux is not installed");
    }
    missing
}

#[test]
fn a_dead_session_is_made_and_a_live_one_gets_a_window() {
    if no_tmux() {
        return;
    }
    let w = World::new("a");
    let front = w.root.join("front").display().to_string();

    let got = w.started(|| {
        ok(w.hive(&["front", "--no-switch", "plan", "the trip"], ""));
    });
    assert_eq!(got, [front.as_str(), "plan the trip"]);
    assert_eq!(w.windows(FRONT), 1);

    let got = w.started(|| {
        ok(w.hive(&["front", "--no-switch"], ""));
    });
    assert_eq!(got, [front.as_str()], "no text: an empty conversation");
    assert_eq!(w.windows(FRONT), 2);
    assert_eq!(w.gui(), "", "--no-switch raises nothing");
}

#[test]
fn what_cannot_start_is_an_error_and_starts_nothing() {
    if no_tmux() {
        return;
    }
    let w = World::new("b");
    for (project, why) in [
        ("nope", "unknown project 'nope'"),
        ("gone", "'gone' has no folder at"),
    ] {
        let out = w.hive(&[project, "hi"], "");
        assert!(!out.status.success(), "{out:?}");
        assert!(err(&out).contains(why), "{out:?}");
    }
    assert_eq!(w.tmux(&["list-sessions"]), "");
    assert_eq!(w.gui(), "");
}

/// Through the workflow's own script, in the environment Alfred runs it in.
#[test]
fn what_is_typed_in_alfred_reaches_claude_unchanged() {
    if no_tmux() {
        return;
    }
    let w = World::new("c");
    w.session("N net", "net");
    let pwned = w.root.join("pwned").display().to_string();
    let nasty = format!("it's \"x\" `touch {pwned}` $(touch {pwned}) \\ %s; !! ~ * #{{pane_id}} ;");
    let long = format!("{nasty}\n").repeat(40) + "the end";
    // (typed, the arguments claude gets)
    let cases: [(&str, &[&str]); 9] = [
        (&nasty, &[&nasty]),
        (&long, &[&long]),
        ("¿qué tal? ñandú 🧹", &["¿qué tal? ñandú 🧹"]),
        ("two\nlines", &["two\nlines"]),
        ("a\ttab", &["a\ttab"]),
        ("- buy milk", &["--", "- buy milk"]),
        ("--no-switch me", &["--", "--no-switch me"]),
        // A lone word must not be read as a subcommand of claude, nor `-` as hive's stdin.
        ("update", &["update "]),
        ("-", &["--", "- "]),
    ];
    for (typed, args) in cases {
        let got = w.started(|| {
            // No terminal is attached here, and only that is said.
            let said = w.alfred("net", typed, &[]);
            assert_eq!(
                said,
                "The conversation runs in N net, but no terminal is attached to tmux and \
                 Ghostty could not be started"
            );
        });
        assert_eq!(&got[1..], args, "typed: {typed:?}");
    }
    assert!(!w.root.join("pwned").exists(), "a shell ran the text");
}

#[test]
fn alfred_is_told_what_went_wrong() {
    let w = World::new("d");
    let said = w.alfred("nope", "hi", &[]);
    assert_eq!(said, "Error: unknown project 'nope'");
    let hive = w.root.join("home/.local/bin/hive");
    std::fs::remove_file(&hive).unwrap();
    assert!(w.alfred("net", "hi", &[]).contains("is not installed"));
    script(&hive, "exit 3");
    assert_eq!(w.alfred("net", "hi", &[]), "hive failed (exit 3)");
}

/// Alfred runs them at the same time: each message gets its own window, whoever makes the
/// session.
#[test]
fn messages_sent_at_once_all_start() {
    if no_tmux() {
        return;
    }
    let w = World::new("g");
    std::thread::scope(|s| {
        for i in 0..4 {
            let w = &w;
            s.spawn(move || ok(w.hive(&["front", "--no-switch", &format!("message {i}")], "")));
        }
    });
    let sent = wait_for("four conversations", || {
        let mut sent: Vec<String> = std::fs::read_dir(w.root.join("started"))
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .map(|t| t.split('\0').nth(1).unwrap().to_string())
            .collect();
        sent.sort();
        (sent.len() == 4).then_some(sent)
    });
    assert_eq!(sent, ["message 0", "message 1", "message 2", "message 3"]);
    assert_eq!(w.windows(FRONT), 4);
}

/// A pipe that is not close-on-exec, as every new one is for a moment on macOS: the tmux
/// server that `hive` starts must not hold it, or whoever reads it waits for the server's end.
#[test]
fn a_server_started_by_a_test_holds_no_pipe_of_another_one() {
    use std::os::fd::{FromRawFd, OwnedFd};
    if no_tmux() {
        return;
    }
    let w = World::new("i");
    let mut fds = [0; 2];
    // SAFETY: room for the two descriptors it makes, which nothing else owns.
    let (read, write) = unsafe {
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0);
        (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
    };
    w.started(|| {
        ok(w.hive(&["front", "--no-switch"], ""));
    });
    drop(write);
    let mut end = libc::pollfd {
        fd: std::os::fd::AsRawFd::as_raw_fd(&read),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid entry. Another test's command may have the pipe for a moment.
    let ready = unsafe { libc::poll(&mut end, 1, 10_000) };
    assert_eq!(w.windows(FRONT), 1, "the server runs");
    assert_eq!(ready, 1, "the server holds the pipe open");
}

#[test]
fn the_client_moves_to_it_and_no_switch_leaves_it_alone() {
    if no_tmux() {
        return;
    }
    let w = World::new("e");
    w.session("N net", "net");
    w.attach("N net");
    let skipped = w.root.join("home/.hive/cache/skipped.txt");
    std::fs::write(&skipped, "N net\n").unwrap();
    let is_skipped = || {
        std::fs::read_to_string(&skipped)
            .unwrap_or_default()
            .contains("N net")
    };

    // Its session is the one on screen: the window there stays.
    let before = w.client_window();
    w.started(|| {
        ok(w.hive(&["net", "--no-switch", "in the back"], ""));
    });
    assert_eq!(w.client_window(), before);
    assert_eq!(w.windows("N net"), 2);
    assert!(is_skipped());
    assert_eq!(w.gui(), "");

    // `open` fails: it runs, the client is on it, and that is an exit 0.
    let mut said = String::new();
    w.started(|| said = err(&ok(w.hive(&["net", "in front"], ""))));
    assert_eq!(w.windows("N net"), 3);
    let new = w.tmux(&["list-windows", "-t", "=N net", "-F", "#{window_id}"]);
    assert_eq!(Some(w.client_window().as_str()), new.lines().last());
    assert!(!is_skipped());
    assert!(said.contains("Ghostty could not be raised"), "{said}");

    // As Alfred runs it, and all goes well: nothing to say.
    script(&w.root.join("ghostty"), "");
    let _ = std::fs::remove_file(w.root.join("gui"));
    let ghostty = [("HIVE_TERMINAL", "ghostty")];
    w.started(|| said = w.alfred("front", "from Alfred", &ghostty));
    assert_eq!(w.client(), FRONT);
    // Elsewhere there is no Ghostty to raise.
    if cfg!(target_os = "macos") {
        assert_eq!(said, "");
        assert_eq!(
            w.gui(),
            "open -a Ghostty\nosascript\n",
            "raised, then focused"
        );
    }

    // The client is in another terminal: it moves, Ghostty is left alone, and that is said.
    let _ = std::fs::remove_file(w.root.join("gui"));
    w.started(|| said = w.alfred("net", "from a phone", &[]));
    assert_eq!(w.client(), "N net");
    assert!(said.contains("is not Ghostty"), "{said}");
    assert_eq!(w.gui(), "");
}

/// Ghostty runs with no window open: it opens a plain shell, and no client comes.
#[cfg(target_os = "macos")]
#[test]
fn a_ghostty_that_does_not_attach_is_said_and_starts_it_once() {
    if no_tmux() {
        return;
    }
    let w = World::new("h");
    script(&w.root.join("ghostty"), "");
    w.started(|| {
        let out = ok(w.hive(&["front", "hello"], ""));
        assert!(err(&out).contains("run `hive start` in Ghostty"), "{out:?}");
    });
    assert_eq!(w.windows(FRONT), 1);
}

/// The package Alfred imports: its files, and a plist that runs the script in it.
#[cfg(target_os = "macos")]
#[test]
fn the_workflow_packs() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new(repo.join("scripts/alfred-workflow.sh"))
        .arg("--no-open")
        .output()
        .unwrap();
    let file = String::from_utf8(ok(out).stdout).unwrap();
    let list = Command::new("unzip")
        .args(["-Z1", file.trim()])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&list.stdout),
        "info.plist\nnew-conversation\nicon.png\n"
    );
    let plist = repo.join("assets/alfred/info.plist");
    let lint = Command::new("plutil")
        .arg("-lint")
        .arg(&plist)
        .output()
        .unwrap();
    assert!(lint.status.success(), "{lint:?}");
    let plist = std::fs::read_to_string(plist).unwrap();
    for part in ["./new-conversation", "hive_project", "{var:hive_keyword}"] {
        assert!(plist.contains(part), "{part}");
    }
}

/// Ghostty is closed: it is started, attaches where `hive start` puts it, and is moved.
#[cfg(target_os = "macos")]
#[test]
fn a_closed_ghostty_is_started_and_lands_on_it() {
    if no_tmux() {
        return;
    }
    let w = World::new("f");
    w.session("N net", "net");
    let tmux = tmux_path();
    let tmux = tmux.display();
    script(
        &w.root.join("ghostty"),
        &format!(
            "[ \"$({tmux} list-clients)\" ] || {tmux} new-session -d -s term {}",
            hive::common::tmux::sh_quote(&attach_command("N net"))
        ),
    );
    w.started(|| {
        let out = ok(w.hive(&["front", "hello there"], ""));
        assert_eq!(err(&out), "");
    });
    assert_eq!(w.client(), FRONT);

    // Without the permission to script Ghostty it still runs and is on screen: exit 0, and
    // stderr says what is left to do.
    std::fs::write(w.root.join("refused"), "").unwrap();
    w.started(|| {
        let out = ok(w.hive(&["net", "hello again"], ""));
        assert!(err(&out).contains("Automation"), "{out:?}");
    });
    assert_eq!(w.client(), "N net");
}
