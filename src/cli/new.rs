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
use crate::common::conversations::start_conversation;
use crate::common::persistence::unskip_session;
use crate::common::terminal::{self, Terminal};
use crate::common::tmux;

/// How long a Ghostty that was just started gets to attach to tmux.
const ATTACH_WAIT: Duration = Duration::from_secs(10);

pub fn run_new(project: &str, prompt: Option<String>, no_switch: bool) -> Result<()> {
    let prompt = text_arg(prompt)?;
    let session = start_conversation(project, None, prompt.as_deref(), !no_switch)?;
    println!("Started a conversation in {session}");
    if no_switch {
        return Ok(());
    }
    // Opening a skipped session is choosing to work in it.
    unskip_session(&session);
    if let Err(why) = show(&session) {
        eprintln!("The conversation runs in {session}, but {why}");
    }
    Ok(())
}

/// Put `session`, whose current window is the new one, in front of the person.
fn show(session: &str) -> Result<(), String> {
    let tty = match attached_tty() {
        Some(tty) => tty,
        None => start_terminal()?,
    };
    if !tmux::switch_client_to(&tty, session, None) {
        return Err("the terminal could not be moved to it".into());
    }
    // A client in another terminal is moved, but Ghostty is not what shows it.
    if terminal::detect() != Some(Terminal::Ghostty) {
        return Ok(());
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
    let by_hand = "no terminal is attached to tmux: run `hive start` in one";
    if !terminal::raise() {
        return Err(by_hand.into());
    }
    let since = Instant::now();
    while since.elapsed() < ATTACH_WAIT {
        if let Some(tty) = attached_tty() {
            return Ok(tty);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(by_hand.into())
}

fn attached_tty() -> Option<String> {
    tmux::pick_client(&tmux::list_clients()).map(|c| c.tty.clone())
}
