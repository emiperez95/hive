//! `hive new`: a new conversation in a project, brought in front of the person.
//!
//! Alfred calls it (docs/alfred.md): no tty, no `$TMUX` and a bare PATH. So it moves the
//! client a person is at, as the dashboard and the sidebar do, and never attaches one.
//!
//! An error means that nothing was started. When the conversation runs but could not be
//! shown, that goes to stderr and the exit is 0: a caller that repeats a failed command would
//! start it twice.

use std::time::{Duration, Instant};

use anyhow::Result;

use crate::cli::spawn::text_arg;
use crate::common::conversations::{start_conversation, Started};
use crate::common::persistence::unskip_session;
use crate::common::terminal::{self, Terminal};
use crate::common::tmux;

/// How long a Ghostty that was just started gets to attach to tmux.
const ATTACH_WAIT: Duration = Duration::from_secs(10);

pub fn run_new(project: &str, prompt: Option<String>, no_switch: bool) -> Result<()> {
    let prompt = text_arg(prompt)?;
    let Started { session, pane } =
        start_conversation(project, None, prompt.as_deref(), !no_switch)?;
    println!("Started a conversation in {session}");
    if no_switch {
        return Ok(());
    }
    // Opening a skipped session is choosing to work in it.
    unskip_session(&session);
    if let Err(why) = show(&pane) {
        eprintln!("The conversation runs in {session}, but {why}");
    }
    Ok(())
}

/// Put `pane` in front of the person.
pub(crate) fn show(pane: &str) -> Result<(), String> {
    let tty = match attached_tty() {
        Some(tty) => tty,
        None => start_terminal()?,
    };
    if !tmux::switch_client_to_pane(&tty, pane) {
        return Err("the terminal could not be moved to it".into());
    }
    // The client used last may be one over ssh, from a phone: say so, or nothing seems to
    // have happened.
    if terminal::detect() != Some(Terminal::Ghostty) {
        return Err("the terminal used last is not Ghostty, so it was not raised".into());
    }
    if !terminal::raise() {
        return Err("Ghostty could not be raised".into());
    }
    if !terminal::focus_work_split() {
        return Err(
            "the keyboard may be on another split: allow the app that ran this to control \
             Ghostty (System Settings, Privacy & Security, Automation)"
                .into(),
        );
    }
    Ok(())
}

/// Start Ghostty and wait for its tmux client. It attaches by itself when its config has
/// `initial-command = hive start`, to any session; the caller moves it from there.
fn start_terminal() -> Result<String, String> {
    if !terminal::raise() {
        return Err("no terminal is attached to tmux and Ghostty could not be started".into());
    }
    let since = Instant::now();
    while since.elapsed() < ATTACH_WAIT {
        if let Some(tty) = attached_tty() {
            return Ok(tty);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("no terminal is attached to tmux: run `hive start` in Ghostty".into())
}

fn attached_tty() -> Option<String> {
    tmux::pick_client(&tmux::list_clients()).map(|c| c.tty.clone())
}
