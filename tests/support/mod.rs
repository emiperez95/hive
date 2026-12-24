//! What keeps the tests off the tmux server of whoever runs them.
//!
//! tmux falls back to `/tmp` **without a word** when `TMUX_TMPDIR` names a directory that is
//! not there. A test that removed its directory and then ran `kill-server` under that
//! environment ended the developer's own server, and every conversation in it. So:
//! a command is checked before it is handed out ([`isolated`]), and a server is ended by
//! the path of its socket ([`kill_server`]), which has no fallback.

#![allow(dead_code)] // each test binary uses its own part

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Stdio};

/// `c`, after a check that it cannot reach a shared tmux server: `$TMUX` is removed and
/// `TMUX_TMPDIR` is a directory of the test's own that exists. Panics otherwise.
pub fn isolated(c: Command) -> Command {
    let env = |name: &str| c.get_envs().find(|(k, _)| *k == OsStr::new(name));
    assert!(
        matches!(env("TMUX"), Some((_, None))),
        "a test command must remove $TMUX: it names the server of whoever runs the tests"
    );
    let dir = env("TMUX_TMPDIR").and_then(|(_, v)| v).map(Path::new);
    let real = dir.and_then(|d| d.canonicalize().ok());
    assert!(
        real.as_deref().is_some_and(|d| d.is_dir()
            && d != Path::new("/tmp")
            && d != Path::new("/private/tmp")),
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

/// End the private server whose `TMUX_TMPDIR` was `dir`, and only that one. No server, or no
/// directory any more: nothing happens.
pub fn kill_server(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let socket = e.path().join("default");
        if e.file_name().to_string_lossy().starts_with("tmux-") && socket.exists() {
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
}
