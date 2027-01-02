//! Closing the window of a conversation that hive or an agent is done with. Transcripts, files,
//! branches and worktrees are never touched here.
//!
//! - **[`close_one`] is for hive itself**: the greetings of earlier days (`cli/greeting.rs`) and
//!   finished children (`common/finished.rs`). It closes only what nobody uses.
//! - **[`close_asked`] is for `hive close`**, which was told to.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};

use crate::common::conversations::{close_window, gather_conversations};
use crate::common::frozen::FrozenState;
use crate::common::registry::{Conversation, ConversationRegistry, ConversationSidecar};
use crate::common::reports::{self, Inbox};
use crate::common::{asleep, auto_sleep, tmux};

/// How long the view of one that was just put to sleep may take to show up.
const VIEW_WAIT: Duration = Duration::from_secs(5);

/// Close the window of `id`, last seen in `seen_pane`, whoever uses it. One that reported may be
/// on its way to sleep at this very moment: then this waits, and closes its view.
pub fn close_asked(id: &str, seen_pane: Option<&str>) -> Result<()> {
    let _lock = asleep::locked(id)?;
    let since = Instant::now();
    loop {
        let Err(e) = close_window(id, seen_pane) else {
            return Ok(());
        };
        // Its Claude has ended, and the view is not up yet.
        let sidecar = ConversationSidecar::load_strict()?;
        let o = sidecar.conversations.get(id);
        if o.is_none_or(|o| o.asleep.is_none()) || since.elapsed() > VIEW_WAIT {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Close `c`, which has a window or sleeps without one. An error says why it stays.
///
/// An idle one is put to sleep first. That ends its Claude by the rules of `hive sleep`, with the
/// last look at its input box, and leaves a window in which nothing can be lost.
pub fn close_one(
    c: &Conversation,
    reg: &ConversationRegistry,
    min_idle: Duration,
    shown: &HashSet<String>,
) -> Result<()> {
    let id = c.id.as_str();
    if c.pinned {
        bail!("it is pinned");
    }
    let sidecar = ConversationSidecar::load_strict()?;
    let o = sidecar.conversations.get(id);
    if o.is_some_and(|o| o.wait.as_ref().is_some_and(|w| w.armed)) {
        bail!("it sleeps until another conversation answers");
    }
    let children = reports::children_of(id, &sidecar, reg, &FrozenState::load_strict()?);
    if children
        .iter()
        .any(|k| k.standing == reports::Standing::Out)
    {
        bail!("a conversation that it started is still out");
    }
    if shown.contains(id) {
        bail!("it was on a screen a moment ago");
    }
    if Inbox::of(id)?.unannounced() > 0 {
        bail!("a message for it is on its way");
    }
    // Before its Claude is ended, too: a window goes with everything that is in it.
    if let Some(p) = &c.placement {
        alone_in_window(p.pane_id.as_deref())?;
    }
    if c.is_asleep() && c.placement.is_none() {
        return asleep::close_unseen(id);
    }
    if !c.is_asleep() {
        asleep::put_to_sleep_if(id, |c| auto_sleep::left_alone(c, min_idle))?;
    }
    close_view(id)
}

/// An error when a person split the window of `pane`: what runs beside it would be killed too.
fn alone_in_window(pane: Option<&str>) -> Result<()> {
    let count = pane.and_then(|p| tmux::display_message_for_pane(p, "#{window_panes}"));
    match count.as_deref() {
        Some("1") => Ok(()),
        Some(_) => bail!("its window has another pane"),
        None => bail!("its window can't be looked at"),
    }
}

/// Close the window that shows sleeping conversation `id`.
fn close_view(id: &str) -> Result<()> {
    // No wake and no message comes in between.
    let _lock = asleep::locked(id)?;
    let since = Instant::now();
    loop {
        let reg = gather_conversations();
        let c = reg.conversations.get(id);
        let c = c.ok_or_else(|| anyhow!("its transcript is gone"))?;
        if !c.is_asleep() {
            bail!("it was woken");
        }
        if c.pinned {
            bail!("it is pinned");
        }
        if Inbox::of(id)?.unannounced() > 0 {
            bail!("a message for it is on its way");
        }
        if let Some(p) = &c.placement {
            auto_sleep::off_screen(c)?;
            alone_in_window(p.pane_id.as_deref())?;
            return close_window(id, p.pane_id.as_deref());
        }
        if since.elapsed() > VIEW_WAIT {
            bail!("it sleeps, and its window was not found");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}
