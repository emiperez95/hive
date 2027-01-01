//! What keeps the tests off the tmux server of whoever runs them.
//!
//! tmux falls back to `/tmp` **without a word** when `TMUX_TMPDIR` names a directory that is
//! not there. A test that removed its directory and then ran `kill-server` under that
//! environment ended the developer's own server, and every conversation in it. So:
//! a command is checked before it is handed out ([`isolated`]), and a server is ended by
//! the path of its socket ([`kill_server`]), which has no fallback, after the same check of
//! its directory ([`own_dir`]).

#![allow(dead_code)] // each test binary uses its own part

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// `dir` resolved, or `None` when it is not there. Panics on a directory that other tmux
/// servers use, also through a link: the system's temporary ones, and `inherited`, the one
/// in the environment the tests were started with.
pub fn own_dir_in(dir: &Path, inherited: Option<PathBuf>) -> Option<PathBuf> {
    let real = dir.canonicalize().ok().filter(|d| d.is_dir())?;
    let shared = ["/tmp".into(), "/private/tmp".into(), std::env::temp_dir()];
    for d in shared.into_iter().chain(inherited) {
        assert!(
            d.canonicalize().ok().as_ref() != Some(&real),
            "{dir:?} is a shared tmux directory ({d:?}), not one of the test's own"
        );
    }
    Some(real)
}

fn own_dir(dir: &Path) -> Option<PathBuf> {
    own_dir_in(dir, std::env::var_os("TMUX_TMPDIR").map(PathBuf::from))
}

/// `c`, after a check that it cannot reach a shared tmux server: `$TMUX` is removed and
/// `TMUX_TMPDIR` is a directory of the test's own that exists. Panics otherwise. Comes last:
/// a variable set after it is not checked.
pub fn isolated(c: Command) -> Command {
    let env = |name: &str| c.get_envs().find(|(k, _)| *k == OsStr::new(name));
    assert!(
        matches!(env("TMUX"), Some((_, None))),
        "a test command must remove $TMUX: it names the server of whoever runs the tests"
    );
    let dir = env("TMUX_TMPDIR").and_then(|(_, v)| v).map(Path::new);
    assert!(
        dir.and_then(own_dir).is_some(),
        "TMUX_TMPDIR must be an existing directory of the test's own, not {dir:?}: tmux \
         would use the shared one in /tmp"
    );
    c
}

/// `hive` with no way to the conversation, the tmux server or the files (`~/.hive`, `~/.claude`)
/// of whoever runs the tests: its tmux directory is one in `target/`, where no server runs, and
/// its home is a folder there. All tests share that home and it stays between runs: one that
/// writes sets a `HOME` of its own.
pub fn hive_cmd() -> Command {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let home = tmp.join("home");
    std::fs::create_dir_all(home.join(".hive/cache")).unwrap();
    let mut c = Command::new(env!("CARGO_BIN_EXE_hive"));
    c.env("TMUX_TMPDIR", tmp)
        .env("HOME", home)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("CLAUDE_PID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_CONFIG_DIR");
    isolated(c)
}

/// The socket of the private server whose `TMUX_TMPDIR` was `dir`: none when no server ran,
/// or the directory is gone. Panics on a shared directory, and on a link to a socket
/// elsewhere. Starts nothing, so a test of the refusal can call it without a server at risk.
pub fn server_socket(dir: &Path) -> Option<PathBuf> {
    // SAFETY: no arguments, cannot fail.
    let uid = unsafe { libc::getuid() };
    let socket = own_dir(dir)?.join(format!("tmux-{uid}")).join("default");
    let real = socket.canonicalize().ok()?;
    assert!(
        real == socket,
        "{socket:?} is a link to another server's socket, {real:?}"
    );
    Some(socket)
}

/// End the private server whose `TMUX_TMPDIR` was `dir`, and only that one
/// ([`server_socket`]). A server that stays is reported: its directory goes next.
pub fn kill_server(dir: &Path) {
    let Some(socket) = server_socket(dir) else {
        return;
    };
    let out = Command::new("tmux")
        .arg("-S")
        .arg(&socket)
        .arg("kill-server")
        .env_remove("TMUX")
        .stdin(Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => {}
        // It ended by itself, with its last window.
        Ok(o) if String::from_utf8_lossy(&o.stderr).contains("no server running") => {}
        other => eprintln!("the tmux server at {socket:?} was not ended: {other:?}"),
    }
}

/// A child and whatever it started, ended together when this is dropped, also by a test that
/// fails. A script's `sleep` outlives the script.
pub struct Group(Child);

impl Group {
    pub fn start(c: &mut Command) -> Group {
        use std::os::unix::process::CommandExt;
        let c = c.process_group(0);
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Group(c.spawn().unwrap())
    }

    pub fn id(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // SAFETY: the group was made for this child, which has not been waited for yet.
        unsafe { libc::killpg(self.0.id() as i32, libc::SIGKILL) };
        let _ = self.0.wait();
    }
}
