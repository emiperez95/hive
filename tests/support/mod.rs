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
use std::process::{Command, Stdio};

/// `dir` resolved, or `None` when it is not there. Panics on a directory that other tmux
/// servers use, also through a link: the system's temporary ones, and the one in the
/// environment the tests were started with.
fn own_dir(dir: &Path) -> Option<PathBuf> {
    let real = dir.canonicalize().ok().filter(|d| d.is_dir())?;
    let shared = ["/tmp".into(), "/private/tmp".into(), std::env::temp_dir()];
    let inherited = std::env::var_os("TMUX_TMPDIR").map(PathBuf::from);
    for d in shared.into_iter().chain(inherited) {
        assert!(
            d.canonicalize().ok().as_ref() != Some(&real),
            "{dir:?} is a shared tmux directory ({d:?}), not one of the test's own"
        );
    }
    Some(real)
}

/// `c`, after a check that it cannot reach a shared tmux server: `$TMUX` is removed and
/// `TMUX_TMPDIR` is a directory of the test's own that exists. Panics otherwise.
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

/// `hive` with no way to the conversation or the tmux server of whoever runs the tests: its
/// tmux directory is one in `target/`, where no server runs.
pub fn hive_cmd() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_hive"));
    c.env("TMUX_TMPDIR", env!("CARGO_TARGET_TMPDIR"))
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .env_remove("CLAUDE_PID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_CONFIG_DIR");
    isolated(c)
}

/// The sockets of the private server whose `TMUX_TMPDIR` was `dir`: none when no server ran,
/// or the directory is gone. Panics on a shared directory. Starts nothing, so a test of the
/// refusal can call it without a server at risk.
pub fn server_sockets(dir: &Path) -> Vec<PathBuf> {
    let Some(entries) = own_dir(dir).and_then(|d| std::fs::read_dir(d).ok()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("tmux-"))
        .map(|e| e.path().join("default"))
        .filter(|socket| socket.exists())
        .collect()
}

/// End the private server whose `TMUX_TMPDIR` was `dir`, and only that one
/// ([`server_sockets`]).
pub fn kill_server(dir: &Path) {
    for socket in server_sockets(dir) {
        let _ = Command::new("tmux")
            .arg("-S")
            .arg(&socket)
            .arg("kill-server")
            .env_remove("TMUX")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}
