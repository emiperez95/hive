//! Data gathering for the web dashboard's JSON API.
//!
//! Projects the shared [`crate::common::conversations`] registry into the wire
//! shapes the dashboard consumes: [`gather_active_views`] (the session-grouped
//! live view, `/api/active`) and [`build_conversation_views`] (the closed/frozen
//! set, `/api/conversations`). A single tmux session can host several Claude
//! windows; each becomes a [`WindowView`] and they aggregate into a
//! [`SessionView`], which the dashboard renders as an accordion.

use crate::common::frozen::FreezeTarget;
use crate::common::persistence::{load_session_todos, load_skipped_sessions};
use crate::common::process::get_process_info;
use crate::common::projects::ProjectRegistry;
use crate::common::registry::{Conversation, ConversationRegistry, Stage};
use crate::common::tmux::get_other_client_sessions;
use crate::ipc::messages::SessionStatus;
use crate::serve::web_types::{
    BoardCard, ConversationView, PlacementView, ProcessView, SessionView, WindowView,
};

use std::collections::{HashMap, HashSet};
use std::time::Instant;
use sysinfo::System;

/// Auto-approved sessions should surface as Working, never as a permission/edit prompt.
fn mask_auto_approve(
    status: Option<SessionStatus>,
    is_auto_approve: bool,
) -> Option<SessionStatus> {
    if !is_auto_approve {
        return status;
    }
    match status {
        Some(SessionStatus::NeedsPermission { .. }) | Some(SessionStatus::EditApproval { .. }) => {
            Some(SessionStatus::Working)
        }
        other => other,
    }
}

/// Pick the session-level status from its windows: a window needing attention wins,
/// then any working window, then waiting, falling back to the first window's status.
fn aggregate_status(windows: &[WindowView]) -> Option<SessionStatus> {
    if windows.is_empty() {
        return None;
    }
    if let Some(w) = windows
        .iter()
        .find(|w| w.status.as_ref().is_some_and(SessionStatus::blocks_human))
    {
        return w.status.clone();
    }
    if windows
        .iter()
        .any(|w| matches!(w.status, Some(SessionStatus::Working)))
    {
        return Some(SessionStatus::Working);
    }
    // A running workflow on any window is busy — surface it above an idle window.
    if let Some(w) = windows
        .iter()
        .find(|w| matches!(w.status, Some(SessionStatus::RunningWorkflow { .. })))
    {
        return w.status.clone();
    }
    if windows
        .iter()
        .any(|w| matches!(w.status, Some(SessionStatus::Waiting)))
    {
        return Some(SessionStatus::Waiting);
    }
    windows.first().and_then(|w| w.status.clone())
}

// ── Conversation-first view (new `/api/conversations`) ──────────────────────

/// Build the conversation-first view for `/api/conversations` from an already-
/// gathered registry (live + closed + frozen, UUID-keyed) so the web dashboard
/// sees the same model as the TUI. The caller gathers the registry once and feeds
/// both this and [`gather_active_views`].
/// The view of one conversation, also of an archived one.
pub(crate) fn conversation_view_of(
    reg: &ConversationRegistry,
    id: &str,
) -> Option<ConversationView> {
    let c = reg.conversations.get(id)?;
    Some(build_conversation_view(c, &ProjectRegistry::load()))
}

pub(crate) fn build_conversation_views(reg: &ConversationRegistry) -> Vec<ConversationView> {
    let projects = ProjectRegistry::load();
    let mut views: Vec<ConversationView> = reg
        .conversations
        .values()
        // Archived conversations stay in the registry (the TUI's project detail
        // lists them with their archive reason) but are set aside by definition —
        // keep them off the Resume view unless they're actually running.
        .filter(|c| !c.archived || c.lifecycle.is_actionable_here())
        .map(|c| build_conversation_view(c, &projects))
        .collect();
    // Live first, then most-recently-active first — a stable, sensible default;
    // the frontend regroups by project/session as needed.
    views.sort_by(|a, b| {
        let a_live = a.lifecycle == "live";
        let b_live = b.lifecycle == "live";
        b_live
            .cmp(&a_live)
            .then_with(|| b.last_activity.cmp(&a.last_activity))
            .then_with(|| a.id.cmp(&b.id))
    });
    views
}

/// The board (`/api/board`): every live, skipped and frozen conversation as a card,
/// plus the closed ones marked Done (moving a card to Done closes it, so without them
/// that column would always be empty), joined with the stage set on it by hand. Pure over the two projections the data
/// thread already publishes plus the overlay, which the caller loads per request so
/// a card moved a moment ago is already in its new column.
///
/// Order is the attention order (the same one `Ctrl+g` walks), then frozen cards by
/// recency — the board sorts within a column by this, so "what next" reads top-down.
pub(crate) fn build_board(
    convs: &[ConversationView],
    active: &[SessionView],
    sidecar: &crate::common::registry::ConversationSidecar,
) -> Vec<BoardCard> {
    let mut windows: HashMap<&str, (&WindowView, bool)> = HashMap::new();
    for s in active {
        for w in &s.windows {
            if let Some(id) = &w.session_id {
                windows.insert(id.as_str(), (w, s.skipped));
            }
        }
    }
    let mut cards: Vec<BoardCard> = convs
        .iter()
        .filter_map(|c| {
            let win = windows.get(c.id.as_str()).copied();
            let overlay = sidecar.conversations.get(&c.id);
            let kind = if c.foreman.is_some() && c.placement.is_none() {
                "foreman"
            } else if c.lifecycle == "live" {
                if win.is_some_and(|(_, skipped)| skipped) {
                    "skipped"
                } else {
                    "live"
                }
            } else if c.frozen {
                "frozen"
            } else if c.asleep.is_some() || overlay.and_then(|o| o.stage) == Some(Stage::Done) {
                // One that sleeps with no view of it (a reboot) is still being worked on.
                "closed"
            } else {
                return None;
            };
            Some(BoardCard {
                host: c.host.clone(),
                unreachable: c.unreachable,
                id: c.id.clone(),
                short_id: c.short_id.clone(),
                title: c.title.clone(),
                stage: overlay.and_then(|o| o.stage).unwrap_or_default(),
                stage_at: overlay.and_then(|o| o.stage_at.clone()),
                stage_note: overlay.and_then(|o| o.stage_note.clone()),
                kind: kind.to_string(),
                status: win
                    .and_then(|(w, _)| w.status.clone())
                    .or_else(|| c.status.clone()),
                attention: win.map_or(AttentionTier::Idle as u8, |(w, _)| w.attention),
                attention_rank: win.and_then(|(w, _)| w.attention_rank),
                unseen: win.is_some_and(|(w, _)| w.unseen),
                state_secs: win.and_then(|(w, _)| w.state_secs),
                last_activity: c.last_activity.clone(),
                cache: c.cache,
                placement: c.placement.clone(),
                cwd: c.cwd.clone(),
                project_key: c.project_key.clone(),
                parent: c.parent.clone(),
                emoji: c.emoji.clone(),
                auth_profile: c.auth_profile.clone(),
                note: c.note.clone(),
                frozen_note: c.frozen_note.clone(),
                asleep: c.asleep.clone(),
                // Another machine's mode is in ITS overlay, not on the wire; a local
                // closed copy of the same id must not lend it an old one.
                mode: overlay.filter(|_| c.host.is_none()).and_then(|o| o.mode),
                mode_untold: overlay
                    .filter(|_| c.host.is_none())
                    .and_then(crate::common::reports::mode_untold),
            })
        })
        .collect();
    cards.sort_by(|a, b| {
        (a.kind == "frozen")
            .cmp(&(b.kind == "frozen"))
            .then_with(|| match (a.attention_rank, b.attention_rank) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then_with(|| b.last_activity.cmp(&a.last_activity))
            .then_with(|| a.id.cmp(&b.id))
    });
    cards
}

/// Project the registry's LIVE conversations into the session-grouped
/// [`SessionView`] shape the Active view consumes (`/api/active`), plus every
/// live tmux session as a bare/startable entry. The conversation-model
/// replacement for the old session gather: each window carries a stable
/// conversation id and the registry's robust window→conversation resolution +
/// enriched status (so shared-cwd multi-Claude sessions report correct per-window
/// status, which the hook-only path could not). CPU/mem/ports come from the
/// registry sample; `sys` (kept alive by the caller for CPU deltas) is used only
/// to build the per-process breakdown for the info modal.
pub(crate) fn gather_active_views(reg: &ConversationRegistry, sys: &System) -> Vec<SessionView> {
    let other_client_sessions = get_other_client_sessions();
    let skipped_sessions = load_skipped_sessions();
    let auto_approve_sessions = crate::common::persistence::load_auto_approve_sessions();
    let session_todos = load_session_todos();

    // Group live conversations by the tmux session running them.
    let mut convs_by_session: HashMap<String, Vec<&Conversation>> = HashMap::new();
    for c in reg.conversations.values() {
        if !c.lifecycle.is_actionable_here() {
            continue;
        }
        if let Some(p) = &c.placement {
            convs_by_session
                .entry(p.session_name.clone())
                .or_default()
                .push(c);
        }
    }

    let mut results = Vec::new();
    for session in &reg.tmux_sessions {
        let is_auto_approve = auto_approve_sessions.contains(&session.name);

        let mut session_convs = convs_by_session.remove(&session.name).unwrap_or_default();
        session_convs.sort_by(|a, b| window_index_of(a).cmp(window_index_of(b)));

        let windows: Vec<WindowView> = session_convs
            .iter()
            .map(|c| conv_to_window_view(c, is_auto_approve))
            .collect();

        let cpu = windows.iter().map(|w| w.cpu).sum();
        let mem_kb = windows.iter().map(|w| w.mem_kb).sum();
        let mut ports: Vec<u16> = windows
            .iter()
            .flat_map(|w| w.ports.iter().copied())
            .collect();
        ports.sort_unstable();
        ports.dedup();
        let last_activity = windows.iter().filter_map(|w| w.last_activity.clone()).max();
        let status = aggregate_status(&windows);

        let session_cwd = session
            .windows
            .first()
            .and_then(|w| w.panes.first())
            .map(|p| p.cwd.clone());

        // Bare session with no Claude: expose the pane only when `claude -c` failed
        // with "No conversation found to continue" (safe to offer a fresh start).
        let mut pane = windows.first().and_then(|w| w.pane.clone());
        let mut claude_continue_failed = false;
        if pane.is_none() {
            if let Some((s, w, p)) = session.windows.first().and_then(|win| {
                win.panes
                    .first()
                    .map(|p| (session.name.clone(), win.index.clone(), p.index.clone()))
            }) {
                if crate::common::tmux::capture_pane(&s, &w, &p)
                    .is_some_and(|t| t.contains("No conversation found to continue"))
                {
                    claude_continue_failed = true;
                    pane = Some((s, w, p));
                }
            }
        }

        // Per-process breakdown (info modal), from this session's Claude pids.
        let mut processes: Vec<ProcessView> = session_convs
            .iter()
            .flat_map(|c| c.pids.iter().copied())
            .filter_map(|pid| {
                get_process_info(sys, pid).map(|info| ProcessView {
                    pid: info.pid,
                    name: info.name,
                    cpu_percent: info.cpu_percent,
                    memory_kb: info.memory_kb,
                    command: info.command,
                })
            })
            .collect();
        processes.sort_by(|a, b| {
            b.cpu_percent
                .partial_cmp(&a.cpu_percent)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        results.push(SessionView {
            name: session.name.clone(),
            status,
            cpu,
            mem_kb,
            ports,
            processes,
            cwd: session_cwd,
            last_activity,
            attached: other_client_sessions.contains(&session.name),
            pane,
            claude_continue_failed,
            skipped: skipped_sessions.contains(&session.name),
            todo_count: session_todos
                .get(&session.name)
                .map(|t| t.len() as u32)
                .unwrap_or(0),
            messages: Vec::new(),
            host: None,
            unreachable: false,
            finished: None,
            windows,
        });
    }

    // What is left was claimed by no local tmux session. The remote rows among it are
    // sessions on other machines; they get views of their own.
    let remote: Vec<&Conversation> = convs_by_session
        .into_values()
        .flatten()
        .filter(|c| c.is_remote())
        .collect();
    results.extend(remote_session_views(&remote, &skipped_sessions));
    results
}

/// What a freeze that names window `window_index` of `session`, and conversation `id`, is
/// to act on, as this machine lists it. An error says why it must not go ahead.
///
/// Whoever asks may be looking at an old list (another machine is a poll behind; a phone
/// page can be older). tmux reuses an index as soon as it is free, and freezing KILLS the
/// window. So the window at that index must be known to hold exactly that conversation:
/// another one there, a window with none (Claude exited and it is back at a shell), no such
/// window, or a list that is not there yet are all refused. A request with no id means
/// whatever conversation the window holds.
///
/// The directory is the listed one, never the request's: a thaw starts a Claude there.
pub(crate) fn freeze_target(
    active: &[SessionView],
    session: &str,
    window_index: &str,
    id: Option<&str>,
) -> Result<FreezeTarget, String> {
    let id = id.filter(|i| !i.is_empty());
    let local = || {
        active
            .iter()
            .filter(|s| s.host.is_none())
            .flat_map(|s| s.windows.iter().map(move |w| (s, w)))
    };
    let at_index = || local().filter(|(s, w)| s.name == session && w.window_index == window_index);
    let holds = |w: &WindowView| {
        let held = w.session_id.as_deref();
        held.is_some_and(|h| id.is_none_or(|i| i == h))
    };
    if let Some((_, w)) = at_index().find(|(_, w)| holds(w)) {
        return Ok(FreezeTarget {
            session_name: session.to_string(),
            window_index: window_index.to_string(),
            window_name: w.window_name.clone(),
            pane_id: Some(w.pane_id.clone()).filter(|p| !p.is_empty()),
            cwd: w.cwd.clone().ok_or_else(|| {
                format!(
                    "hive does not know the directory of window {window_index} of \
                     '{session}': nothing was frozen"
                )
            })?,
            claude_session_id: w.session_id.clone(),
            host: None,
        });
    }
    let Some(id) = id else {
        return Err(format!(
            "window {window_index} of '{session}' holds no conversation that hive knows: \
             nothing was frozen"
        ));
    };
    let short: String = id.chars().take(8).collect();
    let elsewhere = local().find(|(_, w)| w.session_id.as_deref() == Some(id));
    Err(match (at_index().next(), elsewhere) {
        (_, Some((s, w))) => format!(
            "{short} is now in window {} of '{}', not window {window_index} of \
             '{session}': nothing was frozen",
            w.window_index, s.name
        ),
        (Some(_), None) => format!(
            "window {window_index} of '{session}' now holds another conversation, not \
             {short}: nothing was frozen"
        ),
        (None, None) => format!(
            "window {window_index} of '{session}' no longer holds {short}: nothing was frozen"
        ),
    })
}

/// What another machine listing this one should see (`GET /api/registry`): this machine's
/// OWN conversations — running and frozen always, closed ones while their last activity is
/// within `closed_days` — as the registry's own rows.
///
/// Never a remote row: a machine does not pass on what another one told it. Two machines
/// that list each other would otherwise hand the same row back and forth.
pub(crate) fn local_registry_json(
    reg: &ConversationRegistry,
    closed_days: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let recent = |c: &Conversation| {
        c.last_activity
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .is_some_and(|t| (now - t.with_timezone(&chrono::Utc)).num_days() <= closed_days)
    };
    let mut mine: Vec<&Conversation> = reg
        .conversations
        .values()
        .filter(|c| !c.is_remote())
        .filter(|c| c.lifecycle.is_actionable_here() || c.is_frozen() || recent(c))
        .collect();
    mine.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    serde_json::to_string(&mine).unwrap_or_else(|_| "[]".to_string())
}

/// One [`SessionView`] per session on another machine. Its name is the placement's, which
/// for a remote row is already `"<session> @<host>"` (`merge_remote`), so every lookup by
/// name stays apart from a local session called the same. No local tmux session is behind
/// it: no processes, no todos, no attach flag. Skip is the exception — it is this machine's
/// own preference, kept under the listed name like for any session.
fn remote_session_views(
    convs: &[&Conversation],
    skipped: &std::collections::HashSet<String>,
) -> Vec<SessionView> {
    let mut by_session: std::collections::BTreeMap<(String, String), Vec<&Conversation>> =
        Default::default();
    for c in convs {
        if let (Some(host), Some(p)) = (&c.host, &c.placement) {
            by_session
                .entry((host.clone(), p.session_name.clone()))
                .or_default()
                .push(c);
        }
    }
    by_session
        .into_iter()
        .map(|((host, name), mut cs)| {
            cs.sort_by(|a, b| window_index_of(a).cmp(window_index_of(b)));
            let windows: Vec<WindowView> =
                cs.iter().map(|c| conv_to_window_view(c, false)).collect();
            let mut ports: Vec<u16> = windows.iter().flat_map(|w| w.ports.clone()).collect();
            ports.sort_unstable();
            ports.dedup();
            SessionView {
                skipped: skipped.contains(&name),
                name,
                status: aggregate_status(&windows),
                cpu: windows.iter().map(|w| w.cpu).sum(),
                mem_kb: windows.iter().map(|w| w.mem_kb).sum(),
                ports,
                processes: Vec::new(),
                cwd: None,
                last_activity: windows.iter().filter_map(|w| w.last_activity.clone()).max(),
                attached: false,
                pane: windows.first().and_then(|w| w.pane.clone()),
                claude_continue_failed: false,
                todo_count: 0,
                messages: Vec::new(),
                unreachable: cs.iter().any(|c| c.host_unreachable),
                host: Some(host),
                finished: None,
                windows,
            }
        })
        .collect()
}

/// A live conversation's tmux window index (for ordering windows within a session).
fn window_index_of(c: &Conversation) -> &str {
    c.placement
        .as_ref()
        .map(|p| p.window_index.as_str())
        .unwrap_or("")
}

/// Build one [`WindowView`] from a live conversation: its placement + the
/// registry-resolved status/resources, with auto-approve masking applied.
fn conv_to_window_view(c: &Conversation, is_auto_approve: bool) -> WindowView {
    let (session, window_index, window_name, pane_id) = match &c.placement {
        Some(p) => (
            p.session_name.clone(),
            p.window_index.clone(),
            p.window_name.clone(),
            p.pane_id.clone().unwrap_or_default(),
        ),
        None => (String::new(), String::new(), String::new(), String::new()),
    };
    let status = mask_auto_approve(c.status.as_ref().map(|s| s.status.clone()), is_auto_approve);
    WindowView {
        host: c.host.clone(),
        title: c.title.clone().filter(|t| !t.is_empty()),
        pane_id: pane_id.clone(),
        window_index: window_index.clone(),
        window_name,
        session_id: Some(c.id.as_str().to_string()),
        status,
        cpu: c.cpu,
        mem_kb: c.mem_kb,
        ports: c.ports.clone(),
        cwd: (!c.cwd.is_empty()).then(|| c.cwd.clone()),
        last_activity: c.last_activity.clone(),
        cache: c.cache,
        // For a remote window these are the LISTED names (`"<session> @<host>"`,
        // `"<pane>@<host>"`): nothing local resolves them, and the dashboard's gate sends
        // what is addressed to them to the machine that runs it.
        pane: Some((session, window_index, pane_id)),
        // Filled by `annotate_attention`, which owns the I/O and the clock. Keeping
        // this function pure is what lets the view-building tests run without a git
        // repo or a wall clock.
        attention: AttentionTier::Idle as u8,
        unreviewed_work: false,
        state_secs: None,
        attention_rank: None,
        recent_rank: None,
        recent_day: 0,
        recent_group: None,
        unseen: false,
        marks: None,
        asleep: c.asleep.clone(),
        hideable: false,
        finished: None,
        handed_in: false,
        kept_awake: None,
        active_why: Vec::new(),
        timers: Vec::new(),
        status_since_ms: c.status_since_ms,
    }
}

/// Fill each local window's [`ConvMarks`](crate::common::reports::ConvMarks): mode,
/// parent and depth, and the message mark. One overlay read for the whole list, plus
/// a look at each live conversation's inbox files (absent for most: one failed open).
pub(crate) fn annotate_marks(views: &mut [SessionView]) {
    let sidecar = crate::common::registry::ConversationSidecar::load();
    for w in views.iter_mut().flat_map(|s| s.windows.iter_mut()) {
        if w.host.is_some() {
            continue;
        }
        if let Some(id) = &w.session_id {
            w.marks = crate::common::reports::conv_marks(id, &sidecar);
        }
    }
}

// ── Attention ordering ──────────────────────────────────────────────────────
//
// The sidebar can rank conversations by how much they want a human. The ranking
// is computed here, on the wire, rather than in `web.html`: the frontend has no
// test harness, and a second copy of "is this blocked" would drift from
// `SessionStatus::blocks_human`.

/// How badly a conversation wants a human, worst first.
///
/// The ordering is by **what you could do about it**, not by how busy the machine
/// is. `Working` is last because it is the one tier that needs nothing from you:
/// an agent mid-turn will keep going whether or not you look at it, whereas an idle
/// conversation is a window you can pick up right now. Ranking busy above idle
/// sorted the panel by the machine's activity, which is the opposite of the
/// question it exists to answer.
///
/// The discriminants go on the wire as `WindowView.attention`, so `SB_TIERS` in
/// `web.html` must be reordered with this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum AttentionTier {
    /// A decision is pending; nothing moves until someone answers.
    Blocked = 0,
    /// Idle, with work in its tree that nobody has looked at.
    ReadyForReview = 1,
    /// Idle with nothing pending and nothing produced — free to pick up.
    Idle = 2,
    /// Busy. Nothing to do but let it run.
    Working = 3,
}

/// Pure tier assignment.
///
/// `unreviewed` is only consulted for an idle window — a conversation that is still
/// working has not handed anything over, however dirty its tree looks.
pub(crate) fn tier_for(status: Option<&SessionStatus>, unreviewed: bool) -> AttentionTier {
    match status {
        Some(s) if s.blocks_human() => AttentionTier::Blocked,
        Some(SessionStatus::Working)
        | Some(SessionStatus::RunningWorkflow { .. })
        | Some(SessionStatus::Unknown) => AttentionTier::Working,
        // `Waiting`, or no status at all (no Claude resolved for the window yet).
        _ if unreviewed => AttentionTier::ReadyForReview,
        _ => AttentionTier::Idle,
    }
}

/// A stable discriminant for "the same kind of wait".
///
/// Payloads are excluded on purpose: a `NeedsPermission` whose tool name changes is
/// still one unbroken wait, and resetting its timer would keep it looking fresh
/// forever.
fn status_kind(s: Option<&SessionStatus>) -> u8 {
    match s {
        None => 0,
        Some(SessionStatus::Waiting) => 1,
        Some(SessionStatus::Working) => 2,
        Some(SessionStatus::Unknown) => 3,
        Some(SessionStatus::RunningWorkflow { .. }) => 4,
        Some(SessionStatus::NeedsPermission { .. }) => 5,
        Some(SessionStatus::EditApproval { .. }) => 6,
        Some(SessionStatus::PlanReview) => 7,
        Some(SessionStatus::QuestionAsked) => 8,
        Some(SessionStatus::NeedsInput { .. }) => 9,
    }
}

/// How long each conversation has held its current status.
///
/// Nothing in hive records status transitions — `last_activity` is when the
/// conversation was last USED (the transcript's last real entry), not when its status
/// changed. So the web data thread watches for changes itself. In memory only: this is a sort key, not a fact worth persisting.
#[derive(Default)]
pub(crate) struct StateAges {
    seen: HashMap<String, (u8, Instant)>,
}

impl StateAges {
    /// Record `id` as being in `kind` at `now`; return how long it has held it.
    ///
    /// `None` on the first sighting — it may have been in that status for hours
    /// before hive started watching, and claiming 0 would be a lie. A transition
    /// observed while running returns `Some(0)` and climbs from there, which is the
    /// real thing.
    ///
    /// `seed` is how long *Claude* says it has held its status (from its own
    /// `statusUpdatedAt`). It only matters on a first sighting, where it replaces
    /// the `None`: that is what makes a conversation already working when the
    /// server started read as "working 40m" instead of nothing.
    pub(crate) fn observe(
        &mut self,
        id: &str,
        kind: u8,
        now: Instant,
        seed: Option<u32>,
    ) -> Option<u32> {
        match self.seen.get_mut(id) {
            Some((prev, since)) if *prev == kind => {
                Some(now.saturating_duration_since(*since).as_secs() as u32)
            }
            Some(entry) => {
                *entry = (kind, now);
                Some(0)
            }
            None => {
                let since =
                    seed.and_then(|s| now.checked_sub(std::time::Duration::from_secs(s.into())));
                self.seen
                    .insert(id.to_string(), (kind, since.unwrap_or(now)));
                since.map(|_| seed.unwrap_or(0))
            }
        }
    }

    /// Drop conversations that are no longer live, so the map can't grow forever.
    pub(crate) fn gc(&mut self, live: &HashSet<String>) {
        self.seen.retain(|id, _| live.contains(id));
    }
}

/// Fill in `attention` / `unreviewed_work` / `state_secs` across a gathered view.
///
/// `unreviewed` is injected so this is testable without a git repo, and so the
/// call-count contract below can be asserted rather than merely commented.
///
/// **It is only called for idle windows.** That is what keeps the cost sane: the
/// git probe is ~0.045s per working tree, and probing all 13 live trees every tick
/// would be 0.59s of the 1s budget. A busy or blocked window's tree is irrelevant
/// to its tier, so it is never asked about.
pub(crate) fn annotate_attention(
    views: &mut [SessionView],
    ages: &mut StateAges,
    unreviewed: &mut dyn FnMut(&str) -> bool,
    now: Instant,
) {
    // Wall clock, only to turn Claude's epoch `statusUpdatedAt` into a held-for
    // seed. A window without one (every test fixture) never reads it.
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut live: HashSet<String> = HashSet::new();
    for view in views.iter_mut() {
        // Skipped sessions are deliberately set aside; they are not switch targets
        // for the attention view any more than they are for `cycle-free`.
        if view.skipped {
            continue;
        }
        for w in view.windows.iter_mut() {
            let idle = matches!(w.status, None | Some(SessionStatus::Waiting));
            w.unreviewed_work = idle
                // Never probe a remote window: its cwd is a path on ANOTHER machine, and
                // the same path may well be a real, unrelated checkout on this one.
                && w.host.is_none()
                && w.cwd
                    .as_deref()
                    .is_some_and(|cwd| !cwd.is_empty() && unreviewed(cwd));
            w.attention = tier_for(w.status.as_ref(), w.unreviewed_work) as u8;
            if let Some(id) = &w.session_id {
                let seed = w
                    .status_since_ms
                    .and_then(|ms| u32::try_from((now_ms - ms) / 1000).ok());
                w.state_secs = ages.observe(id, status_kind(w.status.as_ref()), now, seed);
                live.insert(id.clone());
            }
        }
    }
    ages.gc(&live);
    rank_attention(views);
}

/// Which windows pinged and haven't been looked at since.
///
/// A "ping" is the moment the hook notifier fires for: a turn ending (working →
/// idle) or a conversation starting to wait on a decision. The notification itself
/// vanishes in seconds, so without this nothing says which window it was about —
/// the sidebar keeps the mark until a tmux client actually lands on the window.
///
/// In memory, like `StateAges`: after a server restart nothing is marked, which is
/// the right failure — a mark that can't be cleared is worse than a missing one.
#[derive(Default)]
pub(crate) struct UnseenPings {
    last: HashMap<String, Phase>,
    unseen: HashSet<String>,
}

/// The coarse state a ping is a transition between. Payload-free for the same
/// reason as `status_kind`: a permission prompt whose tool changes is not a new ping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Busy,
    Blocked,
    Idle,
    Other,
}

fn phase_of(s: Option<&SessionStatus>) -> Phase {
    match s {
        Some(s) if s.blocks_human() => Phase::Blocked,
        Some(SessionStatus::Working | SessionStatus::RunningWorkflow { .. }) => Phase::Busy,
        None | Some(SessionStatus::Waiting) => Phase::Idle,
        _ => Phase::Other,
    }
}

/// Mark / clear `unseen` on every live window. `focused` holds the
/// `(session, window_index)` each attached client is on right now.
///
/// A transition is only a ping when nobody is looking: finishing a turn in the
/// window you're typing in is not news. Going back to busy clears the mark too —
/// someone answered it, from here or from the phone.
///
/// Nor is the end of the turn in which a child reported (`handed_in`, which is read before):
/// that is its manager's news, and it was told.
pub(crate) fn mark_pings(
    views: &mut [SessionView],
    pings: &mut UnseenPings,
    focused: &HashSet<(String, String)>,
) {
    let mut live: HashSet<String> = HashSet::new();
    for view in views.iter_mut() {
        // (A remote window pings too: `focused` holds the ROW a client in an attach
        // window is on, so landing there clears the mark like for any window.)
        for w in view.windows.iter_mut() {
            let Some(id) = w.session_id.clone() else {
                continue;
            };
            let now = phase_of(w.status.as_ref());
            let was = pings.last.insert(id.clone(), now);
            let pinged = matches!(
                (was, now),
                (Some(Phase::Busy), Phase::Idle)
                    | (
                        Some(Phase::Busy | Phase::Idle | Phase::Other),
                        Phase::Blocked
                    )
            ) && !(w.handed_in && now == Phase::Idle);
            if now == Phase::Busy || focused.contains(&(view.name.clone(), w.window_index.clone()))
            {
                pings.unseen.remove(&id);
            } else if pinged {
                pings.unseen.insert(id.clone());
            }
            w.unseen = pings.unseen.contains(&id);
            live.insert(id);
        }
    }
    pings.last.retain(|id, _| live.contains(id));
    pings.unseen.retain(|id| live.contains(id));
}

/// A remote conversation that just started waiting on a decision.
#[derive(Debug, PartialEq)]
pub(crate) struct RemoteAlert {
    pub id: String,
    /// The listed session (`"<session> @<host>"`) — also the key a local session mute uses.
    pub session: String,
    pub text: String,
}

/// Spots remote conversations entering a blocked state, so THIS machine rings: the other
/// machine's own hook notifier can only notify its own screen, which nobody is at.
///
/// It rings for a conversation that needs a human, not for every finished turn. A first
/// sighting never rings (it may have been blocked for hours before anyone watched), one
/// that stays blocked rings once, and a silent machine's last-seen state never rings. In
/// memory, like `UnseenPings`.
#[derive(Default)]
pub(crate) struct RemoteNotifier {
    blocked: HashMap<String, bool>,
}

impl RemoteNotifier {
    pub(crate) fn observe(&mut self, views: &[SessionView]) -> Vec<RemoteAlert> {
        let mut alerts = Vec::new();
        let mut seen = HashSet::new();
        for v in views.iter().filter(|v| v.host.is_some() && !v.unreachable) {
            for w in &v.windows {
                let Some(id) = &w.session_id else { continue };
                let now = w.status.as_ref().is_some_and(SessionStatus::blocks_human);
                if self.blocked.insert(id.clone(), now) == Some(false) && now {
                    alerts.push(RemoteAlert {
                        id: id.clone(),
                        session: v.name.clone(),
                        text: match &w.status {
                            Some(SessionStatus::NeedsPermission { tool_name, .. }) => {
                                format!("needs permission: {tool_name}")
                            }
                            Some(SessionStatus::EditApproval { filename }) => {
                                format!("edit approval: {filename}")
                            }
                            Some(SessionStatus::PlanReview) => "plan ready".to_string(),
                            Some(SessionStatus::QuestionAsked) => "question asked".to_string(),
                            _ => "needs you".to_string(),
                        },
                    });
                }
                seen.insert(id.clone());
            }
        }
        // A silent machine's rows are skipped above, so they are forgotten here — and
        // their first state after it comes back is a first sighting again, not a ring.
        self.blocked.retain(|id, _| seen.contains(id));
        alerts
    }
}

/// Ring for `alert` unless a mute level silences it: global, session (under the listed
/// name), or project (the remote project's own key, `"hive @pc"`), with the conversation's
/// override winning over all three — the local hook's own rule.
pub(crate) fn deliver_remote_alert(alert: &RemoteAlert, reg: &ConversationRegistry) {
    use crate::common::persistence::{is_globally_muted, load_muted_projects, load_muted_sessions};
    let global = is_globally_muted();
    let session_muted = load_muted_sessions().contains(&alert.session);
    let project_muted = reg
        .conversations
        .get(&alert.id)
        .and_then(|c| c.parent.as_deref())
        .map(|p| p.split('/').next().unwrap_or(p).to_string())
        .is_some_and(|k| load_muted_projects().contains(&k));
    let overridden = (global || session_muted || project_muted)
        && crate::common::registry::ConversationSidecar::load().notify_override(&alert.id);
    if crate::cli::hook::should_notify(global, project_muted, session_muted, overridden) {
        let text = if overridden {
            format!("🔔 {}", alert.text)
        } else {
            alert.text.clone()
        };
        crate::daemon::notifier::notify_needs_attention(&alert.session, &text);
    }
}

/// The conversations whose home is another machine and that are NOT running there, as
/// extra rows for the set-aside list (`/api/frozen`): frozen there or closed there. A
/// click brings one back on its machine (`/api/thaw` by its id; the dashboard's gate turns
/// that into a resume for a closed one). A silent machine's are left out: nothing can be
/// asked of it.
pub(crate) fn elsewhere_rows(convs: &[ConversationView]) -> Vec<serde_json::Value> {
    convs
        .iter()
        .filter(|c| c.lifecycle != "live" && !c.archived && !c.unreachable)
        // Held by a foreman there: its machine would refuse too.
        .filter(|c| c.foreman.is_none())
        .filter_map(|c| {
            let host = c.host.as_deref()?;
            let what = c
                .title
                .clone()
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| c.short_id.clone());
            let state = if c.frozen {
                c.frozen_note
                    .clone()
                    .unwrap_or_else(|| format!("frozen on {host}"))
            } else {
                format!("closed on {host}")
            };
            Some(serde_json::json!({
                "key": c.id,
                // The remote project's own group, so it sits apart from local ones.
                "session_name": c.parent.clone().unwrap_or_else(|| format!("@{host}")),
                "window_label": what,
                "note": format!("{what} · {state}"),
                "relative": c
                    .last_activity
                    .as_deref()
                    .map(crate::common::frozen::relative_time)
                    .unwrap_or_default(),
                "cache": c.cache,
                "host": host,
            }))
        })
        .collect()
}

/// Assign each rankable window its position in the attention order.
///
/// Done here, over every session at once, because the order is **global** — that is
/// the whole point of the attention view, and `SessionView` only ever sees one
/// session's windows.
fn rank_attention(views: &mut [SessionView]) {
    let mut keys: Vec<(AttentionKey, usize, usize)> = Vec::new();
    for (vi, view) in views.iter().enumerate() {
        // A machine that is not answering shows its last state. That is worth listing,
        // not worth a place in the queue: a "blocked" from three days ago would sit first.
        if view.skipped || view.unreachable {
            continue;
        }
        for (wi, w) in view.windows.iter().enumerate() {
            keys.push((attention_key(&view.name, w), vi, wi));
        }
    }
    keys.sort_by(|a, b| a.0.cmp(&b.0));
    for (rank, (_, vi, wi)) in keys.into_iter().enumerate() {
        views[vi].windows[wi].attention_rank = Some(rank as u32);
    }
}

/// Why `w` goes on without a person though no turn runs in it, the most concrete first; empty when
/// it doesn't. `busy_children`: how many conversations that it spawned work. One that waits for an
/// answer doesn't go on, whatever else it has running.
fn waits_for_work(w: &WindowView, busy_children: usize) -> Vec<String> {
    use crate::common::reports::WaitMode;
    if w.status.as_ref().is_some_and(|s| s.blocks_human()) {
        return Vec::new();
    }
    let children = match busy_children {
        0 => None,
        1 => Some("1 child working".to_string()),
        n => Some(format!("{n} children working")),
    };
    let wait = w.marks.as_ref().and_then(|m| m.waiting).map(|m| match m {
        WaitMode::Any | WaitMode::All => "waiting for a report".to_string(),
        WaitMode::Reply => "waiting for a reply".to_string(),
    });
    let mut why: Vec<String> = children.into_iter().chain(wait).collect();
    why.extend(w.timers.iter().cloned());
    why
}

/// Give each window its place in the Recent view (`recent_rank`) and its heading there
/// (`recent_group`): what is active first, then the last used first. One that is active without
/// working also gets the reason (`active_why`). One order for the sidebar and the phone page. Runs
/// after `annotate_marks` and after `timers` is set, which it reads.
///
/// Active is what works, or waits for something that is not a person ([`waits_for_work`]). Those
/// are told apart by session and window alone: the `last_activity` of one that works moves with
/// every tool call, and rows that trade places all the time can't be clicked. A machine that is not
/// answering shows a state that may be over, so its rows go by their time. Unlike in the attention
/// order they are listed: when a conversation was last used stays true.
pub(crate) fn rank_recent<Tz: chrono::TimeZone>(
    views: &mut [SessionView],
    now: &chrono::DateTime<Tz>,
) {
    let works = |w: &WindowView| tier_for(w.status.as_ref(), false) == AttentionTier::Working;
    let mut busy_children: HashMap<String, usize> = HashMap::new();
    for parent in views
        .iter()
        .filter(|v| !v.unreachable)
        .flat_map(|v| v.windows.iter().filter(|w| works(w)))
        .filter_map(|w| w.marks.as_ref()?.reports_to.clone())
    {
        *busy_children.entry(parent).or_default() += 1;
    }
    let today = now.date_naive();
    let mut keys = Vec::new();
    for (vi, view) in views.iter_mut().enumerate() {
        if view.skipped {
            continue;
        }
        for (wi, w) in view.windows.iter_mut().enumerate() {
            let id = w.session_id.as_deref();
            let busy = id.and_then(|id| busy_children.get(id)).copied();
            let works = works(w);
            if !view.unreachable && !works {
                w.active_why = waits_for_work(w, busy.unwrap_or(0));
            }
            let active = !view.unreachable && (works || !w.active_why.is_empty());
            let used = w
                .last_activity
                .as_deref()
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok());
            // `group`: by `RECENT_GROUPS`.
            let (day, group, at) = match used {
                _ if active => (0, 0, i64::MAX),
                None => (3, 4, i64::MIN),
                Some(t) => {
                    let date = t.with_timezone(&now.timezone()).date_naive();
                    let day = match (today - date).num_days() {
                        ..=0 => 0,
                        1 => 1,
                        2..=6 => 2,
                        _ => 3,
                    };
                    // By the time that passed, so midnight changes nothing for these.
                    let ago = now.clone().signed_duration_since(t);
                    let group = match day {
                        _ if ago < chrono::TimeDelta::hours(1) => 1,
                        _ if ago < chrono::TimeDelta::hours(24) => 2,
                        ..=2 => 3,
                        _ => 4,
                    };
                    (day, group, t.timestamp_millis())
                }
            };
            // Session and window make the order total, as in `attention_key`.
            let key = (
                group,
                std::cmp::Reverse(at),
                view.name.clone(),
                w.window_index.clone(),
            );
            keys.push((key, vi, wi));
            (w.recent_day, w.recent_group) = (day, Some(group));
        }
    }
    keys.sort();
    for (rank, (_, vi, wi)) in keys.into_iter().enumerate() {
        views[vi].windows[wi].recent_rank = Some(rank as u32);
    }
}

/// Mark what "hide sleeping" may leave out: it sleeps, and nothing about it wants a person, that
/// is no ping nobody looked at and no message still open. Runs after `annotate_marks` and
/// `mark_pings`, which it reads. The window on a person's screen is each client's own to keep.
///
/// Another machine's row is never marked: its messages are not on the wire, so whether it owes
/// someone a reply can't be told from here.
pub(crate) fn mark_hideable(views: &mut [SessionView]) {
    for w in views.iter_mut().flat_map(|s| s.windows.iter_mut()) {
        w.hideable = w.asleep.is_some()
            && w.status.is_none()
            && w.host.is_none()
            && !w.unseen
            && !w.marks.as_ref().is_some_and(|m| m.has_open_messages());
    }
}

/// Note which rows are children that reported, with nothing since. Runs after `annotate_marks`,
/// which says who is a child, and before `mark_pings`. `turns` is kept between refreshes.
pub(crate) fn annotate_handed_in(
    views: &mut [SessionView],
    turns: &mut crate::common::finished::Turns,
) {
    let sidecar = crate::common::registry::ConversationSidecar::load();
    let mut asked = HashSet::new();
    for w in views.iter_mut().flat_map(|s| s.windows.iter_mut()) {
        let child = w.marks.as_ref().is_some_and(|m| m.reports_to.is_some());
        // While it works its transcript grows, and it is no candidate for anything.
        let works = phase_of(w.status.as_ref()) == Phase::Busy;
        let Some(id) = w.session_id.as_ref().filter(|_| child && w.host.is_none()) else {
            continue;
        };
        asked.insert(id.clone());
        let o = sidecar.conversations.get(id);
        w.handed_in = !works && o.is_some_and(|o| crate::common::finished::handed_in(id, o, turns));
    }
    turns.keep(&asked);
}

/// Mark the finished children, which the lists fold away: one that handed in its work, sleeps,
/// and wants nothing of a person (as in [`mark_hideable`]). Not one that waits for something, or
/// that started a listed conversation which is not finished itself. Together with
/// [`mark_finished_sessions`], for those whose Claude ended, this decides it for every list.
/// Runs after `annotate_handed_in` and `mark_hideable`.
///
/// What a manager's marks count as its children no longer has the finished ones in it.
pub(crate) fn mark_finished(views: &mut [SessionView], reg: &ConversationRegistry) {
    let waits = |w: &WindowView| w.marks.as_ref().is_some_and(|m| m.waiting.is_some());
    let over = |w: &WindowView| w.hideable && w.handed_in && !waits(w);
    let parent_of = |w: &WindowView| w.marks.as_ref().and_then(|m| m.reports_to.clone());
    let all = || views.iter().flat_map(|s| &s.windows);
    let mut done: HashSet<String> = all()
        .filter(|w| over(w))
        .filter_map(|w| w.session_id.clone())
        .collect();
    // Its child is still at it: its report comes here, and the tree keeps its shape.
    loop {
        let busy: HashSet<String> = all()
            .filter(|w| w.session_id.as_ref().is_some_and(|id| !done.contains(id)))
            .filter_map(&parent_of)
            .filter(|p| done.contains(p))
            .collect();
        if busy.is_empty() {
            break;
        }
        done.retain(|id| !busy.contains(id));
    }
    let mut finished_of: HashMap<String, u32> = HashMap::new();
    for w in views.iter_mut().flat_map(|s| s.windows.iter_mut()) {
        let id = w.session_id.as_ref().filter(|id| done.contains(*id));
        w.finished = id.and_then(|id| Some(fold_of(parent_of(w)?, id, reg)));
        if let Some(f) = &w.finished {
            *finished_of.entry(f.manager.clone()).or_default() += 1;
        }
    }
    for w in views.iter_mut().flat_map(|s| s.windows.iter_mut()) {
        let n = w.session_id.as_ref().and_then(|id| finished_of.get(id));
        if let (Some(m), Some(n)) = (w.marks.as_mut(), n) {
            m.children = m.children.saturating_sub(*n);
        }
    }
}

/// Where the fold with `child` of `manager` goes: in the child's own project, when that of the
/// manager is not known.
fn fold_of(
    manager: String,
    child: &str,
    reg: &ConversationRegistry,
) -> crate::common::finished::Finished {
    let of = |id: &str| reg.conversations.get(id).filter(|c| c.parent.is_some());
    let project = of(&manager).or_else(|| of(child)).and_then(|c| {
        let key = c.parent.as_deref()?.split('/').next()?;
        // As the lists name a project there.
        Some(match &c.host {
            Some(host) => format!("{key} @{host}"),
            None => key.to_string(),
        })
    });
    crate::common::finished::Finished { manager, project }
}

/// Mark the sessions without a Claude that are the worktree of a finished child: it ended, and
/// its window still stands. Only where that child was the last conversation there, and only
/// while nothing is open with it.
pub(crate) fn mark_finished_sessions(
    views: &mut [SessionView],
    reg: &ConversationRegistry,
    turns: &mut crate::common::finished::Turns,
) {
    let empty = |v: &SessionView| v.windows.is_empty() && v.host.is_none() && !v.skipped;
    let mut asked = HashSet::new();
    if !views.iter().any(empty) {
        return turns.keep(&asked);
    }
    let sidecar = crate::common::registry::ConversationSidecar::load();
    let worktrees = crate::common::worktree::WorktreeState::load();
    for v in views.iter_mut().filter(|v| empty(v)) {
        let wt = worktrees.worktrees.iter();
        let Some((key, _)) = wt.into_iter().find(|(_, e)| e.session_name == v.name) else {
            continue;
        };
        let there = reg
            .conversations
            .values()
            .filter(|c| !c.is_remote() && c.parent.as_ref() == Some(key));
        let last = there.max_by(|a, b| a.last_activity.cmp(&b.last_activity));
        // One that is set aside, or runs in another window, has a row of its own.
        let Some(c) = last.filter(|c| c.placement.is_none() && !c.is_frozen()) else {
            continue;
        };
        let id = c.id.as_str();
        let Some(o) = sidecar.conversations.get(id) else {
            continue;
        };
        let open =
            crate::common::reports::conv_marks(id, &sidecar).is_some_and(|m| m.has_open_messages());
        asked.insert(id.to_string());
        if o.shared_checkout || open || !crate::common::finished::handed_in(id, o, turns) {
            continue;
        }
        v.finished = o.reports_to.clone().map(|m| fold_of(m, id, reg));
    }
    turns.keep(&asked);
}

/// The total order behind both the sidebar's attention view and `cycle-free`.
///
/// Every component is load-bearing:
///
/// - **tier** first — see [`AttentionTier`].
/// - **within a tier**, *oldest first*, in every tier: a two-hour wait outranks a
///   ten-second one, a long-running job is likelier wedged, and the conversation
///   that finished an hour ago has waited on you longest. Blocked and working
///   measure it by `state_secs` (absent for a conversation hive hasn't watched
///   change — it sorts last rather than as zero); ready and idle by
///   `last_activity`, which for an idle window IS when it went idle.
/// - **session then window** last, so the order is TOTAL. A merely "mostly sorted"
///   comparator reshuffles ties between 1.5s polls, and a row that moves under the
///   pointer is a row you mis-click.
type AttentionKey = (u8, std::cmp::Reverse<i64>, String, String);

fn attention_key(session: &str, w: &crate::serve::web_types::WindowView) -> AttentionKey {
    let busyish =
        w.attention == AttentionTier::Blocked as u8 || w.attention == AttentionTier::Working as u8;
    // One numeric axis for both measures, so the key type stays uniform: held-time
    // for blocked/working, age of the last activity for ready/idle (negated, so an
    // older timestamp is bigger). Both are "bigger sorts first", hence the single
    // `Reverse`. A missing value becomes the smallest, i.e. last.
    let axis: i64 = if busyish {
        w.state_secs.map(i64::from).unwrap_or(-1)
    } else {
        w.last_activity
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| -t.timestamp())
            .unwrap_or(i64::MIN)
    };
    (
        w.attention,
        std::cmp::Reverse(axis),
        session.to_string(),
        w.window_index.clone(),
    )
}

fn build_conversation_view(c: &Conversation, projects: &ProjectRegistry) -> ConversationView {
    let short_id = if c.id.as_str().contains('#') {
        "—".to_string()
    } else {
        c.id.as_str().chars().take(8).collect()
    };
    // parent is "project" or "project/branch"; the project part drives emoji/grouping.
    // A remote row's parent reads `"<project> @<host>[/<branch>]"`, which is no project
    // here: `project_key` stays `None`, so nothing project-level on this machine (mute,
    // new conversation, artifacts) is offered for it. Only the emoji is borrowed, from the
    // project of the same name when this machine has one.
    let parent_project = c
        .parent
        .as_deref()
        .map(|p| p.split('/').next().unwrap_or(p));
    let project_key = parent_project
        .filter(|pk| projects.projects.contains_key(*pk))
        .map(str::to_string);
    let emoji = parent_project
        .map(|pk| match &c.host {
            Some(h) => crate::common::registry::bare_session_name(pk, h),
            None => pk,
        })
        .and_then(|pk| projects.projects.get(pk))
        .map(|cfg| cfg.emoji.clone())
        .unwrap_or_default();
    // Auth profile = the `.claude-<name>` suffix of the config dir; None = default.
    let auth_profile = c.auth_profile().map(str::to_string);
    let (frozen, frozen_note) = match &c.frozen {
        Some(f) => (true, Some(f.note.clone()).filter(|s| !s.is_empty())),
        None => (false, None),
    };
    let placement = c.placement.as_ref().map(|p| PlacementView {
        session_name: p.session_name.clone(),
        window_index: p.window_index.clone(),
        window_name: p.window_name.clone(),
        pane_id: p.pane_id.clone(),
    });
    ConversationView {
        id: c.id.as_str().to_string(),
        host: c.host.clone(),
        foreman: c.foreman.clone(),
        unreachable: c.host_unreachable,
        short_id,
        title: c.title.clone(),
        cwd: (!c.cwd.is_empty()).then(|| c.cwd.clone()),
        lifecycle: if c.lifecycle.is_actionable_here() {
            "live"
        } else {
            "closed"
        }
        .to_string(),
        status: c.status.as_ref().map(|s| s.status.clone()),
        last_activity: c.last_activity.clone(),
        cache: c.cache,
        placement,
        parent: c.parent.clone(),
        project_key,
        emoji,
        asleep: c.asleep.clone(),
        frozen,
        frozen_note,
        note: c.note.clone(),
        pinned: c.pinned,
        archived: c.archived,
        auth_profile,
        cpu: c.cpu,
        mem_kb: c.mem_kb,
        ports: c.ports.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn win(id: &str, status: Option<SessionStatus>, cwd: &str) -> WindowView {
        WindowView {
            host: None,
            title: None,
            pane_id: "%1".into(),
            window_index: "1".into(),
            window_name: "w".into(),
            session_id: Some(id.into()),
            status,
            cpu: 0.0,
            mem_kb: 0,
            ports: vec![],
            cwd: (!cwd.is_empty()).then(|| cwd.to_string()),
            last_activity: None,
            pane: None,
            attention: AttentionTier::Idle as u8,
            unreviewed_work: false,
            state_secs: None,
            attention_rank: None,
            recent_rank: None,
            recent_day: 0,
            recent_group: None,
            unseen: false,
            asleep: None,
            hideable: false,
            finished: None,
            handed_in: false,
            kept_awake: None,
            active_why: Vec::new(),
            timers: Vec::new(),
            marks: None,
            status_since_ms: None,
            cache: None,
        }
    }

    fn session(name: &str, skipped: bool, windows: Vec<WindowView>) -> SessionView {
        SessionView {
            host: None,
            unreachable: false,
            name: name.into(),
            status: None,
            cpu: 0.0,
            mem_kb: 0,
            ports: vec![],
            processes: vec![],
            cwd: None,
            last_activity: None,
            attached: false,
            pane: None,
            claude_continue_failed: false,
            skipped,
            todo_count: 0,
            messages: vec![],
            finished: None,
            windows,
        }
    }

    fn conv(id: &str, lifecycle: &str, frozen: bool) -> ConversationView {
        ConversationView {
            host: None,
            foreman: None,
            unreachable: false,
            id: id.into(),
            short_id: id.chars().take(8).collect(),
            title: None,
            cwd: None,
            lifecycle: lifecycle.into(),
            status: None,
            last_activity: None,
            cache: None,
            placement: None,
            parent: None,
            project_key: None,
            emoji: String::new(),
            asleep: None,
            frozen,
            frozen_note: None,
            note: String::new(),
            pinned: false,
            archived: false,
            auth_profile: None,
            cpu: 0.0,
            mem_kb: 0,
            ports: vec![],
        }
    }

    #[test]
    fn the_cache_clock_reaches_every_view() {
        let clock = crate::common::cache_warmth::CacheInfo {
            expires_ms: 7,
            ttl_secs: 300,
            tokens: 9,
        };
        let c: Conversation = serde_json::from_value(serde_json::json!({
            "id": "a", "cwd": "/p", "lifecycle": "Closed", "cache": clock,
        }))
        .unwrap();
        assert_eq!(conv_to_window_view(&c, false).cache, Some(clock));
        let mut v = build_conversation_view(&c, &ProjectRegistry::default());
        assert_eq!(v.cache, Some(clock));
        v.frozen = true;
        v.host = Some("pc".into());
        let board = build_board(std::slice::from_ref(&v), &[], &Default::default());
        assert_eq!(board[0].cache, Some(clock));
        assert_eq!(elsewhere_rows(&[v])[0]["cache"]["expires_ms"], 7);
    }

    #[test]
    fn board_holds_live_skipped_and_frozen_only() {
        use crate::common::registry::ConversationSidecar;
        let convs = vec![
            conv("live", "live", false),
            conv("skip", "live", false),
            conv("ice", "closed", true),
            conv("gone", "closed", false),
            // Asleep after a reboot: no window, and still on the board.
            ConversationView {
                asleep: Some("2026-12-30T10:00:00Z".into()),
                ..conv("nap", "closed", false)
            },
        ];
        let active = vec![
            session("a", false, vec![win("live", None, "")]),
            session("b", true, vec![win("skip", None, "")]),
        ];
        let cards = build_board(&convs, &active, &ConversationSidecar::default());
        let kinds: Vec<(&str, &str)> = cards
            .iter()
            .map(|c| (c.id.as_str(), c.kind.as_str()))
            .collect();
        // A plain closed conversation is not on the board; frozen sorts last.
        assert_eq!(kinds.len(), 4);
        assert!(kinds.contains(&("nap", "closed")));
        assert!(kinds.contains(&("live", "live")));
        assert!(kinds.contains(&("skip", "skipped")));
        assert_eq!(kinds.last(), Some(&("ice", "frozen")));
    }

    #[test]
    fn a_closed_conversation_is_on_the_board_only_when_done() {
        use crate::common::registry::{ConversationOverlay, ConversationSidecar};
        let convs = vec![
            conv("finished", "closed", false),
            conv("left", "closed", false),
        ];
        let mut sc = ConversationSidecar::default();
        for (id, stage) in [("finished", Stage::Done), ("left", Stage::Later)] {
            sc.conversations.insert(
                id.into(),
                ConversationOverlay {
                    stage: Some(stage),
                    ..Default::default()
                },
            );
        }
        let cards = build_board(&convs, &[], &sc);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].id, "finished");
        assert_eq!(cards[0].kind, "closed");
    }

    #[test]
    fn board_takes_stage_from_the_overlay_and_orders_by_attention() {
        use crate::common::registry::{ConversationOverlay, ConversationSidecar};
        let convs = vec![conv("x", "live", false), conv("y", "live", false)];
        let mut wx = win("x", None, "");
        wx.attention_rank = Some(1);
        let mut wy = win("y", None, "");
        wy.attention_rank = Some(0);
        let active = vec![session("a", false, vec![wx, wy])];
        let mut sc = ConversationSidecar::default();
        sc.conversations.insert(
            "x".into(),
            ConversationOverlay {
                stage: Some(Stage::Waiting),
                stage_note: Some("creds".into()),
                mode: Some(crate::common::modes::Mode::Ship),
                ..Default::default()
            },
        );
        let cards = build_board(&convs, &active, &sc);
        assert_eq!(cards[0].id, "y");
        // The mode rides on the card (the `⇡` before its title); unset is absent.
        assert_eq!(cards[1].mode, Some(crate::common::modes::Mode::Ship));
        assert_eq!(cards[0].mode, None);
        // Nothing was injected yet, so Claude has not been told.
        assert_eq!(cards[1].mode_untold, Some(crate::common::modes::Mode::Ship));

        // A card that lives on another machine never takes a mode from this overlay.
        let mut remote = conv("x", "live", false);
        remote.host = Some("mini".into());
        let remote_cards = build_board(&[remote], &active, &sc);
        assert_eq!(remote_cards[0].mode, None);
        assert_eq!(remote_cards[0].mode_untold, None);
        // A newer dashboard's mode, read by this build: no mode, and still a card.
        let mut newer = serde_json::to_value(&cards[1]).unwrap();
        newer["mode"] = "later".into();
        newer["mode_untold"] = "later".into();
        let card: BoardCard = serde_json::from_value(newer).unwrap();
        assert_eq!((card.mode, card.mode_untold), (None, None));
        // Never placed → Now; there is no Unsorted column.
        assert_eq!(cards[0].stage, Stage::Now);
        assert_eq!(cards[1].stage, Stage::Waiting);
        assert_eq!(cards[1].stage_note.as_deref(), Some("creds"));
    }

    #[test]
    fn blocked_beats_a_dirty_tree() {
        // A pending decision outranks anything the tree looks like — you cannot
        // review work from a conversation that is still asking you a question.
        for s in [
            SessionStatus::PlanReview,
            SessionStatus::QuestionAsked,
            SessionStatus::NeedsPermission {
                tool_name: "Bash".into(),
                description: None,
            },
            SessionStatus::EditApproval {
                filename: "a.rs".into(),
            },
        ] {
            assert_eq!(tier_for(Some(&s), true), AttentionTier::Blocked);
            assert_eq!(tier_for(Some(&s), false), AttentionTier::Blocked);
        }
    }

    #[test]
    fn busy_is_working_never_ready() {
        for s in [
            SessionStatus::Working,
            SessionStatus::Unknown,
            SessionStatus::RunningWorkflow {
                summary: "3 agents".into(),
            },
        ] {
            assert_eq!(
                tier_for(Some(&s), true),
                AttentionTier::Working,
                "{s:?} has not handed anything over yet, however dirty its tree"
            );
        }
    }

    #[test]
    fn idle_splits_on_unreviewed_work() {
        assert_eq!(
            tier_for(Some(&SessionStatus::Waiting), true),
            AttentionTier::ReadyForReview
        );
        assert_eq!(
            tier_for(Some(&SessionStatus::Waiting), false),
            AttentionTier::Idle
        );
        // No resolved status behaves like idle.
        assert_eq!(tier_for(None, true), AttentionTier::ReadyForReview);
        assert_eq!(tier_for(None, false), AttentionTier::Idle);
    }

    #[test]
    fn tiers_sort_by_what_you_can_do_about_them() {
        let mut v = [
            AttentionTier::Idle,
            AttentionTier::Blocked,
            AttentionTier::Working,
            AttentionTier::ReadyForReview,
        ];
        v.sort();
        assert_eq!(
            v,
            [
                AttentionTier::Blocked,
                AttentionTier::ReadyForReview,
                AttentionTier::Idle,
                AttentionTier::Working
            ]
        );
        // Working is LAST, below idle. It is the one tier that needs nothing from
        // you — sorting it above idle ranks the panel by the machine's activity
        // rather than by what you could pick up, which is the opposite question.
        assert!(AttentionTier::Idle < AttentionTier::Working);
    }

    #[test]
    fn state_ages_first_sighting_is_unknown_not_zero() {
        let mut ages = StateAges::default();
        let t0 = Instant::now();
        assert_eq!(
            ages.observe("a", 5, t0, None),
            None,
            "it may have been blocked for an hour before hive started watching"
        );
        assert_eq!(
            ages.observe("a", 5, t0 + Duration::from_secs(30), None),
            Some(30)
        );
    }

    #[test]
    fn state_ages_reset_only_when_the_kind_changes() {
        let mut ages = StateAges::default();
        let t0 = Instant::now();
        ages.observe("a", 5, t0, None);
        assert_eq!(
            ages.observe("a", 5, t0 + Duration::from_secs(10), None),
            Some(10)
        );
        // Kind changed: observed live, so zero is the truth here.
        assert_eq!(
            ages.observe("a", 2, t0 + Duration::from_secs(11), None),
            Some(0)
        );
        assert_eq!(
            ages.observe("a", 2, t0 + Duration::from_secs(20), None),
            Some(9)
        );
    }

    #[test]
    fn state_ages_ignore_payload_churn() {
        // Two NeedsPermission for different tools share a kind, so one unbroken wait
        // keeps accumulating instead of looking perpetually fresh.
        let a = SessionStatus::NeedsPermission {
            tool_name: "Bash".into(),
            description: None,
        };
        let b = SessionStatus::NeedsPermission {
            tool_name: "Write".into(),
            description: Some("x".into()),
        };
        assert_eq!(status_kind(Some(&a)), status_kind(Some(&b)));

        let mut ages = StateAges::default();
        let t0 = Instant::now();
        ages.observe("a", status_kind(Some(&a)), t0, None);
        assert_eq!(
            ages.observe(
                "a",
                status_kind(Some(&b)),
                t0 + Duration::from_secs(60),
                None
            ),
            Some(60)
        );
    }

    #[test]
    fn state_ages_gc_drops_conversations_that_ended() {
        let mut ages = StateAges::default();
        let t0 = Instant::now();
        ages.observe("gone", 1, t0, None);
        ages.observe("here", 1, t0, None);
        ages.gc(&HashSet::from(["here".to_string()]));
        assert_eq!(
            ages.observe("here", 1, t0 + Duration::from_secs(5), None),
            Some(5)
        );
        assert_eq!(
            ages.observe("gone", 1, t0 + Duration::from_secs(5), None),
            None,
            "a pruned id is a first sighting again"
        );
    }

    #[test]
    fn annotate_probes_git_only_for_idle_windows() {
        // The performance contract, asserted rather than commented: the git probe is
        // ~0.045s per tree and there are 13 live trees, so probing busy or blocked
        // windows too would spend most of the 1s gather budget on answers that can
        // never change a tier.
        let mut views = vec![session(
            "s",
            false,
            vec![
                win("idle", Some(SessionStatus::Waiting), "/w/idle"),
                win("busy", Some(SessionStatus::Working), "/w/busy"),
                win("blocked", Some(SessionStatus::PlanReview), "/w/blocked"),
                win("nostatus", None, "/w/nostatus"),
            ],
        )];
        let mut asked: Vec<String> = Vec::new();
        let mut ages = StateAges::default();
        annotate_attention(
            &mut views,
            &mut ages,
            &mut |cwd| {
                asked.push(cwd.to_string());
                true
            },
            Instant::now(),
        );

        assert_eq!(asked, vec!["/w/idle", "/w/nostatus"]);
        let w = &views[0].windows;
        assert_eq!(w[0].attention, AttentionTier::ReadyForReview as u8);
        assert_eq!(w[1].attention, AttentionTier::Working as u8);
        assert_eq!(w[2].attention, AttentionTier::Blocked as u8);
        assert_eq!(w[3].attention, AttentionTier::ReadyForReview as u8);
        assert!(!w[1].unreviewed_work, "a busy window is never marked ready");
    }

    #[test]
    fn rank_orders_blocked_then_ready_then_idle_then_working() {
        // The order Ctrl+g walks and the order the sidebar draws are the same list.
        // Working last is the load-bearing part: it is the tier that needs nothing
        // from you, so it must not sit between you and a window you could pick up.
        let mut views = vec![session(
            "s",
            false,
            vec![
                win("busy", Some(SessionStatus::Working), ""),
                win("idle", Some(SessionStatus::Waiting), ""),
                win("blocked", Some(SessionStatus::PlanReview), ""),
                win("ready", Some(SessionStatus::Waiting), "/w/ready"),
            ],
        )];
        let mut ages = StateAges::default();
        annotate_attention(
            &mut views,
            &mut ages,
            &mut |cwd| cwd == "/w/ready",
            Instant::now(),
        );

        let mut order: Vec<(u32, &str)> = views[0]
            .windows
            .iter()
            .map(|w| {
                (
                    w.attention_rank.unwrap(),
                    w.session_id.as_deref().unwrap_or(""),
                )
            })
            .collect();
        order.sort();
        let names: Vec<&str> = order.into_iter().map(|(_, n)| n).collect();
        assert_eq!(names, vec!["blocked", "ready", "idle", "busy"]);
    }

    #[test]
    fn rank_is_a_total_order_across_sessions() {
        // Ranks are assigned over ALL sessions at once — the attention view is
        // ungrouped, so a rank that only ordered within a session would be useless
        // to it and would send Ctrl+g somewhere else entirely.
        let mut views = vec![
            session("b-session", false, vec![win("b1", None, "")]),
            session("a-session", false, vec![win("a1", None, "")]),
        ];
        let mut ages = StateAges::default();
        annotate_attention(&mut views, &mut ages, &mut |_| false, Instant::now());

        let mut ranks: Vec<u32> = views
            .iter()
            .flat_map(|v| v.windows.iter())
            .filter_map(|w| w.attention_rank)
            .collect();
        ranks.sort();
        assert_eq!(ranks, vec![0, 1], "ranks must be globally unique and dense");
        // Same tier and no timestamps, so the session name breaks the tie — which is
        // what stops ties reshuffling between polls.
        assert_eq!(views[1].windows[0].attention_rank, Some(0)); // a-session
        assert_eq!(views[0].windows[0].attention_rank, Some(1)); // b-session
    }

    /// The ids by `recent_rank`, each with its day.
    fn recent(views: &mut [SessionView]) -> Vec<(String, u8)> {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-31T01:00:00-03:00").unwrap();
        rank_recent(views, &now);
        let mut rows: Vec<&WindowView> = views
            .iter()
            .flat_map(|s| s.windows.iter())
            .filter(|w| w.recent_rank.is_some())
            .collect();
        rows.sort_by_key(|w| w.recent_rank);
        let ranks: Vec<_> = rows.iter().map(|w| w.recent_rank.unwrap()).collect();
        assert_eq!(ranks, (0..rows.len() as u32).collect::<Vec<_>>());
        rows.iter()
            .map(|w| (w.session_id.clone().unwrap(), w.recent_day))
            .collect()
    }

    fn used(id: &str, status: Option<SessionStatus>, at: &str) -> WindowView {
        let mut w = win(id, status, "");
        w.window_index = id.into();
        w.last_activity = (!at.is_empty()).then(|| at.to_string());
        w
    }

    #[test]
    fn recent_puts_the_last_used_first_whatever_its_state() {
        let idle = || Some(SessionStatus::Waiting);
        let mut nap = used("nap", None, "2026-12-30T22:00:00-03:00");
        nap.asleep = Some(String::new());
        let mut views = vec![
            session(
                "a",
                false,
                vec![
                    used("never", idle(), ""),
                    used("week", idle(), "2026-12-25T12:00:00-03:00"),
                    used("old", idle(), "2026-12-24T23:59:00-03:00"),
                    // 00:30 here, still the 31st in UTC as well: the offset is this machine's.
                    used("today", idle(), "2026-12-31T03:30:00Z"),
                ],
            ),
            session(
                "skipped",
                true,
                vec![used("s", idle(), "2026-12-31T03:59:00Z")],
            ),
            session(
                "b",
                false,
                vec![
                    nap,
                    // 23:30 yesterday here, though UTC already says the 31st.
                    used(
                        "late",
                        Some(SessionStatus::PlanReview),
                        "2026-12-31T02:30:00Z",
                    ),
                    // Works, though its last entry is from days ago.
                    used("busy", Some(SessionStatus::Working), "2026-12-20T00:00:00Z"),
                ],
            ),
        ];
        let want = [
            ("busy", 0),
            ("today", 0),
            ("late", 1),
            ("nap", 1),
            ("week", 2),
            ("old", 3),
            ("never", 3),
        ]
        .map(|(id, day)| (id.to_string(), day));
        assert_eq!(recent(&mut views), want);
        // In whatever order the sessions come.
        views.reverse();
        assert_eq!(recent(&mut views), want);
    }

    #[test]
    fn those_that_work_hold_their_place_while_they_do() {
        let works = |id: &str, at: &str| used(id, Some(SessionStatus::Working), at);
        let order = |a: &str, b: &str| {
            let ids: Vec<String> = recent(&mut [
                session("b", false, vec![works("2", b)]),
                session("a", false, vec![works("1", a)]),
            ])
            .into_iter()
            .map(|(id, _)| id)
            .collect();
            ids
        };
        // Each tool call stamps the time of one of them.
        let (early, late) = ("2026-12-31T03:00:00Z", "2026-12-31T03:01:00Z");
        assert_eq!(order(early, late), ["1", "2"]);
        assert_eq!(order(late, early), ["1", "2"]);
        // Two used in the same instant are told apart by session, then window.
        let mut same = [
            session("b", false, vec![used("1", None, early)]),
            session(
                "a",
                false,
                vec![used("3", None, early), used("2", None, early)],
            ),
        ];
        let ids: Vec<String> = recent(&mut same).into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, ["2", "3", "1"]);
    }

    #[test]
    fn a_silent_machines_row_goes_by_its_time_even_if_it_last_worked() {
        let mut away = session(
            "x @mini",
            false,
            vec![used(
                "away",
                Some(SessionStatus::Working),
                "2026-12-30T12:00:00Z",
            )],
        );
        away.host = Some("mini".into());
        let here = session("a", false, vec![used("here", None, "2026-12-31T03:00:00Z")]);
        let mut views = [away, here];
        assert_eq!(recent(&mut views)[0].0, "away", "answering: it works now");
        views[0].unreachable = true;
        assert_eq!(
            recent(&mut views),
            [("here".to_string(), 0), ("away".to_string(), 1)]
        );
    }

    /// The ids under each heading, in the order of `recent_rank`, when it is `now`.
    fn headings(views: &mut [SessionView], now: &str) -> Vec<(&'static str, Vec<String>)> {
        rank_recent(views, &chrono::DateTime::parse_from_rfc3339(now).unwrap());
        let mut rows: Vec<&WindowView> = views.iter().flat_map(|s| &s.windows).collect();
        rows.sort_by_key(|w| w.recent_rank);
        let mut out: Vec<(&str, Vec<String>)> = Vec::new();
        for w in rows {
            let heading = crate::serve::web_types::RECENT_GROUPS[w.recent_group.unwrap() as usize];
            if out.last().is_none_or(|(h, _)| *h != heading) {
                assert!(out.iter().all(|(h, _)| *h != heading), "{heading} twice");
                out.push((heading, Vec::new()));
            }
            let id = w.session_id.clone().unwrap();
            out.last_mut().unwrap().1.push(id);
        }
        out
    }

    #[test]
    fn recent_goes_by_the_time_that_passed_and_not_by_midnight() {
        let row = |id: &str, at: &str| used(id, Some(SessionStatus::Waiting), at);
        let rows = || {
            [session(
                "s",
                false,
                vec![
                    row("edge", "2026-12-31T11:00:00-03:00"),
                    row("inside", "2026-12-31T11:00:00.001-03:00"),
                    row("ahead", "2026-12-31T12:00:09-03:00"),
                    row("midnight", "2026-12-31T00:00:00-03:00"),
                    row("late", "2026-12-30T23:50:00-03:00"),
                    row("almost a day", "2026-12-30T12:00:00.001-03:00"),
                    row("a day", "2026-12-30T12:00:00-03:00"),
                    row("week", "2026-12-25T12:00:00-03:00"),
                    row("never", ""),
                ],
            )]
        };
        let ids = |ids: &[&str]| ids.iter().map(|i| i.to_string()).collect::<Vec<_>>();
        assert_eq!(
            headings(&mut rows(), "2026-12-31T12:00:00-03:00"),
            [
                ("LAST HOUR", ids(&["ahead", "inside"])),
                (
                    "LAST 24 HOURS",
                    ids(&["edge", "midnight", "late", "almost a day"])
                ),
                ("LAST 7 DAYS", ids(&["a day", "week"])),
                ("OLDER", ids(&["never"])),
            ]
        );
        // Ten past midnight: twenty minutes ago is the last hour, whatever the date.
        let mut night = rows();
        night[0].windows.drain(..3);
        let at_night = headings(&mut night, "2026-12-31T00:10:00-03:00");
        assert_eq!(at_night[0], ("LAST HOUR", ids(&["midnight", "late"])));
        // And what was used in the day before is not pushed down by the new date.
        let day = ids(&["almost a day", "a day"]);
        assert_eq!(at_night[1], ("LAST 24 HOURS", day));
        // A sidebar from before the groups still gets the day.
        assert_eq!(night[0].windows[1].recent_day, 1);
    }

    #[test]
    fn the_phone_page_has_the_same_headings() {
        let page = include_str!("web.html");
        let list = page.split_once("const RECENT_GROUPS = [").unwrap().1;
        let list = list.split_once(']').unwrap().0.to_uppercase();
        let theirs: Vec<&str> = list.split(", ").map(|h| h.trim_matches('\'')).collect();
        assert_eq!(theirs, crate::serve::web_types::RECENT_GROUPS);
    }

    #[test]
    fn active_is_what_works_or_waits_for_something_that_is_no_person() {
        use crate::common::auto_sleep::KeptAwake;
        use crate::common::reports::{ConvMarks, WaitMode};
        let idle = || Some(SessionStatus::Waiting);
        // Used three days ago: not active is seen by its heading.
        let is_active = |status: Option<SessionStatus>, change: &dyn Fn(&mut SessionView)| {
            let mut s = session("s", false, vec![used("a", status, "2026-12-28T12:00:00Z")]);
            change(&mut s);
            let mut views = [s];
            let got = headings(&mut views, "2026-12-31T12:00:00Z")[0].0;
            // On top, so an older sidebar has to read it as today's.
            let day = views[0].windows[0].recent_day;
            assert!([("ACTIVE", 0), ("LAST 7 DAYS", 2)].contains(&(got, day)));
            got == "ACTIVE"
        };
        let marks = |m: ConvMarks| move |s: &mut SessionView| s.windows[0].marks = Some(m.clone());
        let waits = |mode| {
            marks(ConvMarks {
                waiting: Some(mode),
                ..Default::default()
            })
        };
        let timer = |s: &mut SessionView| s.windows[0].timers = vec!["wakes at 15:40".into()];
        let drafted = |s: &mut SessionView| {
            s.windows[0].kept_awake = Some(KeptAwake {
                draft: true,
                ..Default::default()
            })
        };
        let silent = |s: &mut SessionView| s.unreachable = true;
        let flow = SessionStatus::RunningWorkflow {
            summary: "bg: a build".into(),
        };
        assert!(is_active(Some(SessionStatus::Working), &|_| {}));
        assert!(is_active(Some(flow), &|_| {}));
        assert!(!is_active(Some(SessionStatus::Working), &silent));
        assert!(!is_active(idle(), &|_| {}));
        assert!(!is_active(None, &|_| {}));
        assert!(is_active(idle(), &timer));
        assert!(!is_active(idle(), &drafted), "only a draft");
        for mode in [WaitMode::Any, WaitMode::All, WaitMode::Reply] {
            assert!(is_active(None, &waits(mode)), "asleep in hive wait");
        }
        assert!(!is_active(None, &|s| {
            waits(WaitMode::All)(s);
            silent(s);
        }));
        // A manager is not active for having children.
        let children = marks(ConvMarks {
            children: 2,
            ..Default::default()
        });
        assert!(!is_active(idle(), &children));
        // What waits for a person is in the Attention view, whatever else it has going.
        for asks in [
            SessionStatus::PlanReview,
            SessionStatus::QuestionAsked,
            SessionStatus::NeedsInput { reason: None },
            SessionStatus::NeedsPermission {
                tool_name: "Bash".into(),
                description: None,
            },
        ] {
            assert!(!is_active(Some(asks.clone()), &|_| {}), "{asks:?}");
            assert!(!is_active(Some(asks.clone()), &waits(WaitMode::All)));
            assert!(!is_active(Some(asks), &timer));
        }
    }

    #[test]
    fn an_active_row_that_does_not_work_says_why_the_most_concrete_first() {
        use crate::common::reports::{ConvMarks, WaitMode};
        let idle = Some(SessionStatus::Waiting);
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-31T12:00:00Z").unwrap();
        let why = |kids: usize, wait: Option<WaitMode>, timers: &[&str], status, silent: bool| {
            let mut boss = win("boss", status, "");
            boss.marks = Some(ConvMarks {
                waiting: wait,
                ..Default::default()
            });
            boss.timers = timers.iter().map(|t| t.to_string()).collect();
            let mut kid = win("kid", Some(SessionStatus::Working), "");
            kid.marks = Some(ConvMarks {
                reports_to: Some("boss".into()),
                ..Default::default()
            });
            let mut views = [
                session("a", false, vec![boss]),
                session("b", false, vec![kid; kids]),
            ];
            views[0].unreachable = silent;
            rank_recent(&mut views, &now);
            let kids = views[1].windows.iter();
            assert!(kids.into_iter().all(|k| k.active_why.is_empty()));
            let boss = views[0].windows.remove(0);
            let works = boss.status == Some(SessionStatus::Working);
            let active = boss.recent_group == Some(0);
            assert_eq!(active, works || !boss.active_why.is_empty());
            boss.active_why
        };
        let both = ["wakes at 15:40", "Monitor on: CI"];
        let all = why(2, Some(WaitMode::All), &both, idle.clone(), false);
        let want = ["2 children working", "waiting for a report"];
        assert_eq!(all, [want, both].concat());
        assert_eq!(why(1, None, &[], idle.clone(), false), ["1 child working"]);
        for (mode, said) in [
            (WaitMode::Any, "waiting for a report"),
            (WaitMode::All, "waiting for a report"),
            (WaitMode::Reply, "waiting for a reply"),
        ] {
            assert_eq!(why(0, Some(mode), &both[..1], None, false), [said, both[0]]);
        }
        assert_eq!(why(0, None, &both, idle.clone(), false), both);
        // Its dot says that it works, its mark that it asks, and a silent machine's state may be over.
        for (status, silent) in [
            (Some(SessionStatus::Working), false),
            (Some(SessionStatus::PlanReview), false),
            (idle, true),
        ] {
            let got = why(2, Some(WaitMode::All), &both, status, silent);
            assert!(got.is_empty(), "{got:?}");
        }
    }

    #[test]
    fn a_manager_is_active_while_a_child_works_and_holds_its_place() {
        use crate::common::reports::ConvMarks;
        let (early, late) = ("2026-12-31T09:00:00Z", "2026-12-31T11:50:00Z");
        let views = |kid: SessionStatus, at: &str, boss: Option<SessionStatus>| {
            let mut kid = used("kid", Some(kid), at);
            kid.marks = Some(ConvMarks {
                reports_to: Some("boss".into()),
                ..Default::default()
            });
            [
                // Its children count also from a skipped session.
                session("z", true, vec![kid]),
                session("b", false, vec![used("boss", boss, at)]),
                session(
                    "a",
                    false,
                    vec![
                        used("busy", Some(SessionStatus::Working), early),
                        used("new", Some(SessionStatus::Waiting), "2026-12-31T11:59:00Z"),
                    ],
                ),
            ]
        };
        let ids = |mut v: [SessionView; 3]| {
            let now = "2026-12-31T12:00:00Z";
            rank_recent(&mut v, &chrono::DateTime::parse_from_rfc3339(now).unwrap());
            let mut rows: Vec<_> = v[1..].iter().flat_map(|s| &s.windows).collect();
            rows.sort_by_key(|w| w.recent_rank);
            let told = |w: &&WindowView| (w.session_id.clone().unwrap(), w.recent_group.unwrap());
            rows.iter().map(told).collect::<Vec<_>>()
        };
        let row = |id: &str, group: u8| (id.to_string(), group);
        let idle = || Some(SessionStatus::Waiting);
        // By session and window, whichever was used last. Asleep it is no less active.
        for boss in [idle(), None] {
            for at in [early, late] {
                assert_eq!(
                    ids(views(SessionStatus::Working, at, boss.clone())),
                    [row("busy", 0), row("boss", 0), row("new", 1)]
                );
            }
        }
        // The child finished, or the manager has a question of its own.
        let goes_by_its_time = [row("busy", 0), row("new", 1), row("boss", 1)];
        assert_eq!(
            ids(views(SessionStatus::Waiting, late, idle())),
            goes_by_its_time
        );
        assert_eq!(
            ids(views(
                SessionStatus::Working,
                late,
                Some(SessionStatus::PlanReview)
            )),
            goes_by_its_time
        );
    }

    /// The order of the data thread: the pings are worked out first.
    #[test]
    fn one_that_finished_and_fell_asleep_is_hidden_only_once_it_was_looked_at() {
        let mut pings = UnseenPings::default();
        let mut step = |status, asleep: bool, focused: &[(&str, &str)]| {
            let mut w = win("a", status, "");
            w.asleep = asleep.then(String::new);
            let mut views = [session("s", false, vec![w])];
            let on = focused.iter().map(|(s, w)| (s.to_string(), w.to_string()));
            mark_pings(&mut views, &mut pings, &on.collect());
            mark_hideable(&mut views);
            views[0].windows[0].hideable
        };
        assert!(!step(Some(SessionStatus::Working), false, &[]));
        assert!(!step(Some(SessionStatus::Waiting), false, &[]));
        assert!(!step(None, true, &[]), "its ping is still there");
        assert!(step(None, true, &[("s", "1")]));
        assert!(step(None, true, &[]));
    }

    #[test]
    fn only_a_sleeping_conversation_that_wants_nothing_may_be_hidden() {
        use crate::common::reports::{ConvMarks, WaitMode};
        let hideable = |change: &dyn Fn(&mut WindowView)| {
            let mut w = win("a", None, "");
            w.asleep = Some(String::new());
            change(&mut w);
            let mut views = [session("s", false, vec![w])];
            mark_hideable(&mut views);
            views[0].windows[0].hideable
        };
        let marks = |m: ConvMarks| move |w: &mut WindowView| w.marks = Some(m.clone());
        assert!(hideable(&|_| {}));
        assert!(!hideable(&|w| w.asleep = None), "awake");
        assert!(!hideable(&|w| w.unseen = true), "a ping nobody saw");
        assert!(!hideable(&marks(ConvMarks {
            owed: 1,
            ..Default::default()
        })));
        assert!(!hideable(&marks(ConvMarks {
            unread: 1,
            ..Default::default()
        })));
        assert!(
            !hideable(&marks(ConvMarks {
                waiting: Some(WaitMode::Reply),
                ..Default::default()
            })),
            "its question has no answer yet"
        );
        // A Claude that runs wins over the record of the sleep.
        assert!(!hideable(&|w| w.status = Some(SessionStatus::PlanReview)));
        assert!(!hideable(&|w| w.host = Some("mini".into())), "can't tell");
        // Neither a mode, nor a manager, nor waiting for its children is a wish.
        assert!(hideable(&marks(ConvMarks {
            mode: Some(crate::common::modes::Mode::Ship),
            reports_to: Some("m".into()),
            children: 2,
            waiting: Some(WaitMode::All),
            ..Default::default()
        })));
    }

    #[test]
    fn a_skipped_sessions_windows_get_no_rank() {
        // Unranked means "not a routing target". `cycle-free` sorts them last and
        // never selects them; the attention view doesn't render them at all.
        let mut views = vec![
            session("live", false, vec![win("l", None, "")]),
            session("skipped", true, vec![win("s", None, "")]),
        ];
        let mut ages = StateAges::default();
        annotate_attention(&mut views, &mut ages, &mut |_| false, Instant::now());
        assert_eq!(views[0].windows[0].attention_rank, Some(0));
        assert_eq!(views[1].windows[0].attention_rank, None);
    }

    #[test]
    fn annotate_skips_skipped_sessions_entirely() {
        let mut views = vec![session(
            "skipped",
            true,
            vec![win("s1", Some(SessionStatus::Waiting), "/w/s1")],
        )];
        let mut asked = 0;
        let mut ages = StateAges::default();
        annotate_attention(
            &mut views,
            &mut ages,
            &mut |_| {
                asked += 1;
                true
            },
            Instant::now(),
        );
        assert_eq!(
            asked, 0,
            "skipped is set aside — never probed, never ranked"
        );
        assert!(views[0].windows[0].state_secs.is_none());
    }

    #[test]
    fn annotate_handles_a_missing_cwd_without_shelling_out() {
        let mut views = vec![session(
            "s",
            false,
            vec![win("a", Some(SessionStatus::Waiting), "")],
        )];
        let mut asked = 0;
        let mut ages = StateAges::default();
        annotate_attention(
            &mut views,
            &mut ages,
            &mut |_| {
                asked += 1;
                true
            },
            Instant::now(),
        );
        assert_eq!(asked, 0, "`git -C ''` is never worth spawning");
        assert_eq!(views[0].windows[0].attention, AttentionTier::Idle as u8);
    }

    #[test]
    fn idle_sorts_oldest_first_within_its_tier() {
        let mut old = win("old", Some(SessionStatus::Waiting), "");
        old.last_activity = Some("2026-09-28T09:00:00+00:00".into());
        let mut new = win("new", Some(SessionStatus::Waiting), "");
        new.last_activity = Some("2026-09-28T10:00:00+00:00".into());
        let mut views = vec![
            session("a", false, vec![new]),
            session("b", false, vec![old]),
        ];
        let mut ages = StateAges::default();
        annotate_attention(&mut views, &mut ages, &mut |_| false, Instant::now());
        assert_eq!(
            views[1].windows[0].attention_rank,
            Some(0),
            "the older idle ranks first"
        );
        assert_eq!(views[0].windows[0].attention_rank, Some(1));
    }

    #[test]
    fn claude_timestamp_seeds_a_first_sighting() {
        let mut ages = StateAges::default();
        let t0 = Instant::now() + Duration::from_secs(10_000);
        // Claude says it has been busy 40 minutes: that, not `None`, is the answer.
        assert_eq!(ages.observe("a", 2, t0, Some(2400)), Some(2400));
        assert_eq!(
            ages.observe("a", 2, t0 + Duration::from_secs(5), None),
            Some(2405)
        );
        // Only the first sighting takes a seed; a transition we watched restarts at 0.
        assert_eq!(
            ages.observe("a", 1, t0 + Duration::from_secs(6), Some(9999)),
            Some(0)
        );
    }

    fn ping_step(
        views_status: Option<SessionStatus>,
        pings: &mut UnseenPings,
        focused: bool,
    ) -> bool {
        let mut views = vec![session("s", false, vec![win("c", views_status, "")])];
        let f: HashSet<(String, String)> = if focused {
            [("s".to_string(), "1".to_string())].into()
        } else {
            HashSet::new()
        };
        mark_pings(&mut views, pings, &f);
        views[0].windows[0].unseen
    }

    #[test]
    fn a_finished_turn_pings_and_stays_until_looked_at() {
        let mut p = UnseenPings::default();
        assert!(!ping_step(Some(SessionStatus::Working), &mut p, false));
        assert!(ping_step(Some(SessionStatus::Waiting), &mut p, false));
        assert!(
            ping_step(Some(SessionStatus::Waiting), &mut p, false),
            "sticky"
        );
        assert!(
            !ping_step(Some(SessionStatus::Waiting), &mut p, true),
            "landing clears it"
        );
        assert!(
            !ping_step(Some(SessionStatus::Waiting), &mut p, false),
            "and it stays cleared"
        );
    }

    #[test]
    fn the_end_of_a_turn_that_reported_is_its_managers_news_and_no_ping() {
        let step = |p: &mut UnseenPings, status, handed_in| {
            let mut w = win("c", status, "");
            w.handed_in = handed_in;
            let mut views = vec![session("s", false, vec![w])];
            mark_pings(&mut views, p, &HashSet::new());
            views[0].windows[0].unseen
        };
        let (works, idle) = (Some(SessionStatus::Working), Some(SessionStatus::Waiting));
        let mut p = UnseenPings::default();
        assert!(!step(&mut p, works.clone(), false));
        assert!(!step(&mut p, idle.clone(), true));
        assert!(!step(&mut p, None, true), "asleep since");
        // More work came, and no report after it.
        assert!(!step(&mut p, works.clone(), false));
        assert!(step(&mut p, idle, false));
        // A question is one for the person also after a report.
        assert!(!step(&mut p, works, false));
        assert!(step(&mut p, Some(SessionStatus::QuestionAsked), true));
    }

    #[test]
    fn a_child_that_reported_and_sleeps_is_finished_unless_something_is_open() {
        use crate::common::reports::{ConvMarks, WaitMode};
        let marks = |parent: &str| ConvMarks {
            reports_to: Some(parent.into()),
            ..Default::default()
        };
        // A manager, its finished child (to be changed), and that one's own child.
        let marked = |change: &dyn Fn(&mut WindowView), own: Option<bool>| {
            let child = |id: &str, of: &str| {
                let mut w = win(id, None, "");
                (w.handed_in, w.asleep, w.marks) = (true, Some(String::new()), Some(marks(of)));
                w
            };
            let mut mgr = win("mgr", Some(SessionStatus::Waiting), "");
            mgr.marks = Some(ConvMarks {
                children: 3,
                ..Default::default()
            });
            let mut kid = child("kid", "mgr");
            change(&mut kid);
            let mut all = vec![mgr, kid];
            if let Some(done) = own {
                let mut w = child("leaf", "kid");
                w.handed_in = done;
                all.push(w);
            }
            let mut views = vec![session("s", false, all)];
            mark_hideable(&mut views);
            mark_finished(&mut views, &ConversationRegistry::default());
            views.remove(0).windows
        };
        let finished = |change: &dyn Fn(&mut WindowView)| {
            let all = marked(change, None);
            assert!(all[0].finished.is_none(), "nobody spawned the manager");
            all[1].finished.clone()
        };
        let plain = finished(&|_| {}).unwrap();
        assert_eq!((&*plain.manager, plain.project), ("mgr", None));
        assert!(finished(&|w| w.handed_in = false).is_none(), "more came");
        assert!(finished(&|w| w.asleep = None).is_none(), "awake");
        assert!(finished(&|w| w.unseen = true).is_none(), "a ping");
        assert!(finished(&|w| w.host = Some("mini".into())).is_none());
        assert!(finished(&|w| w.status = Some(SessionStatus::PlanReview)).is_none());
        let open = |change: fn(&mut ConvMarks)| finished(&|w| change(w.marks.as_mut().unwrap()));
        assert!(open(|m| m.unread = 1).is_none());
        assert!(open(|m| m.owed = 1).is_none());
        assert!(open(|m| m.waiting = Some(WaitMode::Any)).is_none());
        // Its own child is still out: its report comes here.
        let all = marked(&|_| {}, Some(false));
        assert!(all[1].finished.is_none() && all[2].finished.is_none());
        let all = marked(&|_| {}, Some(true));
        assert!(all[1].finished.is_some() && all[2].finished.is_some());
        // What a manager's marks count no longer has them in it.
        let children = |w: &WindowView| w.marks.as_ref().unwrap().children;
        assert_eq!(children(&all[0]), 2);
        assert_eq!(children(&marked(&|w| w.unseen = true, None)[0]), 3);
    }

    #[test]
    fn a_fold_names_its_managers_project_as_the_lists_do() {
        let mut reg = ConversationRegistry::default();
        for (id, parent, host) in [("here", "hive/feat", None), ("there", "hive", Some("mini"))] {
            let c: Conversation = serde_json::from_value(serde_json::json!({
                "id": id, "cwd": "/p", "lifecycle": "Closed", "parent": parent, "host": host,
            }))
            .unwrap();
            reg.conversations.insert(id.to_string(), c);
        }
        let of = |id: &str| fold_of(id.into(), "no child", &reg).project;
        assert_eq!(of("here").as_deref(), Some("hive"));
        assert_eq!(of("there").as_deref(), Some("hive @mini"));
        assert_eq!(of("unknown"), None);
        let own = fold_of("unknown".into(), "here", &reg).project;
        assert_eq!(own.as_deref(), Some("hive"));
    }

    #[test]
    fn blocking_pings_but_first_sighting_and_focused_windows_do_not() {
        let mut p = UnseenPings::default();
        // Already idle when first seen: nothing happened while we watched.
        assert!(!ping_step(Some(SessionStatus::Waiting), &mut p, false));
        let ask = || {
            Some(SessionStatus::NeedsPermission {
                tool_name: "Bash".into(),
                description: None,
            })
        };
        assert!(ping_step(ask(), &mut p, false));
        // Back to work (answered from elsewhere) clears it.
        assert!(!ping_step(Some(SessionStatus::Working), &mut p, false));
        // A turn ending in the window you're on is not news.
        assert!(!ping_step(Some(SessionStatus::Waiting), &mut p, true));
    }

    // ── The remote view: export, views, attention ──

    /// A row as `merge_remote` leaves it: hosted, with a placement that names nothing here.
    fn remote_row(id: &str, session: &str, idx: &str, host: &str) -> Conversation {
        let wire: Conversation = serde_json::from_value(serde_json::json!({
            "id": id, "cwd": "/p", "lifecycle": "Live",
            "last_activity": "2026-11-28T10:00:00Z",
            "placement": {"session_name": session, "window_index": idx, "window_name": "w",
                          "pane_id": "%9"},
        }))
        .unwrap();
        let mut reg = ConversationRegistry::default();
        reg.merge_remote(host, vec![wire], false, 14, chrono::Utc::now());
        reg.conversations.remove(id).unwrap()
    }

    #[test]
    fn remote_sessions_are_named_with_their_host_and_no_local_pane() {
        let a = remote_row("aaaa", "📊 Avateen", "2", "mini");
        let b = remote_row("bbbb", "📊 Avateen", "1", "mini");
        let views = remote_session_views(&[&a, &b], &Default::default());
        assert_eq!(views.len(), 1);
        let v = &views[0];
        assert_eq!(v.name, "📊 Avateen @mini", "can't collide with a local one");
        assert_eq!(v.host.as_deref(), Some("mini"));
        assert!(!v.unreachable && !v.skipped);
        assert_eq!(v.windows[0].window_index, "1", "ordered by window index");
        assert!(v.windows.iter().all(|w| w.host.as_deref() == Some("mini")));
        // No pane id or session name in it is one of this machine's.
        assert_eq!(v.windows[0].pane_id, "%9@mini");
        assert_eq!(v.pane.as_ref().unwrap().0, "📊 Avateen @mini");
        // Skip is this machine's preference, kept under the listed name.
        let skipped = HashSet::from(["📊 Avateen @mini".to_string()]);
        assert!(remote_session_views(&[&a, &b], &skipped)[0].skipped);
    }

    #[test]
    fn two_hosts_with_the_same_session_name_stay_apart() {
        let a = remote_row("aaaa", "s", "1", "mini");
        let b = remote_row("bbbb", "s", "1", "nuc");
        assert_eq!(
            remote_session_views(&[&a, &b], &Default::default()).len(),
            2
        );
    }

    #[test]
    fn the_export_is_this_machines_own_rows_and_closed_ones_only_while_recent() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-28T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let row = |id: &str, v: serde_json::Value| -> Conversation {
            let mut o = serde_json::json!({"id": id, "cwd": "/p", "lifecycle": "Closed"});
            for (k, val) in v.as_object().unwrap() {
                o[k] = val.clone();
            }
            serde_json::from_value(o).unwrap()
        };
        let mut reg = ConversationRegistry::default();
        let mut put = |c: Conversation| {
            reg.conversations.insert(c.id.as_str().to_string(), c);
        };
        put(row(
            "live",
            serde_json::json!({"lifecycle": "Live", "placement": {"session_name": "s"}}),
        ));
        put(row(
            "frozen-old",
            serde_json::json!({"last_activity": "2026-01-01T00:00:00Z",
                "frozen": {"note": "parked", "pinned": true, "frozen_at": "2026-01-01T00:00:00Z"}}),
        ));
        put(row(
            "closed-recent",
            serde_json::json!({"last_activity": "2026-11-20T00:00:00Z"}),
        ));
        // Parented, so the registry itself still holds it — the export does not send it.
        put(row(
            "closed-old",
            serde_json::json!({"last_activity": "2026-10-01T00:00:00Z", "parent": "hive"}),
        ));
        put(row("closed-undated", serde_json::json!({})));
        // Another machine's row, as the merge left it: never passed on.
        put(remote_row("theirs", "s", "1", "mini"));

        let ids = |days: i64| -> Vec<String> {
            serde_json::from_str::<Vec<serde_json::Value>>(&local_registry_json(&reg, days, now))
                .unwrap()
                .iter()
                .map(|v| v["id"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(ids(14), vec!["closed-recent", "frozen-old", "live"]);
        assert_eq!(
            ids(90),
            vec!["closed-old", "closed-recent", "frozen-old", "live"]
        );
        assert_eq!(ids(0), vec!["frozen-old", "live"]);
    }

    #[test]
    fn two_machines_listing_each_other_never_echo_a_row() {
        // A's own conversation, exported to B, merged there, then B's export read by A:
        // A must not get its own row back as one of B's.
        let now = chrono::Utc::now();
        let mine: Conversation = serde_json::from_value(serde_json::json!({
            "id": "mine", "cwd": "/p", "lifecycle": "Live",
            "placement": {"session_name": "s", "window_index": "1"},
        }))
        .unwrap();
        let mut a = ConversationRegistry::default();
        a.conversations.insert("mine".into(), mine);

        let from_a =
            crate::common::federation::parse_registry(&local_registry_json(&a, 14, now)).unwrap();
        let mut b = ConversationRegistry::default();
        b.merge_remote("a", from_a, false, 14, now);
        assert_eq!(b.conversations["mine"].host.as_deref(), Some("a"));

        let from_b = local_registry_json(&b, 14, now);
        assert_eq!(
            from_b, "[]",
            "B has nothing of its own, and passes nothing on"
        );
        // And if an older build did pass it on, tagged: A drops it on arrival.
        let tagged = serde_json::to_string(&b.conversations.values().collect::<Vec<_>>()).unwrap();
        let before = a.conversations.clone();
        a.merge_remote(
            "b",
            crate::common::federation::parse_registry(&tagged).unwrap(),
            false,
            14,
            now,
        );
        assert_eq!(a.conversations, before);
    }

    #[test]
    fn a_remote_window_is_never_probed_for_unreviewed_work() {
        let mut remote = win("r", Some(SessionStatus::Waiting), "/same/path/as/local");
        remote.host = Some("mini".into());
        let local = win("l", Some(SessionStatus::Waiting), "/same/path/as/local");
        let mut views = vec![session("s", false, vec![local, remote])];
        let mut probed = Vec::new();
        annotate_attention(
            &mut views,
            &mut StateAges::default(),
            &mut |cwd| {
                probed.push(cwd.to_string());
                true
            },
            Instant::now(),
        );
        assert_eq!(probed.len(), 1, "only the local window: {probed:?}");
        assert!(views[0].windows[0].unreviewed_work && !views[0].windows[1].unreviewed_work);
    }

    #[test]
    fn a_remote_window_is_ranked_with_local_ones_unless_its_machine_is_silent() {
        let blocked = |id: &str| win(id, Some(SessionStatus::PlanReview), "");
        let mut there = session("s @mini", false, vec![blocked("r")]);
        there.host = Some("mini".into());
        let mut silent = session("s @nuc", false, vec![blocked("x")]);
        silent.host = Some("nuc".into());
        silent.unreachable = true;
        let here = session("s", false, vec![win("l", Some(SessionStatus::Working), "")]);
        let mut views = vec![here, there, silent];
        annotate_attention(
            &mut views,
            &mut StateAges::default(),
            &mut |_| false,
            Instant::now(),
        );
        assert_eq!(views[1].windows[0].attention_rank, Some(0), "blocked there");
        assert_eq!(views[0].windows[0].attention_rank, Some(1), "working here");
        assert_eq!(
            views[2].windows[0].attention_rank, None,
            "a three-day-old 'blocked' from a silent machine takes no place in the queue"
        );
    }

    #[test]
    fn a_remote_window_pings_and_landing_on_its_row_clears_it() {
        let mut v = session(
            "s @mini",
            false,
            vec![win("r", Some(SessionStatus::Working), "")],
        );
        v.host = Some("mini".into());
        let mut views = vec![v];
        let mut pings = UnseenPings::default();
        mark_pings(&mut views, &mut pings, &HashSet::new());
        views[0].windows[0].status = Some(SessionStatus::PlanReview);
        mark_pings(&mut views, &mut pings, &HashSet::new());
        assert!(views[0].windows[0].unseen);
        // A client in its attach window is reported as ON the listed row.
        let here = HashSet::from([("s @mini".to_string(), "1".to_string())]);
        mark_pings(&mut views, &mut pings, &here);
        assert!(!views[0].windows[0].unseen);
    }

    fn remote_view(id: &str, blocked: bool) -> SessionView {
        let mut w = win(
            id,
            Some(if blocked {
                SessionStatus::PlanReview
            } else {
                SessionStatus::Waiting
            }),
            "",
        );
        w.session_id = Some(id.to_string());
        let mut v = session("s @mini", false, vec![w]);
        v.host = Some("mini".into());
        v
    }

    #[test]
    fn a_remote_conversation_rings_once_on_becoming_blocked_never_on_first_sight() {
        let mut n = RemoteNotifier::default();
        assert!(
            n.observe(&[remote_view("a", true)]).is_empty(),
            "first sight"
        );
        assert!(
            n.observe(&[remote_view("a", true)]).is_empty(),
            "still blocked"
        );
        assert!(n.observe(&[remote_view("a", false)]).is_empty());
        let alerts = n.observe(&[remote_view("a", true)]);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].session, "s @mini");
        assert_eq!(alerts[0].text, "plan ready");
        // A local window is the local hook's business.
        let mut local = remote_view("b", false);
        local.host = None;
        n.observe(&[local.clone()]);
        local.windows[0].status = Some(SessionStatus::PlanReview);
        assert!(n.observe(&[local]).is_empty());
    }

    #[test]
    fn a_silent_machine_never_rings_and_does_not_ring_for_its_last_state_on_return() {
        let mut n = RemoteNotifier::default();
        n.observe(&[remote_view("a", false)]);
        let mut silent = remote_view("a", true);
        silent.unreachable = true;
        assert!(
            n.observe(&[silent]).is_empty(),
            "last-seen state is not news"
        );
        assert!(
            n.observe(&[remote_view("a", true)]).is_empty(),
            "back, already blocked: a first sighting again"
        );
    }

    #[test]
    fn a_conversation_set_aside_on_another_machine_is_a_row_that_says_so() {
        let mut parked = conv("parked00", "closed", true);
        parked.host = Some("mini".into());
        parked.title = Some("Argus build".into());
        parked.parent = Some("argus @mini".into());
        parked.frozen_note = Some("waiting on review".into());
        let mut closed = conv("closed00", "closed", false);
        closed.host = Some("mini".into());
        let mut dark = conv("dark0000", "closed", false);
        dark.host = Some("pc".into());
        dark.unreachable = true;
        let mut running = conv("running0", "live", false);
        running.host = Some("mini".into());
        let local = conv("local000", "closed", true);
        let rows = elsewhere_rows(&[parked, closed, dark, running, local]);
        let by: HashMap<&str, &serde_json::Value> = rows
            .iter()
            .map(|r| (r["key"].as_str().unwrap(), r))
            .collect();
        assert_eq!(by.len(), 2, "not the running, local or unreachable ones");
        assert_eq!(by["parked00"]["note"], "Argus build · waiting on review");
        assert_eq!(by["parked00"]["session_name"], "argus @mini");
        assert_eq!(by["closed00"]["note"], "closed00 · closed on mini");
        assert_eq!(by["closed00"]["host"], "mini");
    }

    #[test]
    fn a_remote_conversation_view_names_its_host_and_no_local_project() {
        let mut c = remote_row("aaaa", "s", "1", "mini");
        c.parent = Some("hive @mini/feat".into());
        c.host_unreachable = true;
        let mut projects = ProjectRegistry::default();
        projects.projects.insert(
            "hive".into(),
            serde_json::from_value(serde_json::json!({"emoji": "🐝", "project_root": "/x"}))
                .unwrap(),
        );
        let v = build_conversation_view(&c, &projects);
        assert_eq!(v.host.as_deref(), Some("mini"));
        assert!(v.unreachable);
        assert_eq!(v.project_key, None, "not this machine's project");
        assert_eq!(v.emoji, "🐝", "only the icon is borrowed");
    }
    #[test]
    fn a_freeze_is_refused_when_its_window_holds_another_conversation() {
        let mut other = win("bbb", None, "/b");
        other.window_index = "2".into();
        let active = vec![session("s", false, vec![win("aaa", None, "/a"), other])];
        let refused = |index: &str, id| freeze_target(&active, "s", index, id).unwrap_err();
        // The window still holds it.
        let target = freeze_target(&active, "s", "1", Some("aaa")).unwrap();
        assert_eq!(target.claude_session_id.as_deref(), Some("aaa"));
        assert_eq!(target.cwd, "/a");
        // tmux reused the index: the window now holds someone else.
        let why = refused("2", Some("aaa"));
        assert!(why.contains("is now in window 1 of 's'") && why.contains("nothing was frozen"));
        // ...and the conversation named is gone altogether.
        let why = refused("2", Some("gone"));
        assert!(why.contains("another conversation"), "{why}");
        // The index is free, and the conversation is alive in another window.
        let why = refused("7", Some("bbb"));
        assert!(why.contains("window 2 of 's'"), "{why}");
        // The conversation ended and nothing known holds it: the window at that index
        // may be a shell or a dev server now. Refused, and so is a list not gathered yet.
        let why = refused("7", Some("zzz"));
        assert!(why.contains("no longer holds zzz"), "{why}");
        assert!(freeze_target(&[], "s", "1", Some("aaa")).is_err());
        // A request with no id means the conversation its window holds.
        let target = freeze_target(&active, "s", "2", None).unwrap();
        assert_eq!(target.claude_session_id.as_deref(), Some("bbb"));
        assert!(refused("7", None).contains("nothing was frozen"));
        // Another machine's session of the same name is not this machine's window.
        let mut theirs = session("s", false, vec![win("aaa", None, "/a")]);
        theirs.host = Some("mini".into());
        assert!(freeze_target(&[theirs], "s", "1", Some("aaa")).is_err());
    }
}
