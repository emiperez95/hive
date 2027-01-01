//! Re-rooted conversation model, keyed by the Claude conversation UUID (the
//! `<uuid>.jsonl` basename). Built read-only as a shadow over the existing
//! `state.json` + a disk scan + a `conversations.json` overlay sidecar.
//!
//! This is the model behind the default `hive` TUI (`src/cli/conversations.rs`). It
//! does not write `state.json` — the hook remains the sole writer; the only writable
//! surface here is the overlay sidecar (note / pinned / archived).

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::common::frozen::FrozenState;
use crate::common::persistence::cache_dir;
use crate::common::projects::{expand_tilde, ProjectRegistry};
use crate::common::worktree::WorktreeState;

/// Invariant #1: identity is the Claude session UUID, never a tmux name or path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConversationId(pub String);

impl ConversationId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl From<&str> for ConversationId {
    fn from(s: &str) -> Self {
        ConversationId(s.to_string())
    }
}
impl std::fmt::Display for ConversationId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Invariant #3: "known but not running here" (Closed) is first-class and equals
/// "remote". This axis is ORTHOGONAL to `SessionStatus` (activity) — never overload
/// `SessionStatus`. Frozen is NOT a variant here — it is a facet of Closed (see
/// `Conversation.frozen`), so every "closed == remote" check includes frozen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lifecycle {
    Live,
    Closed,
}

impl Lifecycle {
    /// True only when the conversation is running on THIS host right now.
    pub fn is_actionable_here(&self) -> bool {
        matches!(self, Lifecycle::Live)
    }
    /// True for every "known but not running here" state (== remote). Frozen
    /// sessions are Closed, so they satisfy this too.
    pub fn is_closed_like(&self) -> bool {
        matches!(self, Lifecycle::Closed)
    }
}

/// Invariant #4: "where it runs" — ephemeral, host-local, NULLABLE. None ⇒
/// closed/detached/remote.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmuxPlacement {
    pub session_name: String,
    #[serde(default)]
    pub window_index: String,
    #[serde(default)]
    pub window_name: String,
    #[serde(default)]
    pub pane_id: Option<String>,
}

/// Activity status overlay — wraps the existing hook status enum on a separate
/// axis from `Lifecycle` (never add lifecycle variants to `SessionStatus`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationStatus {
    pub status: crate::ipc::messages::SessionStatus,
    pub needs_attention: bool,
}

/// The hive overlay for a frozen window (== pinned+noted subset of Closed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrozenInfo {
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub pinned: bool,
    /// RFC3339
    pub frozen_at: String,
}

/// The re-rooted base entity. Keyed by `ConversationId` everywhere.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    pub id: ConversationId,
    pub cwd: String,
    pub lifecycle: Lifecycle,
    #[serde(default)]
    pub status: Option<ConversationStatus>,
    /// RFC3339; feeds `Project.last_session = max(..)` and Closed-set bounding.
    #[serde(default)]
    pub last_activity: Option<String>,
    /// When its prompt cache expires; `None` = unknown, or a machine that doesn't say.
    #[serde(default, deserialize_with = "crate::common::cache_warmth::lenient")]
    pub cache: Option<crate::common::cache_warmth::CacheInfo>,
    /// Invariant #4 — placement is optional.
    #[serde(default)]
    pub placement: Option<TmuxPlacement>,
    /// Invariant #2 — logical parent key = `WorktreeState::make_key("{project}","{branch}")`,
    /// NOT a path and NOT a tmux name.
    #[serde(default)]
    pub parent: Option<String>,
    /// Frozen facet: `Some` ⇒ this Closed session is a pinned/noted freeze.
    #[serde(default)]
    pub frozen: Option<FrozenInfo>,
    /// Hive overlay (from the sidecar): free-text note.
    #[serde(default)]
    pub note: String,
    /// Hive overlay: user-pinned (surfaced regardless of recency bounding).
    #[serde(default)]
    pub pinned: bool,
    /// Hive overlay: hidden from default listings (still listed in project detail).
    #[serde(default)]
    pub archived: bool,
    /// Hive overlay: notify even while muted. Mute (global / project / session) is
    /// coarse — this is the per-conversation escape hatch that wins over all three,
    /// so one conversation can still ring while everything else stays silent.
    #[serde(default)]
    pub notify_override: bool,
    /// Hive overlay: why it was archived — free text captured when archiving.
    #[serde(default)]
    pub archive_reason: Option<String>,
    /// Hive overlay: the conversation this was forked from (`hive fork`).
    #[serde(default)]
    pub forked_from: Option<String>,
    /// Hive overlay: when it was archived (RFC3339).
    #[serde(default)]
    pub archived_at: Option<String>,
    /// User-assigned conversation title (from the transcript's `custom-title`).
    #[serde(default)]
    pub title: Option<String>,
    /// CLAUDE_CONFIG_DIR (auth profile) to resume under; None = default `~/.claude`.
    #[serde(default)]
    pub auth_config_dir: Option<String>,
    /// Runtime-only live resource sample (summed over the window's process tree);
    /// 0 for closed conversations. Not persisted, but sent to a machine listing ours.
    #[serde(default)]
    pub cpu: f32,
    #[serde(default)]
    pub mem_kb: u64,
    /// Runtime-only listening TCP ports for this live conversation's process tree;
    /// empty for closed conversations. Not kept in this machine's own state, but sent to
    /// a machine listing ours (and so in its snapshot of us), like `cpu` above.
    #[serde(default)]
    pub ports: Vec<u16>,
    /// Runtime-only process ids of this live conversation's window tree; empty for
    /// closed. Not persisted. Lets the web build the per-process breakdown. Always empty
    /// on a remote row: another machine's pids name unrelated processes here.
    #[serde(default)]
    pub pids: Vec<u32>,
    /// Runtime-only: when Claude last changed this conversation's status (epoch ms),
    /// from its own `sessions/<pid>.json` `statusUpdatedAt`. `None` when Claude has no
    /// record for it. The only first-party answer to "working since when".
    #[serde(default)]
    pub status_since_ms: Option<i64>,
    /// Runtime-only: when the Claude that runs it here started (epoch ms), from the same record.
    #[serde(skip)]
    pub claude_started_ms: Option<i64>,
    /// The machine this conversation lives on, when it is not this one: the name of the
    /// `[[remotes]]` entry that reported it. `None` = here. Set only by
    /// [`ConversationRegistry::merge_remote`]; see [`Conversation::is_remote`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// Runtime-only: foreman holds it now, under this name of its own (`common::foreman`).
    /// Such a row is `Live`, usually with no placement: no window of ours runs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreman: Option<String>,
    /// It was put to sleep (`hive sleep`), then (RFC3339; empty = not recorded): Claude ended
    /// and its window shows a small view of it (`common::asleep`). Such a row is `Live` with a
    /// placement, that of the view, and has no status. With no view (it crashed, or this
    /// machine restarted) it is `Closed`, still with this set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asleep: Option<String>,
    /// Runtime-only: `host` did not answer its last poll, so this row is the last state
    /// that was seen of it. Never set on a local row.
    #[serde(skip)]
    pub host_unreachable: bool,
}

/// `"<session> @<host>"` — the name a remote machine's session goes by on this one.
pub fn remote_session_name(session: &str, host: &str) -> String {
    format!("{session} @{host}")
}

/// The inverse of [`remote_session_name`]: the session's own name on `host`.
pub fn bare_session_name<'a>(listed: &'a str, host: &str) -> &'a str {
    listed.strip_suffix(&format!(" @{host}")).unwrap_or(listed)
}

impl Conversation {
    /// Lives on another machine. Such a row may be `Live` — it is running, there — and it
    /// carries a placement, so every local action that would take either at face value
    /// (kill-window, freeze, resume, fork, stage, the recovery frame, a git probe of its
    /// cwd) must ask this first. As a second line of defence the placement of a remote row
    /// names nothing that exists here (see [`ConversationRegistry::merge_remote`]).
    pub fn is_remote(&self) -> bool {
        self.host.is_some()
    }

    /// The session name this conversation goes by in every local flag set (favorite, mute,
    /// skip, auto-approve) and in every listing. For a remote row that is
    /// `"<session> @<host>"`, which is what its placement already holds.
    pub fn flag_session(&self) -> Option<String> {
        self.placement.as_ref().map(|p| p.session_name.clone())
    }

    /// `"abc12345 runs on pc, not here: <what> it there"` — the one sentence every refused
    /// action on a remote row answers with. `None` for a local conversation.
    pub fn remote_refusal(&self, what: &str) -> Option<String> {
        let host = self.host.as_deref()?;
        let short: String = self.id.as_str().chars().take(8).collect();
        Some(format!("{short} runs on {host}, not here: {what} it there"))
    }

    /// A process runs it on this machine: in a window, or in foreman. Also true of one
    /// that sleeps with its view in a window (`is_asleep`).
    pub fn runs_here(&self) -> bool {
        !self.is_remote() && (self.placement.is_some() || self.foreman.is_some())
    }

    /// `"in foreman: <its name there>"` for one that foreman holds and no window runs.
    pub fn in_foreman(&self) -> Option<String> {
        let key = self.foreman.as_ref().filter(|_| self.placement.is_none())?;
        Some(format!("in foreman: {key}"))
    }

    /// The auth profile it runs under: the `<name>` of `~/.claude-<name>`, or `None` for
    /// the default `~/.claude`.
    pub fn auth_profile(&self) -> Option<&str> {
        Path::new(self.auth_config_dir.as_deref()?)
            .file_name()?
            .to_str()?
            .strip_prefix(".claude-")
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen.is_some()
    }
    /// Put to sleep, with or without its view in a window.
    pub fn is_asleep(&self) -> bool {
        self.asleep.is_some()
    }
    /// True for closed/remote/frozen — "known but not running here".
    pub fn is_known_not_here(&self) -> bool {
        self.lifecycle.is_closed_like()
    }
    pub fn mark_closed(&mut self) {
        self.lifecycle = Lifecycle::Closed;
        self.placement = None; // "where it runs" is gone; identity/cwd/history retained
    }
    pub fn mark_live(&mut self, placement: TmuxPlacement) {
        self.lifecycle = Lifecycle::Live;
        self.placement = Some(placement);
        self.frozen = None;
    }
    /// Freeze == a pinned/noted Closed session (Frozen ⊂ Closed).
    pub fn freeze(&mut self, note: &str) {
        self.lifecycle = Lifecycle::Closed;
        self.placement = None;
        self.frozen = Some(FrozenInfo {
            note: note.to_string(),
            pinned: true,
            frozen_at: chrono::Utc::now().to_rfc3339(),
        });
    }
    pub fn thaw(&mut self) {
        self.lifecycle = Lifecycle::Live;
        self.frozen = None;
    }
}

/// The persisted overlay sidecar (NEW file `~/.hive/cache/conversations.json`; does not
/// repurpose existing state). Same shape/role as `FrozenState` — keyed by UUID.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConversationSidecar {
    #[serde(default)]
    pub conversations: HashMap<String, ConversationOverlay>,
}

/// Only hive's overlay lives here; existence/status come from disk + state.json.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConversationOverlay {
    #[serde(default)]
    pub note: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    /// Notify even while muted — the per-conversation override that beats global,
    /// project and session mute (see `Conversation::notify_override`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notify_override: bool,
    /// Why it was archived, and when — captured at archive time so the project
    /// detail can explain a hidden conversation instead of just dropping it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    /// logical parent key (project/branch), resolved once and cached here
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub frozen_at: Option<String>,
    /// Free-form, multi-line scratchpad — the sidebar's Notes pane. Kept apart from
    /// `note`, which is a one-line label rendered inline on list rows and frozen
    /// cards, where a newline would break the row.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    /// The conversation this one was forked from (`hive fork`). Claude's transcript
    /// keeps no link back — a fork is a copy under a new id — so hive records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    /// The manager conversation this one was spawned by (`hive spawn`) and reports
    /// back to (`hive report`). Written before Claude starts, like `forked_from`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reports_to: Option<String>,
    /// Where and off what it was spawned — what its report measures the work against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawn: Option<SpawnInfo>,
    /// It was started by `hive ask` in a checkout that is NOT its own: the project's, or
    /// a worktree others work in. Its report carries no git facts (they may be someone
    /// else's changes) and `hive close --delete-worktree` refuses for it. Kept apart
    /// from `mode`, which anyone can change.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_checkout: bool,
    /// When it last ran `hive report` (RFC3339). Unset on a spawned conversation
    /// that has gone idle is "idle but unreported" — a Stop hook can't mean finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reported_at: Option<String>,
    /// When it was spawned (RFC3339). A child with no window in its first minutes is
    /// still starting, not ended. On the overlay itself, not inside `spawn`: an older
    /// running hive carries unknown fields through only at this level (`extra`), and
    /// measured, it dropped this one from `spawn` within a second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned_at: Option<String>,
    /// The remote this child runs on (`hive ask <project>@<remote>`). Recorded here so
    /// its manager can count it, read its reports (the relay brings them over ssh) and
    /// answer it. Nothing on this machine runs under this id: never act on it here.
    /// Top-level, like `spawned_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// On a child asked from another machine: how deep its manager is THERE. The chain
    /// above the manager is on that machine, so `reports::depth` adds this, and the
    /// depth limit holds across machines. Top-level, like `remote`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth_above: Option<usize>,
    /// A spawned conversation that ended with no report (RFC3339): closed, exited,
    /// discarded, or found with no window. Its manager was told once, in its inbox;
    /// this is what stops it being told again. Cleared by a later `hive report`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    /// A manager that froze itself to wait for its children (`hive wait`). Present
    /// only while it waits: the wake, and any thaw by hand, removes it. A frozen
    /// conversation WITHOUT this is never woken by a report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<crate::common::reports::Wait>,
    /// `orchestrator` / `coordinator` / `discuss` / `ship` / `task` (`hive mode`). Top-level, like every field
    /// added since `extra`: an older running hive only carries unknown fields through
    /// here. A value this build has no name for reads as none, never as a file that
    /// can't be parsed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_mode"
    )]
    pub mode: Option<crate::common::modes::Mode>,
    /// ON DISK ONLY: a `mode` that builds before it existed can't name (`discuss`,
    /// `coordinator`, `task`).
    /// Such a build fails the whole file on an unknown variant, reads it as empty and
    /// then saves that — every overlay gone — so the value is written here instead,
    /// where that build carries it through `extra` untouched. `load_from` folds it
    /// back into `mode` and `save_to` moves it out, so in memory it is `None` — except
    /// for a value THIS build can't name (a newer build's mode), kept here as it was
    /// read so that a save doesn't erase it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_ext: Option<serde_json::Value>,
    /// The mode whose protocol the hook last injected — what keeps the hook on every
    /// prompt from injecting it again (see `common/modes.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode_injected: Option<String>,
    /// The `--model` a spawned conversation was started with (`hive spawn --model`, or
    /// the project's own flag when that won). Written before Claude starts; shown by
    /// `hive children`. Top-level, like `mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The `--effort` it was started with, the same way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The `--permission-mode` it was started with, then the one it is in: the hook
    /// keeps it current (`note_permission_mode`). A child that freezes itself to ask its
    /// manager something must come back in the same mode: in a lesser one it stops at the
    /// first prompt with nobody looking, and one still planning must not wake up in auto.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// Where this conversation's WORK stands on the board (`/board`), set by hand.
    /// Distinct from `status`, which is what the Claude process is doing right now:
    /// an idle conversation may be done, blocked on someone else, or not started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<Stage>,
    /// When `stage` was last set (RFC3339) — the card's "in this column for 3d".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_at: Option<String>,
    /// What it's waiting on. Asked for when a card moves to Waiting, cleared on
    /// any other move so a stale reason never follows the card around.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_note: Option<String>,
    /// It was put to sleep, and what brings it back (`common::asleep`). Written before its
    /// Claude is ended, removed once Claude runs again. Top-level, so that an older running
    /// hive carries it through `extra`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asleep: Option<crate::common::asleep::Asleep>,
    /// Fields this build doesn't know, carried through a load-modify-save untouched.
    /// A long-running OLDER hive (the autostarted web server rewrites this file to
    /// cache parents) otherwise erases whatever a newer one wrote: measured, a
    /// `reports_to` written by `hive spawn` was gone before the child could report.
    /// This protects every field added from here on; a server older than this line
    /// still has to be restarted once.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// What `hive spawn` (or `hive ask`, whose `base` and `start` are unset) knew when it started a conversation. Recorded then because
/// nothing later can recover it: the transcript's cwd may not be found from another
/// profile, and "the base branch" is a name that keeps moving.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpawnInfo {
    /// The worktree it was started in, or the shared checkout of an asked one.
    pub cwd: String,
    /// The base branch the worktree was created from — the SAME name `wt new` was
    /// given, so the report can't compare against a different default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The commit the worktree started at. Commits are counted from here: `wt new`
    /// may start from the remote's tip rather than the local base, and the base moves
    /// on afterwards, so only the commit says which work is the child's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
}

impl ConversationOverlay {
    /// The conversation is running again, so its card belongs in Now: Waiting and
    /// Later describe parked work. A card already in Now keeps its `stage_at`, the
    /// card's "in this column since".
    pub fn return_to_now(&mut self) {
        if matches!(self.stage, None | Some(Stage::Now)) {
            return;
        }
        self.stage = Some(Stage::Now);
        self.stage_at = Some(chrono::Utc::now().to_rfc3339());
        self.stage_note = None;
    }
}

/// A board column. Unset (`None` on the overlay) reads as `Now` — so a new
/// conversation lands there with no write, and placing one is the only write.
/// The aliases read overlays written when the columns were Todo / Planning /
/// In progress / Blocked; the next save rewrites them under the new names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    #[serde(alias = "todo", alias = "in_progress")]
    Now,
    #[serde(alias = "blocked")]
    Waiting,
    #[serde(alias = "planning")]
    Later,
    Done,
}

impl Stage {
    /// The column's heading.
    pub fn name(self) -> &'static str {
        match self {
            Stage::Now => "Now",
            Stage::Waiting => "Waiting",
            Stage::Later => "Later",
            Stage::Done => "Done",
        }
    }
}

/// An unknown mode (a newer build's) is no mode, not a parse error for the whole file.
pub(crate) fn lenient_mode<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<crate::common::modes::Mode>, D::Error> {
    // Any JSON value: a number or an object there is no mode either.
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(v.as_ref()
        .and_then(|v| v.as_str())
        .and_then(crate::common::modes::Mode::from_wire))
}

/// ` --permission-mode <p> --model <m> --effort <e>` for a `claude --resume` of a
/// conversation started with them (`hive spawn`, `hive ask`): a thawed child must not
/// fall back to the settings default. Empty when it recorded none.
pub fn tier_flags(o: Option<&ConversationOverlay>) -> String {
    let Some(o) = o else { return String::new() };
    let mut out = String::new();
    for (flag, v) in [
        ("--permission-mode", &o.permission_mode),
        ("--model", &o.model),
        ("--effort", &o.effort),
    ] {
        if let Some(v) = v.as_deref().filter(|v| !v.is_empty()) {
            out.push_str(&format!(" {flag} {}", crate::common::tmux::sh_quote(v)));
        }
    }
    out
}

/// The modes the hook may record over the one a conversation was started with, as Claude's
/// hooks name them. (A mode the project's own startup command sets is recorded and
/// replayed as it is.)
const REPLAYED_PERMISSION_MODES: &[&str] = &["plan", "auto", "default", "acceptEdits"];

/// What to record when `now` should replace the recorded mode.
fn permission_mode_change(recorded: Option<&str>, now: &str) -> Option<&'static str> {
    // None recorded: hive did not choose one when it started this conversation, and a
    // resume leaves that to the settings.
    let recorded = recorded.filter(|r| *r != now)?;
    let replayed = REPLAYED_PERMISSION_MODES.iter().find(|m| **m == now);
    match (replayed, recorded, now) {
        (Some(m), ..) => Some(*m),
        // Out of plan mode into one hive won't start a Claude in by itself: the plan was
        // approved, so it must not wake up planning again.
        (None, "plan", "bypassPermissions") => Some("auto"),
        (None, "plan", _) => Some("default"),
        _ => None,
    }
}

/// Run by the hook: conversation `id` is in permission mode `now`. An approved plan moves
/// it from `plan` to the mode the human picked, with no other sign outside Claude.
pub fn note_permission_mode(id: &str, now: &str) {
    let sidecar = ConversationSidecar::load();
    let recorded = sidecar
        .conversations
        .get(id)
        .and_then(|o| o.permission_mode.as_deref());
    if let Some(now) = permission_mode_change(recorded, now).filter(|n| Some(*n) != recorded) {
        if let Err(e) = ConversationSidecar::edit(id, |o| o.permission_mode = Some(now.into())) {
            crate::common::debug::debug_log(&format!("permission mode of {id}: {e}"));
        }
    }
}

impl ConversationSidecar {
    /// Load, apply `f` to one conversation's overlay, and save — dropping the entry
    /// when it ends up all-default so the file doesn't collect empty records.
    /// Load-modify-save on every call, so a write from another surface (TUI, web,
    /// the gather's cached parents) in between is merged rather than undone. Under a
    /// lock: two `hive ask` run in parallel edit within the same millisecond, and the
    /// later save would drop the other child's `reports_to`. A file that can't be read is an
    /// error, and stays as it is.
    pub fn edit(id: &str, f: impl FnOnce(&mut ConversationOverlay)) -> Result<()> {
        let _lock = Self::write_lock();
        let mut sc = Self::load_strict()?;
        f(sc.conversations.entry(id.to_string()).or_default());
        if sc.conversations.get(id) == Some(&ConversationOverlay::default()) {
            sc.conversations.remove(id);
        }
        sc.save()
    }

    /// Held across a load-modify-save of the file.
    pub(crate) fn write_lock() -> Option<std::fs::File> {
        crate::common::persistence::write_lock("conversations.lock")
    }

    /// New derived file `~/.hive/cache/conversations.json`. Never repurposes existing
    /// state (state.json / frozen.json / worktrees.json stay authoritative).
    fn file_path() -> Option<PathBuf> {
        cache_dir().map(|p| p.join("conversations.json"))
    }

    /// Load the overlay from disk. Returns an empty sidecar on any error.
    pub fn load() -> Self {
        match Self::file_path() {
            Some(path) => Self::load_from(&path),
            None => Self::default(),
        }
    }

    /// Injectable load (for tests): missing or corrupt → default, never panics.
    pub fn load_from(path: &Path) -> Self {
        let Ok(content) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let mut sc: Self = serde_json::from_str(&content).unwrap_or_else(|e| {
            crate::common::persistence::warn_unparsed(path, &e);
            Self::default()
        });
        sc.settle_modes();
        sc
    }

    /// The overlay to change and save, or to decide by that a record is not there: an error
    /// when the file is there and can't be read (`persistence::read_to_change`).
    pub fn load_strict() -> Result<Self> {
        let mut sc: Self = crate::common::persistence::read_json_to_change(Self::file_path())?;
        sc.settle_modes();
        Ok(sc)
    }

    /// A mode that older builds can't name is written as `mode_ext`: back to `mode`.
    fn settle_modes(&mut self) {
        for o in self.conversations.values_mut() {
            // `mode` wins when both are set (an older build wrote it later).
            let named = o
                .mode_ext
                .as_ref()
                .and_then(|v| v.as_str())
                .and_then(crate::common::modes::Mode::from_wire);
            if named.is_some() || o.mode.is_some() {
                o.mode_ext = None;
            }
            o.mode = o.mode.or(named);
        }
    }

    /// Save atomically (write .tmp, rename), cloning the `FrozenState` idiom.
    pub fn save(&self) -> Result<()> {
        let path = Self::file_path().ok_or_else(|| anyhow!("Cannot determine cache directory"))?;
        self.save_to(&path)
    }

    /// Injectable save (for tests).
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A mode older builds can't name goes to `mode_ext` (see the field).
        let mut disk = self.clone();
        for o in disk.conversations.values_mut() {
            if o.mode.is_some_and(|m| !m.read_by_older_builds()) {
                o.mode_ext = o.mode.take().map(|m| m.name().into());
            }
        }
        let content = serde_json::to_string_pretty(&disk)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &content)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    /// Whether this conversation opted out of mute. Read by the hook notifier, which
    /// knows the conversation UUID (it *is* the hook's `session_id`) but never builds
    /// a registry — so the sidecar is consulted directly.
    pub fn notify_override(&self, id: &str) -> bool {
        self.conversations
            .get(id)
            .map(|o| o.notify_override)
            .unwrap_or(false)
    }
}

/// The in-memory joined view: every known `Conversation` keyed by its UUID.
/// Built READ-ONLY from the existing hook state (status), a disk scan
/// (existence — the source of truth for Closed/remote sessions), the live tmux
/// placements (the SOLE Live-vs-Closed discriminator), and the overlay sidecar.
/// I/O-free — all inputs are pre-loaded — so it is unit-testable without tmux.
#[derive(Debug, Clone, Default)]
pub struct ConversationRegistry {
    pub conversations: HashMap<String, Conversation>,
    /// `(id, parent)` pairs this gather established or refined, waiting to be written to the
    /// overlay. The gather only records them — it stays read-only, since one-shot commands
    /// call it too — and `conversations::persist_parents` writes them from the long-running
    /// loops. Empty in the steady state: a parent is persisted once, not every refresh.
    pub pending_parents: Vec<(String, String)>,
    /// Live conversations with no transcript yet: a Claude that has just started writes it
    /// at the first prompt. They have a row, and nothing that could be resumed.
    pub unwritten: std::collections::HashSet<String>,
    /// The tmux listing the placements were read from: every session here except hive's own,
    /// with or without a Claude. Kept so that the session view of one refresh
    /// (`serve::server::gather_active_views`) does not list tmux a second time, and cannot
    /// disagree with the placements. Never another machine's sessions.
    pub tmux_sessions: Vec<crate::common::types::TmuxSession>,
}

impl ConversationRegistry {
    /// Fold another machine's conversations in as rows of `host`.
    ///
    /// - **Only that machine's own rows are taken.** One that already carries a `host` is a
    ///   third machine's, passed on by a build that should not have: dropped. This, with
    ///   the export never containing a remote row, is what lets two machines list each
    ///   other without a row travelling in a circle.
    /// - **Running and frozen rows always; closed ones while they are recent**
    ///   (`closed_days` since the last activity). The reporting machine applies the same
    ///   bound before sending; it is applied again here because an older build sends its
    ///   whole registry.
    /// - **A conversation running HERE wins over a claim for the same id**, and one frozen
    ///   here wins over a remote that merely has it closed: the same transcript can be on
    ///   two disks (a copied project). A plain closed local copy yields.
    /// - **Nothing in the row names anything local.** The session becomes
    ///   `"<session> @<host>"`, the pane id `"<pane>@<host>"`, the parent
    ///   `"<project> @<host>[/<branch>]"`, and the pids are dropped. So flags, groups and
    ///   lookups keyed by any of them cannot collide with a local session, pane or project
    ///   of the same name, and a local tmux command aimed at such a placement finds
    ///   nothing rather than the wrong window.
    /// - `unreachable` marks every row taken as the last state seen of a silent machine.
    pub fn merge_remote(
        &mut self,
        host: &str,
        remote: Vec<Conversation>,
        unreachable: bool,
        closed_days: i64,
        now: DateTime<Utc>,
    ) {
        for mut c in remote {
            if c.host.is_some() || !is_plain_id(c.id.as_str()) {
                continue;
            }
            let running = c.lifecycle.is_actionable_here() && c.placement.is_some();
            if !running {
                // "Live" with nowhere to run is not a state: list it as closed.
                c.mark_closed();
            }
            // A closed row no project claims, that nobody pinned or froze, is not listed.
            // In practice it is a one-shot headless run (`claude -p` from a scratch
            // directory): 660 of one server's 667 rows on 2026-12-15. A build that
            // knows `headless` no longer reports those, but an older one sends its
            // whole registry and the row carries no marker, so this is judged here.
            if !running && !c.is_frozen() && !c.pinned && c.parent.is_none() {
                continue;
            }
            if !running && !c.is_frozen() {
                let recent = c
                    .last_activity
                    .as_deref()
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .is_some_and(|t| (now - t.with_timezone(&Utc)).num_days() <= closed_days);
                if !recent {
                    continue;
                }
            }
            if let Some(local) = self.conversations.get(c.id.as_str()) {
                if !local.is_remote()
                    && (local.lifecycle.is_actionable_here() || (local.is_frozen() && !running))
                {
                    continue;
                }
            }
            if let Some(p) = c.placement.as_mut() {
                p.session_name = remote_session_name(&p.session_name, host);
                p.pane_id = p
                    .pane_id
                    .take()
                    .filter(|id| !id.is_empty())
                    .map(|id| format!("{id}@{host}"));
            }
            // A row with no project still gets a group of its own: this machine's
            // "(unassigned)" bucket is for this machine's strays.
            c.parent = Some(match c.parent.take() {
                Some(p) => match p.split_once('/') {
                    Some((project, branch)) => format!("{project} @{host}/{branch}"),
                    None => format!("{p} @{host}"),
                },
                None => format!("(unassigned) @{host}"),
            });
            c.pids.clear();
            c.host = Some(host.to_string());
            c.host_unreachable = unreachable;
            self.conversations.insert(c.id.as_str().to_string(), c);
        }
    }

    /// Leave out one-shot headless runs (`claude -p`, SDK calls — `headless` ids, from
    /// the scan): each leaves a transcript, and an automation calling Claude once per
    /// decision leaves hundreds, none of which is a conversation to resume.
    ///
    /// One is kept when it is running in a window right now, frozen, or carries
    /// anything in its overlay besides the cached `parent` (a pin, a note, a stage, a
    /// link to a manager…) — the gather writes the parent itself, so that alone is not
    /// someone having touched it. Run after `apply_frozen`.
    pub fn drop_headless(
        &mut self,
        headless: &std::collections::HashSet<&str>,
        sidecar: &ConversationSidecar,
    ) {
        self.conversations.retain(|id, c| {
            if !headless.contains(id.as_str()) || c.lifecycle.is_actionable_here() || c.is_frozen()
            {
                return true;
            }
            sidecar
                .conversations
                .get(id)
                .is_some_and(|o| !o.only_cached_parent())
        });
    }

    pub fn from_shadow(
        hook: &crate::ipc::messages::HookState,
        disk_ids: &[String],
        live_placements: &HashMap<String, TmuxPlacement>,
        sidecar: &ConversationSidecar,
    ) -> Self {
        use std::collections::BTreeSet;
        // Union of every id we know about: hook status entries + on-disk transcripts + the
        // live windows, since a Claude that just started has neither of the first two.
        let mut ids: BTreeSet<&str> = BTreeSet::new();
        for k in live_placements.keys() {
            ids.insert(k.as_str());
        }
        for k in hook.sessions.keys() {
            ids.insert(k.as_str());
        }
        for d in disk_ids {
            ids.insert(d.as_str());
        }

        let mut conversations = HashMap::new();
        for id in ids {
            let hook_entry = hook.sessions.get(id);
            // Single liveness rule: Live iff a live placement exists for this id.
            let placement = live_placements.get(id).cloned();
            let lifecycle = if placement.is_some() {
                Lifecycle::Live
            } else {
                Lifecycle::Closed
            };
            let status = hook_entry.map(|e| ConversationStatus {
                status: e.status.clone(),
                needs_attention: e.needs_attention,
            });
            let cwd = hook_entry.map(|e| e.cwd.clone()).unwrap_or_default();
            let last_activity = hook_entry.and_then(|e| e.last_activity.clone());
            // Overlay from the sidecar: parent (authoritative), note, pinned, archived.
            let overlay = sidecar.conversations.get(id);
            let parent = overlay.and_then(|o| o.parent.clone());
            let note = overlay.map(|o| o.note.clone()).unwrap_or_default();
            let pinned = overlay.map(|o| o.pinned).unwrap_or(false);
            let archived = overlay.map(|o| o.archived).unwrap_or(false);
            let notify_override = overlay.map(|o| o.notify_override).unwrap_or(false);
            let archive_reason = overlay.and_then(|o| o.archive_reason.clone());
            let forked_from = overlay.and_then(|o| o.forked_from.clone());
            let archived_at = overlay.and_then(|o| o.archived_at.clone());
            conversations.insert(
                id.to_string(),
                Conversation {
                    id: ConversationId::from(id),
                    cwd,
                    lifecycle,
                    status,
                    last_activity,
                    placement,
                    parent,
                    frozen: None,
                    note,
                    pinned,
                    archived,
                    notify_override,
                    archive_reason,
                    forked_from,
                    archived_at,
                    title: None,
                    auth_config_dir: None,
                    cpu: 0.0,
                    mem_kb: 0,
                    ports: Vec::new(),
                    pids: Vec::new(),
                    status_since_ms: None,
                    claude_started_ms: None,
                    foreman: None,
                    asleep: None,
                    cache: None,
                    host: None,
                    host_unreachable: false,
                },
            );
        }
        ConversationRegistry {
            conversations,
            pending_parents: Vec::new(),
            unwritten: Default::default(),
            tmux_sessions: Vec::new(),
        }
    }

    /// Surface every frozen window from a `FrozenState`. Freeze == a pinned, noted
    /// subset of Closed. An entry that matches a known Closed conversation overlays
    /// its frozen facet; an entry we don't otherwise know — a legacy composite
    /// `session#window` key with no conversation id, or one whose transcript is
    /// gone — is added as a SYNTHETIC frozen conversation so it's still listed and
    /// thawable. Synthetic rows may be keyed by the composite key rather than a
    /// UUID; thaw goes through `frozen::thaw_window`, which handles both. A live
    /// conversation is never marked frozen (a stale entry for something now
    /// running isn't "frozen").
    pub fn apply_frozen(&mut self, frozen: &FrozenState) {
        for entry in frozen.frozen.values() {
            let key = entry.key();
            let info = FrozenInfo {
                note: entry.note.clone(),
                pinned: true,
                frozen_at: entry.frozen_at.clone(),
            };
            match self.conversations.get_mut(&key) {
                Some(c) => {
                    if c.lifecycle.is_closed_like() {
                        c.frozen = Some(info);
                    }
                }
                None => {
                    let title = (!entry.window_name.is_empty()).then(|| entry.window_name.clone());
                    self.conversations.insert(
                        key.clone(),
                        Conversation {
                            id: ConversationId(key),
                            cwd: entry.cwd.clone(),
                            lifecycle: Lifecycle::Closed,
                            status: None,
                            last_activity: Some(entry.frozen_at.clone()),
                            placement: None,
                            parent: None,
                            frozen: Some(info),
                            note: String::new(),
                            pinned: false,
                            archived: false,
                            notify_override: false,
                            archive_reason: None,
                            forked_from: None,
                            archived_at: None,
                            title,
                            auth_config_dir: entry.claude_config_dir.clone(),
                            cpu: 0.0,
                            mem_kb: 0,
                            ports: Vec::new(),
                            pids: Vec::new(),
                            status_since_ms: None,
                            claude_started_ms: None,
                            foreman: None,
                            asleep: None,
                            cache: None,
                            host: None,
                            host_unreachable: false,
                        },
                    );
                }
            }
        }
    }
}

impl ConversationOverlay {
    /// Nothing here but the `parent` the gather caches by itself — so nobody (a person,
    /// `hive spawn`, the board) has touched this conversation. Every other field counts
    /// as touched, unknown ones in `extra` included: the wrong direction is then "a
    /// headless run is still listed" (`drop_headless`). Adding a field that hive writes
    /// on its own for EVERY conversation? Exempt it here, or those runs all come back.
    pub fn only_cached_parent(&self) -> bool {
        *self
            == ConversationOverlay {
                parent: self.parent.clone(),
                ..Default::default()
            }
    }
}

// ── Increment 3: parent resolution (host-local best-effort) + bounding + cache ──

/// Number of leading path components of `candidate` that match `cwd`, IF
/// `candidate` is a full component-wise prefix of `cwd`; else `None`. Component-
/// wise (not raw `starts_with`) so `/home/u/hive` does NOT match `/home/u/hivefoo`.
fn component_prefix_len(cwd: &Path, candidate: &Path) -> Option<usize> {
    let mut cwd_it = cwd.components();
    let mut matched = 0usize;
    for cand in candidate.components() {
        match cwd_it.next() {
            Some(w) if w == cand => matched += 1,
            _ => return None,
        }
    }
    Some(matched)
}

/// The directory that defines where a conversation LIVES — what its parent is resolved from
/// and what a restore reopens it in.
///
/// That is the transcript's launch directory (the first `cwd` Claude stamped, and the dir it
/// files the transcript under), not the cwd the latest hook reported. The hook cwd is where
/// the conversation's process happens to be *right now*, and it drifts. Usually harmlessly —
/// a `cd api/` stays inside the same worktree — but not always: a background Workflow runs in
/// a Claude-managed agent worktree (`<main checkout>/.claude/worktrees/wf_*`), and the
/// harness stamps that path on the conversation's hook events and on its
/// `<task-notification>`. That path sits under the MAIN checkout, so longest-prefix matching
/// re-homed a `worktrees/avateen/test-harness` conversation into main `avateen`, and recovery
/// restored it there.
///
/// Falls back to the hook cwd only for a transcript with no cwd yet (a brand-new conversation).
pub fn home_cwd<'a>(hook_cwd: &'a str, launch_cwd: Option<&'a str>) -> &'a str {
    match launch_cwd {
        Some(launch) if !launch.is_empty() => launch,
        _ => hook_cwd,
    }
}

/// Resolve a cwd to its logical parent key (Invariant #2) by longest component-
/// wise path prefix: the deepest matching worktree wins, else the project root,
/// else `None` (a foreign/remote cwd must not false-match). Host-local best-effort.
pub fn resolve_parent(
    cwd: &str,
    worktrees: &WorktreeState,
    projects: &ProjectRegistry,
) -> Option<String> {
    let cwd_path = expand_tilde(cwd);
    // Each candidate is (prefix_len, is_worktree, key). The winner is the DETERMINISTIC
    // max over that tuple: longest path prefix, then a worktree beats a project at
    // equal length (more specific), then key breaks any remaining tie. Without the
    // is_worktree + key ordering, two worktrees whose paths collide (stale
    // worktrees.json entries at the same dir) would resolve by HashMap iteration
    // order — flipping a conversation between groups run to run.
    let mut candidates: Vec<(usize, bool, String)> = Vec::new();
    for (key, config) in &projects.projects {
        if let Some(len) = component_prefix_len(&cwd_path, &expand_tilde(&config.project_root)) {
            candidates.push((len, false, key.clone()));
        }
    }
    for entry in worktrees.worktrees.values() {
        if let Some(len) = component_prefix_len(&cwd_path, &expand_tilde(&entry.path)) {
            candidates.push((
                len,
                true,
                WorktreeState::make_key(&entry.project_key, &entry.branch),
            ));
        }
    }
    candidates
        .into_iter()
        .max_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        })
        .map(|(_, _, key)| key)
}

/// Resolve a cwd to the tmux session name of the parent that OWNS it: the registered
/// worktree's session name (authoritative — a `post-copy` hook may have renamed it),
/// else the project's derived session name. `None` for a cwd no parent claims.
///
/// This answers "where does work in this directory belong?", which is a different
/// question from "where was this window running?" — a pane can sit in one worktree's
/// session with its shell cwd in another. Callers restoring work (see
/// [`crate::common::frozen::restore_session_name`]) want ownership, not the last
/// observed placement.
pub fn resolve_parent_session_name(
    cwd: &str,
    worktrees: &WorktreeState,
    projects: &ProjectRegistry,
) -> Option<String> {
    let key = resolve_parent(cwd, worktrees, projects)?;
    // Worktrees first: a worktree key (`project/branch`) can't collide with a project
    // key, and its stored session_name outranks anything we could rebuild.
    if let Some(entry) = worktrees.worktrees.get(&key) {
        return Some(entry.session_name.clone());
    }
    projects
        .projects
        .get(&key)
        .map(|config| ProjectRegistry::session_name(&key, config))
}

/// A conversation's parent, settled against the one it was last persisted with.
#[derive(Debug, PartialEq)]
pub struct SettledParent {
    /// The parent to use for this gather.
    pub parent: Option<String>,
    /// A parent to write back to the overlay — set only when this settle established one
    /// for the first time, replaced a dead one, or refined one.
    pub persist: Option<String>,
}

/// Settle a conversation's parent so that, once known, it is **never re-derived from a
/// shifting cwd**.
///
/// - `persisted` — the parent cached in the overlay, if any.
/// - `from_launch` — the parent the transcript's LAUNCH dir resolves to (stable per
///   conversation; see [`home_cwd`]).
/// - `from_hook` — the parent the hook cwd resolves to, used only when the transcript has no
///   cwd yet (a brand-new conversation).
/// - `registered` — whether a project or worktree key is still registered.
///
/// Rules, each for a reason:
///
/// 1. **A cached parent wins while its owner is still registered.** Nothing about the cwd
///    can move it: not a hook reporting a background Workflow's agent worktree, not a parser
///    change that reads a different first cwd, not a newly registered project whose root
///    happens to contain the launch dir.
/// 2. **…except to refine it into its own worktree.** A cached `avateen` whose launch dir now
///    resolves to `avateen/test-harness` upgrades — that's a worktree registered after the
///    conversation was first seen, not a re-homing. A different project never takes over.
/// 3. **A cached parent whose owner is gone is ignored.** Otherwise a pruned worktree's
///    conversations would keep a parent forever, and `should_surface_closed` exempts anything
///    parented from the age bound — they would never age out.
/// 4. **Only a launch-dir resolution is ever persisted.** The hook-cwd fallback is used for
///    this gather but not cached: caching it would make a transient cwd permanent, which is
///    exactly the bug this guards against.
pub fn settle_parent(
    persisted: Option<&str>,
    from_launch: Option<&str>,
    from_hook: Option<&str>,
    registered: impl Fn(&str) -> bool,
) -> SettledParent {
    if let Some(p) = persisted.filter(|p| registered(p)) {
        let refines =
            from_launch.filter(|r| r.strip_prefix(p).is_some_and(|rest| rest.starts_with('/')));
        return match refines {
            Some(r) => SettledParent {
                parent: Some(r.to_string()),
                persist: Some(r.to_string()),
            },
            None => SettledParent {
                parent: Some(p.to_string()),
                persist: None,
            },
        };
    }
    match from_launch {
        Some(r) => SettledParent {
            parent: Some(r.to_string()),
            persist: Some(r.to_string()),
        },
        None => SettledParent {
            parent: from_hook.map(str::to_string),
            persist: None,
        },
    }
}

/// What another machine sends as a conversation id is data: it becomes a map key and is
/// compared with local ids, and it is sent back in requests (thaw, resume). Claude's ids are
/// UUIDs; a legacy composite key (`session#window`) is not one and is not taken.
pub fn is_plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Policy bounding which Closed sessions to surface (the on-disk set is unbounded).
pub struct BoundingCfg {
    pub max_age_days: i64,
}

/// Surface a Closed session iff it is recently active OR it has a resolved parent
/// OR it is pinned OR it is a pinned freeze. Keeps the Closed list bounded.
///
/// Archiving is deliberately NOT a bound: an archived conversation stays in the
/// registry so its project's detail screen can still list it (with the reason it
/// was archived). Hiding it from the default listings is a DISPLAY decision made
/// by each consumer — see `build_browse` and the web's conversation views.
pub fn should_surface_closed(
    session: &Conversation,
    now: DateTime<Utc>,
    cfg: &BoundingCfg,
) -> bool {
    let recent = match &session.last_activity {
        Some(ts) => match DateTime::parse_from_rfc3339(ts) {
            Ok(dt) => (now - dt.with_timezone(&Utc)).num_days() <= cfg.max_age_days,
            Err(_) => false,
        },
        None => false,
    };
    recent
        || session.parent.is_some()
        || session.pinned
        || session.asleep.is_some()
        || session.frozen.as_ref().is_some_and(|f| f.pinned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::messages::{HookState, SessionState, SessionStatus};

    #[test]
    fn the_permission_mode_follows_the_conversation() {
        let change = permission_mode_change;
        assert_eq!(change(Some("plan"), "auto"), Some("auto"));
        assert_eq!(change(Some("plan"), "default"), Some("default"));
        assert_eq!(change(Some("auto"), "plan"), Some("plan"));
        assert_eq!(change(Some("plan"), "plan"), None);
        // Left plan for a mode hive won't replay: never back to planning.
        assert_eq!(change(Some("plan"), "bypassPermissions"), Some("auto"));
        assert_eq!(change(Some("plan"), "dontAsk"), Some("default"));
        assert_eq!(change(Some("auto"), "bypassPermissions"), None);
        // Not one hive started in a mode: left to the settings.
        assert_eq!(change(None, "auto"), None);
    }

    #[test]
    fn a_resume_replays_the_model_and_effort_it_was_started_with() {
        assert_eq!(tier_flags(None), "");
        assert_eq!(tier_flags(Some(&ConversationOverlay::default())), "");
        let o = ConversationOverlay {
            model: Some("fable".into()),
            effort: Some("low".into()),
            ..Default::default()
        };
        assert_eq!(tier_flags(Some(&o)), " --model 'fable' --effort 'low'");
        let auto = ConversationOverlay {
            permission_mode: Some("auto".into()),
            ..o.clone()
        };
        assert_eq!(
            tier_flags(Some(&auto)),
            " --permission-mode 'auto' --model 'fable' --effort 'low'"
        );
        let cmd = format!(
            "claude{} --resume 38139292-442c-47ff-8169-51a81aae73fa",
            tier_flags(Some(&o))
        );
        assert_eq!(
            crate::common::process::parse_resume_id(&cmd).as_deref(),
            Some("38139292-442c-47ff-8169-51a81aae73fa")
        );
    }

    #[test]
    fn return_to_now_moves_a_parked_card_and_drops_its_reason() {
        for parked in [Stage::Waiting, Stage::Later, Stage::Done] {
            let mut o = ConversationOverlay {
                stage: Some(parked),
                stage_at: Some("2026-01-01T00:00:00+00:00".into()),
                stage_note: Some("creds".into()),
                ..Default::default()
            };
            o.return_to_now();
            assert_eq!(o.stage, Some(Stage::Now));
            assert_ne!(o.stage_at.as_deref(), Some("2026-01-01T00:00:00+00:00"));
            assert_eq!(o.stage_note, None);
        }
    }

    #[test]
    fn return_to_now_leaves_a_card_already_in_now_untouched() {
        let mut unset = ConversationOverlay::default();
        unset.return_to_now();
        assert_eq!(unset, ConversationOverlay::default());

        let in_now = ConversationOverlay {
            stage: Some(Stage::Now),
            stage_at: Some("2026-01-01T00:00:00+00:00".into()),
            ..Default::default()
        };
        let mut o = in_now.clone();
        o.return_to_now();
        assert_eq!(o, in_now);
    }

    /// The launch dir wins over whatever the latest hook reported; the hook cwd only fills in
    /// for a transcript that has no cwd yet.
    #[test]
    fn home_cwd_prefers_the_launch_dir_over_the_drifting_hook_cwd() {
        let wf = "/u/Projects/avateen/.claude/worktrees/wf_f6a1f785-126-1";
        let launch = "/u/Projects/worktrees/avateen/test-harness";
        assert_eq!(home_cwd(wf, Some(launch)), launch);
        assert_eq!(
            home_cwd(wf, None),
            wf,
            "new conversation: nothing better to use"
        );
        assert_eq!(
            home_cwd(wf, Some("")),
            wf,
            "an empty launch cwd is no answer"
        );
    }

    fn sample(id: &str) -> Conversation {
        Conversation {
            id: ConversationId::from(id),
            cwd: "/home/u/hive".to_string(),
            lifecycle: Lifecycle::Live,
            status: Some(ConversationStatus {
                status: SessionStatus::Working,
                needs_attention: false,
            }),
            last_activity: Some("2026-07-01T00:00:00Z".to_string()),
            placement: Some(TmuxPlacement {
                session_name: "🐝 hive".to_string(),
                window_index: "0".to_string(),
                window_name: "claude".to_string(),
                pane_id: Some("%1".to_string()),
            }),
            parent: Some("hive".to_string()),
            frozen: None,
            note: String::new(),
            pinned: false,
            archived: false,
            notify_override: false,
            archive_reason: None,
            forked_from: None,
            archived_at: None,
            title: None,
            auth_config_dir: None,
            cpu: 0.0,
            mem_kb: 0,
            ports: Vec::new(),
            pids: Vec::new(),
            status_since_ms: None,
            claude_started_ms: None,
            foreman: None,
            asleep: None,
            cache: None,
            host: None,
            host_unreachable: false,
        }
    }

    #[test]
    fn test_claude_session_id_roundtrip() {
        let id = ConversationId::from("abc-123");
        assert_eq!(id.as_str(), "abc-123");
        assert_eq!(id.to_string(), "abc-123");
        // transparent newtype serializes as a bare JSON string
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"abc-123\"");
        let back: ConversationId = serde_json::from_str("\"abc-123\"").unwrap();
        assert_eq!(back, id);
    }

    #[test]
    fn test_lifecycle_serde_both_variants() {
        for lc in [Lifecycle::Live, Lifecycle::Closed] {
            let s = serde_json::to_string(&lc).unwrap();
            let back: Lifecycle = serde_json::from_str(&s).unwrap();
            assert_eq!(lc, back);
        }
    }

    #[test]
    fn test_lifecycle_helpers() {
        assert!(Lifecycle::Live.is_actionable_here());
        assert!(!Lifecycle::Live.is_closed_like());
        assert!(Lifecycle::Closed.is_closed_like());
        assert!(!Lifecycle::Closed.is_actionable_here());
    }

    #[test]
    fn test_claude_session_serde_roundtrip() {
        let s = sample("abc-123");
        let json = serde_json::to_string(&s).unwrap();
        let back: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn test_claude_session_minimal_serde() {
        let mut s = sample("closed-1");
        s.status = None;
        s.placement = None;
        s.parent = None;
        s.frozen = None;
        s.lifecycle = Lifecycle::Closed;
        let json = serde_json::to_string(&s).unwrap();
        let back: Conversation = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn test_mark_closed_keeps_record() {
        let mut s = sample("abc-123");
        s.mark_closed();
        assert_eq!(s.lifecycle, Lifecycle::Closed);
        assert_eq!(s.placement, None);
        // identity / cwd / history retained (keep-record contract)
        assert_eq!(s.id, ConversationId::from("abc-123"));
        assert_eq!(s.cwd, "/home/u/hive");
        assert_eq!(s.last_activity.as_deref(), Some("2026-07-01T00:00:00Z"));
    }

    #[test]
    fn test_mark_live_sets_placement() {
        let mut s = sample("abc-123");
        s.mark_closed();
        let p = TmuxPlacement {
            session_name: "🐝 hive".to_string(),
            window_index: "1".to_string(),
            window_name: "claude".to_string(),
            pane_id: None,
        };
        s.mark_live(p.clone());
        assert_eq!(s.lifecycle, Lifecycle::Live);
        assert_eq!(s.placement, Some(p));
        assert_eq!(s.frozen, None);
    }

    #[test]
    fn test_freeze_is_closed_facet() {
        let mut s = sample("abc-123");
        s.freeze("postpone the refactor");
        assert_eq!(s.lifecycle, Lifecycle::Closed); // Frozen ⊂ Closed
        assert!(s.is_frozen());
        assert!(s.is_known_not_here());
        assert_eq!(s.placement, None);
        let f = s.frozen.unwrap();
        assert!(f.pinned);
        assert_eq!(f.note, "postpone the refactor");
        assert!(!f.frozen_at.is_empty());
    }

    #[test]
    fn test_thaw_restores_live() {
        let mut s = sample("abc-123");
        s.freeze("later");
        s.thaw();
        assert_eq!(s.lifecycle, Lifecycle::Live);
        assert_eq!(s.frozen, None);
    }

    #[test]
    fn test_sidecar_default_empty() {
        let sc = ConversationSidecar::default();
        assert_eq!(
            serde_json::to_string(&sc).unwrap(),
            r#"{"conversations":{}}"#
        );
    }

    #[test]
    fn test_sidecar_serde_roundtrip() {
        let mut sc = ConversationSidecar::default();
        sc.conversations.insert(
            "abc-123".to_string(),
            ConversationOverlay {
                note: "wip".to_string(),
                pinned: true,
                archived: false,
                notify_override: false,
                archive_reason: None,
                forked_from: None,
                archived_at: None,
                parent: Some("hive/CSD-1".to_string()),
                frozen_at: Some("2026-07-01T00:00:00Z".to_string()),
                notes: "line one\nline two".to_string(),
                ..Default::default()
            },
        );
        let json = serde_json::to_string(&sc).unwrap();
        let back: ConversationSidecar = serde_json::from_str(&json).unwrap();
        assert_eq!(back.conversations.len(), 1);
        assert_eq!(back.conversations["abc-123"].notes, "line one\nline two");
        assert_eq!(
            back.conversations["abc-123"].parent.as_deref(),
            Some("hive/CSD-1")
        );
    }

    #[test]
    fn test_sidecar_entry_backward_compat() {
        // A legacy-shaped overlay entry with only `note`; all other fields absent.
        let legacy = r#"{"note":"just a note"}"#;
        let ov: ConversationOverlay = serde_json::from_str(legacy).unwrap();
        assert_eq!(ov.note, "just a note");
        assert!(!ov.pinned); // #[serde(default)]
        assert!(!ov.archived);
        assert_eq!(ov.parent, None);
        assert_eq!(ov.frozen_at, None);
    }

    // ---- Increment 1: from_shadow left-join + single liveness rule + coexistence ----

    fn state_entry(id: &str, cwd: &str, status: SessionStatus) -> SessionState {
        SessionState {
            session_id: id.to_string(),
            cwd: cwd.to_string(),
            status,
            needs_attention: false,
            last_activity: None,
            tmux_pane: None,
        }
    }

    fn placement(name: &str) -> TmuxPlacement {
        TmuxPlacement {
            session_name: name.to_string(),
            window_index: "0".to_string(),
            window_name: "claude".to_string(),
            pane_id: Some("%1".to_string()),
        }
    }

    /// A Claude that just started: a window, and neither a hook entry nor a transcript.
    #[test]
    fn a_live_window_known_from_nowhere_else_still_has_a_row() {
        let mut placements = HashMap::new();
        placements.insert("new".to_string(), placement("🐝 hive"));
        let reg = ConversationRegistry::from_shadow(
            &HookState::default(),
            &[],
            &placements,
            &ConversationSidecar::default(),
        );
        let c = &reg.conversations["new"];
        assert_eq!(c.lifecycle, Lifecycle::Live);
        assert!(c.placement.is_some() && c.cwd.is_empty() && c.title.is_none());
        assert_eq!(reg.conversations.len(), 1);
    }

    #[test]
    fn test_live_iff_placement_present() {
        let mut hook = HookState::default();
        hook.sessions.insert(
            "abc".to_string(),
            state_entry("abc", "/x", SessionStatus::Working),
        );

        // Same hook entry, WITH a live placement → Live.
        let mut placements = HashMap::new();
        placements.insert("abc".to_string(), placement("🐝 hive"));
        let reg = ConversationRegistry::from_shadow(
            &hook,
            &[],
            &placements,
            &ConversationSidecar::default(),
        );
        assert_eq!(reg.conversations["abc"].lifecycle, Lifecycle::Live);
        assert!(reg.conversations["abc"].placement.is_some());

        // Same hook entry, WITHOUT a placement → Closed. (the sole discriminator)
        let reg2 = ConversationRegistry::from_shadow(
            &hook,
            &[],
            &HashMap::new(),
            &ConversationSidecar::default(),
        );
        assert_eq!(reg2.conversations["abc"].lifecycle, Lifecycle::Closed);
        assert_eq!(reg2.conversations["abc"].placement, None);
    }

    #[test]
    fn test_disk_only_session_is_closed() {
        // A conversation known only from a disk scan (no hook entry, no placement)
        // is Closed with no status — this is exactly the "remote session" shape (I3).
        let hook = HookState::default();
        let disk = vec!["disk-only".to_string()];
        let reg = ConversationRegistry::from_shadow(
            &hook,
            &disk,
            &HashMap::new(),
            &ConversationSidecar::default(),
        );
        let s = &reg.conversations["disk-only"];
        assert_eq!(s.lifecycle, Lifecycle::Closed);
        assert!(s.status.is_none());
        assert_eq!(s.placement, None);
    }

    #[test]
    fn test_hook_and_disk_left_join() {
        let mut hook = HookState::default();
        hook.sessions.insert(
            "both".to_string(),
            state_entry("both", "/x", SessionStatus::Waiting),
        );
        let disk = vec!["both".to_string()];
        let reg = ConversationRegistry::from_shadow(
            &hook,
            &disk,
            &HashMap::new(),
            &ConversationSidecar::default(),
        );
        assert_eq!(reg.conversations.len(), 1); // present in both → one row, no duplicate
        let s = &reg.conversations["both"];
        assert!(s.status.is_some()); // status from the hook side
        assert_eq!(s.cwd, "/x");
    }

    #[test]
    fn test_old_format_state_json_deserializes() {
        // The EXACT current on-disk schema written by the installed hook binary.
        // Safe-direction coexistence: old state.json must build the new model.
        let json = r#"{"sessions":{"abc-123":{"session_id":"abc-123","cwd":"/x","status":"Working","needs_attention":false,"last_activity":"2026-07-01T00:00:00Z","tmux_pane":"%1"}}}"#;
        let hook: HookState = serde_json::from_str(json).unwrap();
        let reg = ConversationRegistry::from_shadow(
            &hook,
            &[],
            &HashMap::new(),
            &ConversationSidecar::default(),
        );
        let s = &reg.conversations["abc-123"];
        assert_eq!(s.cwd, "/x");
        assert_eq!(s.lifecycle, Lifecycle::Closed); // no live placement supplied
        assert_eq!(s.status.as_ref().unwrap().status, SessionStatus::Working);
        assert_eq!(s.last_activity.as_deref(), Some("2026-07-01T00:00:00Z"));
    }

    #[test]
    fn test_new_state_json_still_reads_under_hookstate() {
        // Dangerous-direction coexistence: prove SessionState carries no
        // deny_unknown_fields, so an UNKNOWN future field is ignored and an older
        // installed binary never chokes on a newer state.json (HookState::load is
        // all-or-nothing — one parse error would drop the ENTIRE map to default).
        let json = r#"{"sessions":{"abc-123":{"session_id":"abc-123","cwd":"/x","status":"Working","needs_attention":false,"last_activity":null,"tmux_pane":null,"future_unknown_field":"whatever"}}}"#;
        let hook: HookState = serde_json::from_str(json).unwrap();
        assert!(hook.sessions.contains_key("abc-123"));
        assert_eq!(hook.sessions["abc-123"].cwd, "/x");
    }

    // ---- Increment 2: conversations.json sidecar persistence + overlay application ----

    fn overlay(note: &str, pinned: bool, parent: Option<&str>) -> ConversationOverlay {
        ConversationOverlay {
            note: note.to_string(),
            pinned,
            archived: false,
            notify_override: false,
            archive_reason: None,
            forked_from: None,
            archived_at: None,
            parent: parent.map(|s| s.to_string()),
            frozen_at: None,
            notes: String::new(),
            ..Default::default()
        }
    }

    #[test]
    fn test_from_shadow_applies_overlay() {
        // A disk-only session gets its note/pinned/parent from the sidecar overlay.
        let hook = HookState::default();
        let disk = vec!["abc-123".to_string()];
        let mut sidecar = ConversationSidecar::default();
        sidecar.conversations.insert(
            "abc-123".to_string(),
            overlay("wip", true, Some("hive/CSD-1")),
        );
        let reg = ConversationRegistry::from_shadow(&hook, &disk, &HashMap::new(), &sidecar);
        let s = &reg.conversations["abc-123"];
        assert_eq!(s.note, "wip");
        assert!(s.pinned);
        assert_eq!(s.parent.as_deref(), Some("hive/CSD-1"));
    }

    #[test]
    fn test_from_shadow_applies_notify_override() {
        // The mute override is per-conversation overlay state, like note/pinned.
        let hook = HookState::default();
        let disk = vec!["abc-123".to_string(), "def-456".to_string()];
        let mut sidecar = ConversationSidecar::default();
        sidecar.conversations.insert(
            "abc-123".to_string(),
            ConversationOverlay {
                notify_override: true,
                ..Default::default()
            },
        );
        let reg = ConversationRegistry::from_shadow(&hook, &disk, &HashMap::new(), &sidecar);
        assert!(reg.conversations["abc-123"].notify_override);
        // No overlay entry ⇒ no override (mute keeps applying).
        assert!(!reg.conversations["def-456"].notify_override);
    }

    #[test]
    fn test_sidecar_notify_override_lookup_and_serde() {
        // The hook notifier reads the flag by id without building a registry, and
        // an unset override must not bloat the file.
        let mut sc = ConversationSidecar::default();
        assert!(!sc.notify_override("abc-123"));
        sc.conversations.insert(
            "abc-123".to_string(),
            ConversationOverlay {
                notify_override: true,
                ..Default::default()
            },
        );
        assert!(sc.notify_override("abc-123"));
        assert!(!sc.notify_override("nope"));

        let json = serde_json::to_string(&sc).unwrap();
        assert!(json.contains("notify_override"));
        let off = ConversationSidecar {
            conversations: [("abc-123".to_string(), ConversationOverlay::default())]
                .into_iter()
                .collect(),
        };
        assert!(!serde_json::to_string(&off)
            .unwrap()
            .contains("notify_override"));
    }

    #[test]
    fn test_sidecar_save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("hive-reg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("conversations.json");
        let mut sc = ConversationSidecar::default();
        sc.conversations.insert(
            "abc-123".to_string(),
            overlay("wip", true, Some("hive/CSD-1")),
        );
        sc.save_to(&path).unwrap();

        let back = ConversationSidecar::load_from(&path);
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(back.conversations.len(), 1);
        assert_eq!(
            back.conversations["abc-123"].parent.as_deref(),
            Some("hive/CSD-1")
        );
        assert!(back.conversations["abc-123"].pinned);
    }

    #[test]
    fn test_sidecar_load_missing_is_default() {
        let path = std::env::temp_dir().join(format!("hive-missing-{}.json", std::process::id()));
        std::fs::remove_file(&path).ok();
        let sc = ConversationSidecar::load_from(&path);
        assert!(sc.conversations.is_empty());
    }

    #[test]
    fn test_sidecar_load_corrupt_is_default() {
        let dir = std::env::temp_dir().join(format!("hive-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("conversations.json");
        std::fs::write(&path, "{not valid json").unwrap();
        let sc = ConversationSidecar::load_from(&path);
        std::fs::remove_dir_all(&dir).ok();
        assert!(sc.conversations.is_empty());
    }

    #[test]
    fn test_sidecar_file_path_basename() {
        // Pins the derived-file contract: the sidecar is conversations.json, never one
        // of the authoritative files. (No-op if there is no cache dir in the env.)
        if let Some(p) = ConversationSidecar::file_path() {
            assert!(p.ends_with("conversations.json"));
            assert!(!p.ends_with("state.json"));
            assert!(!p.ends_with("frozen.json"));
        }
    }

    // ---- Increment 3: parent resolution + Closed-set bounding + scan cache ----

    fn closed(id: &str, last_activity: Option<&str>) -> Conversation {
        Conversation {
            id: ConversationId::from(id),
            cwd: "/x".to_string(),
            lifecycle: Lifecycle::Closed,
            status: None,
            last_activity: last_activity.map(|s| s.to_string()),
            placement: None,
            parent: None,
            frozen: None,
            note: String::new(),
            pinned: false,
            archived: false,
            notify_override: false,
            archive_reason: None,
            forked_from: None,
            archived_at: None,
            title: None,
            auth_config_dir: None,
            cpu: 0.0,
            mem_kb: 0,
            ports: Vec::new(),
            pids: Vec::new(),
            status_since_ms: None,
            claude_started_ms: None,
            foreman: None,
            asleep: None,
            cache: None,
            host: None,
            host_unreachable: false,
        }
    }

    fn project(root: &str) -> crate::common::projects::ProjectConfig {
        serde_json::from_str(&format!(r#"{{"emoji":"🐝","project_root":"{root}"}}"#)).unwrap()
    }

    fn worktree(pk: &str, branch: &str, path: &str) -> crate::common::worktree::WorktreeEntry {
        serde_json::from_str(&format!(
            r#"{{"project_key":"{pk}","branch":"{branch}","worktree_type":"worktree","path":"{path}","session_name":"s","created_at":""}}"#
        ))
        .unwrap()
    }

    fn wts_with(entries: &[(&str, &str, &str)]) -> WorktreeState {
        let mut w = WorktreeState::default();
        for (pk, br, path) in entries {
            w.worktrees
                .insert(WorktreeState::make_key(pk, br), worktree(pk, br, path));
        }
        w
    }

    fn projs_with(entries: &[(&str, &str)]) -> ProjectRegistry {
        let mut r = ProjectRegistry::default();
        for (key, root) in entries {
            r.projects.insert(key.to_string(), project(root));
        }
        r
    }

    /// Like `wts_with`, but with each worktree's registered tmux session name — the
    /// field `resolve_parent_session_name` returns.
    fn wts_named(entries: &[(&str, &str, &str, &str)]) -> WorktreeState {
        let mut w = WorktreeState::default();
        for (pk, br, path, session) in entries {
            let mut e = worktree(pk, br, path);
            e.session_name = session.to_string();
            w.worktrees.insert(WorktreeState::make_key(pk, br), e);
        }
        w
    }

    #[test]
    fn test_parent_session_name_prefers_worktree_registered_name() {
        // The stored session_name wins: a `post-copy` hook may have renamed it, so it
        // can't be rebuilt from the project config.
        let wts = wts_named(&[
            (
                "avateen",
                "sos-avatar",
                "/home/u/wt/avateen/sos-avatar",
                "📊 [avateen] sos-avatar",
            ),
            (
                "avateen",
                "live-avatar",
                "/home/u/wt/avateen/live-avatar",
                "📊 [avateen] live-avatar",
            ),
        ]);
        let projs = projs_with(&[("avateen", "/home/u/avateen")]);
        assert_eq!(
            resolve_parent_session_name("/home/u/wt/avateen/sos-avatar", &wts, &projs),
            Some("📊 [avateen] sos-avatar".to_string())
        );
        // A subdirectory resolves to the same owner (component-wise prefix).
        assert_eq!(
            resolve_parent_session_name("/home/u/wt/avateen/sos-avatar/avatar-lab", &wts, &projs),
            Some("📊 [avateen] sos-avatar".to_string())
        );
    }

    #[test]
    fn test_parent_session_name_falls_back_to_project() {
        let projs = projs_with(&[("hive", "/home/u/hive")]);
        assert_eq!(
            resolve_parent_session_name("/home/u/hive/src", &WorktreeState::default(), &projs),
            Some("🐝 hive".to_string())
        );
    }

    #[test]
    fn test_parent_session_name_none_for_unclaimed_cwd() {
        let projs = projs_with(&[("hive", "/home/u/hive")]);
        assert_eq!(
            resolve_parent_session_name("/totally/foreign/path", &WorktreeState::default(), &projs),
            None
        );
    }

    #[test]
    fn test_resolve_parent_exact_worktree_prefix() {
        let wts = wts_with(&[("hive", "CSD-1", "/home/u/wt/CSD-1")]);
        let projs = projs_with(&[("hive", "/home/u/hive")]);
        assert_eq!(
            resolve_parent("/home/u/wt/CSD-1/src", &wts, &projs),
            Some("hive/CSD-1".to_string())
        );
    }

    #[test]
    fn test_resolve_parent_falls_back_to_project_root() {
        let projs = projs_with(&[("hive", "/home/u/hive")]);
        assert_eq!(
            resolve_parent("/home/u/hive/src", &WorktreeState::default(), &projs),
            Some("hive".to_string())
        );
    }

    /// The trap `home_cwd` exists for. A hive worktree lives OUTSIDE its project root, while a
    /// Claude-managed agent worktree (where a background Workflow runs) lives INSIDE it — so a
    /// conversation whose latest hook reported the agent worktree resolves to the main project.
    /// Resolving from the launch dir instead keeps it in the worktree it belongs to.
    #[test]
    fn test_agent_worktree_cwd_rehomes_unless_the_launch_dir_wins() {
        let wts = wts_with(&[("avateen", "test-harness", "/u/wt/avateen/test-harness")]);
        let projs = projs_with(&[("avateen", "/u/avateen")]);
        let agent_wt = "/u/avateen/.claude/worktrees/wf_f6a1f785-126-1";
        let launch = "/u/wt/avateen/test-harness";

        assert_eq!(
            resolve_parent(agent_wt, &wts, &projs),
            Some("avateen".to_string()),
            "the bug: the hook cwd alone lands in the MAIN project"
        );
        assert_eq!(
            resolve_parent(home_cwd(agent_wt, Some(launch)), &wts, &projs),
            Some("avateen/test-harness".to_string()),
            "the fix: the launch dir keeps it in its worktree"
        );
    }

    #[test]
    fn test_resolve_longest_prefix_wins() {
        // Worktree lives INSIDE the project root; the deeper worktree wins.
        let wts = wts_with(&[("hive", "CSD-1", "/home/u/hive/wt/CSD-1")]);
        let projs = projs_with(&[("hive", "/home/u/hive")]);
        assert_eq!(
            resolve_parent("/home/u/hive/wt/CSD-1/src", &wts, &projs),
            Some("hive/CSD-1".to_string())
        );
    }

    #[test]
    fn test_resolve_component_boundary_no_false_prefix() {
        // /home/u/hivefoo must NOT match candidate /home/u/hive.
        let projs = projs_with(&[("hive", "/home/u/hive")]);
        assert_eq!(
            resolve_parent("/home/u/hivefoo/src", &WorktreeState::default(), &projs),
            None
        );
    }

    #[test]
    fn test_resolve_parent_deterministic_on_duplicate_paths() {
        // Two worktrees at the SAME path (stale worktrees.json entries): the winner
        // must be stable across HashMap iteration orders. Rebuild the map each
        // iteration so its random seed — and thus its order — varies.
        let projs = projs_with(&[("clear-session", "/home/u/cs")]);
        let mut results = std::collections::HashSet::new();
        for _ in 0..25 {
            let wts = wts_with(&[
                ("clear-session", "CSD-2465", "/home/u/wt/dup"),
                ("clear-session", "pr-2955", "/home/u/wt/dup"),
            ]);
            results.insert(resolve_parent("/home/u/wt/dup/src", &wts, &projs));
        }
        assert_eq!(results.len(), 1, "resolve_parent must be deterministic");
        // Tie-break keeps the lexicographically-greater key.
        assert_eq!(
            results.into_iter().next().unwrap(),
            Some("clear-session/pr-2955".to_string())
        );
    }

    #[test]
    fn test_resolve_tilde_expansion() {
        let home = dirs::home_dir().expect("home dir");
        let cwd = home.join("hive").join("src");
        let projs = projs_with(&[("hive", "~/hive")]);
        assert_eq!(
            resolve_parent(&cwd.to_string_lossy(), &WorktreeState::default(), &projs),
            Some("hive".to_string())
        );
    }

    #[test]
    fn test_resolve_foreign_cwd_is_none() {
        let projs = projs_with(&[("hive", "/home/u/hive")]);
        assert_eq!(
            resolve_parent("/totally/foreign/path", &WorktreeState::default(), &projs),
            None
        );
    }

    fn registered(keys: &'static [&'static str]) -> impl Fn(&str) -> bool {
        move |k| keys.contains(&k)
    }

    /// The guarantee itself: a cached parent is not re-derived from a cwd that now resolves
    /// somewhere else — whether that cwd is a hook's or a launch dir another project claims.
    #[test]
    fn test_settle_parent_keeps_a_registered_cached_parent() {
        let reg = registered(&["hive", "avateen", "avateen/test-harness"]);
        assert_eq!(
            settle_parent(Some("avateen/test-harness"), Some("avateen"), None, &reg),
            SettledParent {
                parent: Some("avateen/test-harness".into()),
                persist: None
            },
            "a coarser launch resolution does not demote it"
        );
        assert_eq!(
            settle_parent(Some("hive"), Some("avateen"), None, &reg),
            SettledParent {
                parent: Some("hive".into()),
                persist: None
            },
            "another project never takes it over"
        );
    }

    /// Registering a worktree under a conversation's cached project refines the parent; that
    /// is new information about the same owner, not a re-homing. A key that merely shares a
    /// prefix is not a descendant.
    #[test]
    fn test_settle_parent_refines_into_its_own_worktree_only() {
        let reg = registered(&["avateen", "avateen/test-harness", "avateen-hub"]);
        assert_eq!(
            settle_parent(Some("avateen"), Some("avateen/test-harness"), None, &reg),
            SettledParent {
                parent: Some("avateen/test-harness".into()),
                persist: Some("avateen/test-harness".into()),
            }
        );
        assert_eq!(
            settle_parent(Some("avateen"), Some("avateen-hub"), None, &reg).parent,
            Some("avateen".into()),
            "`avateen-hub` is not inside `avateen`"
        );
    }

    /// A pruned worktree's cached parent must not keep its conversations parented forever —
    /// `should_surface_closed` exempts parented conversations from the age bound.
    #[test]
    fn test_settle_parent_ignores_a_cached_parent_whose_owner_is_gone() {
        let reg = registered(&["avateen"]);
        assert_eq!(
            settle_parent(Some("avateen/pruned"), None, None, &reg),
            SettledParent {
                parent: None,
                persist: None
            },
            "nothing resolves → unparented, so it ages out like before"
        );
        assert_eq!(
            settle_parent(Some("avateen/pruned"), Some("avateen"), None, &reg),
            SettledParent {
                parent: Some("avateen".into()),
                persist: Some("avateen".into())
            },
            "a live resolution replaces the dead key"
        );
    }

    /// Only a launch-dir resolution is cached. The hook fallback is used, never persisted —
    /// caching it would freeze a transient cwd (a background Workflow's agent worktree) in.
    #[test]
    fn test_settle_parent_persists_launch_resolutions_only() {
        let reg = registered(&["avateen", "avateen/test-harness"]);
        assert_eq!(
            settle_parent(None, Some("avateen/test-harness"), Some("avateen"), &reg),
            SettledParent {
                parent: Some("avateen/test-harness".into()),
                persist: Some("avateen/test-harness".into()),
            }
        );
        assert_eq!(
            settle_parent(None, None, Some("avateen"), &reg),
            SettledParent {
                parent: Some("avateen".into()),
                persist: None
            },
            "new conversation: use the hook's answer, don't cache it"
        );
    }

    #[test]
    fn test_bounding_predicate() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-07-03T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let cfg = BoundingCfg { max_age_days: 7 };

        // Archived is NOT a bound: an archived conversation stays in the registry
        // (the project detail lists it with its reason). Consumers hide it.
        let mut arch = closed("a", Some("2026-07-02T00:00:00Z"));
        arch.archived = true;
        arch.archive_reason = Some("superseded".to_string());
        assert!(should_surface_closed(&arch, now, &cfg));

        // ...but it is still bounded like anything else: old, unparented,
        // unpinned → dropped, archived or not.
        let mut old_arch = closed("a2", Some("2026-01-01T00:00:00Z"));
        old_arch.archived = true;
        assert!(!should_surface_closed(&old_arch, now, &cfg));

        // Recently active → surfaced.
        assert!(should_surface_closed(
            &closed("b", Some("2026-07-02T00:00:00Z")),
            now,
            &cfg
        ));

        // Old but has a resolved parent → surfaced.
        let mut with_parent = closed("c", Some("2026-01-01T00:00:00Z"));
        with_parent.parent = Some("hive".to_string());
        assert!(should_surface_closed(&with_parent, now, &cfg));

        // Old, no parent, but a pinned freeze → surfaced.
        let mut frozen = closed("d", Some("2026-01-01T00:00:00Z"));
        frozen.frozen = Some(FrozenInfo {
            note: String::new(),
            pinned: true,
            frozen_at: "2026-01-01T00:00:00Z".to_string(),
        });
        assert!(should_surface_closed(&frozen, now, &cfg));

        // Old, no parent, not frozen → dropped.
        assert!(!should_surface_closed(
            &closed("e", Some("2026-01-01T00:00:00Z")),
            now,
            &cfg
        ));
    }

    fn frozen_entry(id: Option<&str>, note: &str) -> crate::common::frozen::FrozenEntry {
        let idj = match id {
            Some(i) => format!("\"{i}\""),
            None => "null".to_string(),
        };
        serde_json::from_str(&format!(
            r#"{{"session_name":"s","cwd":"/x","frozen_at":"2026-07-01T00:00:00Z","claude_session_id":{idj},"note":"{note}"}}"#
        ))
        .unwrap()
    }

    #[test]
    fn test_frozen_entry_maps_to_closed_facet() {
        let mut reg = ConversationRegistry::default();
        reg.conversations
            .insert("abc".to_string(), closed("abc", None));
        let mut fs = FrozenState::default();
        fs.frozen
            .insert("abc".to_string(), frozen_entry(Some("abc"), "postpone"));

        reg.apply_frozen(&fs);

        let c = &reg.conversations["abc"];
        assert!(c.is_frozen());
        assert!(c.is_known_not_here()); // still Closed
        let f = c.frozen.as_ref().unwrap();
        assert_eq!(f.note, "postpone");
        assert!(f.pinned);
    }

    #[test]
    fn test_composite_key_frozen_surfaced_as_synthetic() {
        // A frozen entry with no conversation id (composite "session#window" key)
        // is surfaced as a synthetic frozen conversation so it's still listed.
        let mut reg = ConversationRegistry::default();
        reg.conversations
            .insert("abc".to_string(), closed("abc", None));
        let mut fs = FrozenState::default();
        fs.frozen
            .insert("s#1".to_string(), frozen_entry(None, "parked"));

        reg.apply_frozen(&fs);

        assert!(!reg.conversations["abc"].is_frozen()); // untouched
        assert_eq!(reg.conversations.len(), 2); // synthetic one added
        let synth = reg
            .conversations
            .values()
            .find(|c| c.is_frozen())
            .expect("synthetic frozen conversation");
        assert_eq!(synth.frozen.as_ref().unwrap().note, "parked");
        assert!(synth.lifecycle.is_closed_like());
    }

    #[test]
    fn test_frozen_not_applied_to_live() {
        // A stale freeze entry for a now-running conversation is ignored.
        let mut reg = ConversationRegistry::default();
        let mut live = closed("live1", None);
        live.lifecycle = Lifecycle::Live;
        reg.conversations.insert("live1".to_string(), live);
        let mut fs = FrozenState::default();
        fs.frozen
            .insert("live1".to_string(), frozen_entry(Some("live1"), "stale"));

        reg.apply_frozen(&fs);

        assert!(!reg.conversations["live1"].is_frozen());
    }

    #[test]
    fn a_field_this_build_does_not_know_survives_a_rewrite() {
        // What a NEWER hive wrote, read and saved back by this one.
        let text = r#"{"conversations":{"a":{"pinned":true,"from_the_future":"keep me"}}}"#;
        let mut sc: ConversationSidecar = serde_json::from_str(text).unwrap();
        sc.conversations.get_mut("a").unwrap().note = "edited".into();
        let out = serde_json::to_string(&sc).unwrap();
        assert!(out.contains(r#""from_the_future":"keep me""#), "{out}");
        // …and an overlay holding ONLY such a field is not an empty record to drop.
        let only: ConversationOverlay = serde_json::from_str(r#"{"from_the_future":1}"#).unwrap();
        assert_ne!(only, ConversationOverlay::default());
    }

    #[test]
    fn the_manager_link_round_trips_and_is_absent_when_unset() {
        let o = ConversationOverlay {
            reports_to: Some("mgr".into()),
            ..Default::default()
        };
        let text = serde_json::to_string(&o).unwrap();
        assert!(text.contains(r#""reports_to":"mgr""#));
        assert_eq!(
            serde_json::from_str::<ConversationOverlay>(&text).unwrap(),
            o
        );
        let plain = serde_json::to_string(&ConversationOverlay::default()).unwrap();
        assert!(!plain.contains("reports_to") && !plain.contains("reported_at"));
    }

    // ── The remote view: merging another machine's rows ──

    #[test]
    fn a_row_from_a_machine_that_does_not_say_has_no_cache_clock() {
        let old = wire_conv("a", true, "s", false);
        assert_eq!(
            old.cache, None,
            "the field is absent from an older build's row"
        );
        let mut v = serde_json::to_value(&old).unwrap();
        v["cache"] = serde_json::json!({"expires_ms": 5, "ttl_secs": 300});
        let c: Conversation = serde_json::from_value(v).unwrap();
        assert_eq!(c.cache.unwrap().tokens, 0);
        // A shape this build can't read costs the clock, not the row.
        let mut v = serde_json::to_value(&old).unwrap();
        v["cache"] = serde_json::json!({"expires": "soon"});
        let c: Conversation = serde_json::from_value(v).unwrap();
        assert_eq!(c.cache, None);
    }

    fn wire_conv(id: &str, live: bool, session: &str, frozen: bool) -> Conversation {
        let mut v = serde_json::json!({
            "id": id, "cwd": "/p", "parent": "proj",
            "lifecycle": if live { "Live" } else { "Closed" },
            "last_activity": "2026-11-27T00:00:00Z",
        });
        if live {
            v["placement"] = serde_json::json!({
                "session_name": session, "window_index": "1", "window_name": "w",
                "pane_id": "%4"
            });
        }
        if frozen {
            v["frozen"] = serde_json::json!({
                "note": "parked", "pinned": true, "frozen_at": "2026-10-20T00:00:00Z"
            });
        }
        serde_json::from_value(v).unwrap()
    }

    fn merge_day() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-11-28T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn merged(host: &str, rows: Vec<Conversation>) -> ConversationRegistry {
        let mut reg = ConversationRegistry::default();
        reg.merge_remote(host, rows, false, 14, merge_day());
        reg
    }

    #[test]
    fn a_merged_row_names_its_host_and_nothing_on_this_machine() {
        let mut c = wire_conv("r1", true, "📊 Avateen", false);
        c.parent = Some("avateen/test-harness".into());
        c.pids = vec![501, 502];
        c.cpu = 12.5;
        let reg = merged("mini", vec![c]);
        let c = &reg.conversations["r1"];
        assert_eq!(c.host.as_deref(), Some("mini"));
        assert!(c.is_remote() && !c.host_unreachable);
        assert!(c.lifecycle.is_actionable_here(), "it runs, there");
        let p = c.placement.as_ref().unwrap();
        // The session, the pane and the project are all named so that no local lookup,
        // flag or tmux target can land on something of the same name here.
        assert_eq!(p.session_name, "📊 Avateen @mini");
        assert_eq!(c.flag_session().as_deref(), Some("📊 Avateen @mini"));
        assert_eq!(p.pane_id.as_deref(), Some("%4@mini"));
        assert_eq!(p.window_index, "1", "the window index is the remote's own");
        assert_eq!(c.parent.as_deref(), Some("avateen @mini/test-harness"));
        assert!(
            c.pids.is_empty(),
            "another machine's pids name our processes"
        );
        assert_eq!(c.cpu, 12.5, "what it reported is kept for display");
        assert_eq!(bare_session_name(&p.session_name, "mini"), "📊 Avateen");
    }

    #[test]
    fn running_frozen_and_recent_closed_rows_are_all_listed() {
        let mut old = wire_conv("old", false, "", false);
        old.last_activity = Some("2026-10-01T00:00:00Z".into());
        let mut old_frozen = wire_conv("old-frozen", false, "", true);
        old_frozen.last_activity = Some("2026-01-01T00:00:00Z".into());
        let mut undated = wire_conv("undated", false, "", false);
        undated.last_activity = None;
        let reg = merged(
            "mini",
            vec![
                wire_conv("live", true, "s", false),
                wire_conv("parked", false, "", true),
                wire_conv("closed", false, "", false),
                old,
                old_frozen,
                undated,
            ],
        );
        let mut ids: Vec<&str> = reg.conversations.keys().map(String::as_str).collect();
        ids.sort();
        // A reboot over there closes a conversation; it does not make it vanish here.
        // Frozen ones are listed whatever their age. An older build sends its whole
        // registry, so the 14 days are applied on arrival too.
        assert_eq!(ids, vec!["closed", "live", "old-frozen", "parked"]);
        assert!(reg.conversations.values().all(|c| c.host.is_some()));
    }

    /// One server sent 667 rows, 660 of them `claude -p` runs from a scratch directory:
    /// closed, no project. An older build sends them with no marker to tell by.
    #[test]
    fn a_closed_row_no_project_claims_is_not_listed_unless_pinned_or_frozen() {
        let unparented = |id: &str, live: bool, frozen: bool| {
            let mut c = wire_conv(id, live, "s", frozen);
            c.parent = None;
            c
        };
        let mut pinned = unparented("pinned", false, false);
        pinned.pinned = true;
        let mut stale_live = unparented("live-nowhere", true, false);
        stale_live.placement = None;
        let reg = merged(
            "mini",
            vec![
                unparented("one-shot", false, false),
                stale_live,
                unparented("running", true, false),
                unparented("frozen", false, true),
                pinned,
                wire_conv("parented", false, "", false),
            ],
        );
        let mut ids: Vec<&str> = reg.conversations.keys().map(String::as_str).collect();
        ids.sort();
        assert_eq!(ids, vec!["frozen", "parented", "pinned", "running"]);
    }

    #[test]
    fn headless_runs_are_left_out_unless_running_frozen_or_touched() {
        let ids = ["closed", "live", "frozen", "noted", "parent-only", "chat"];
        let disk: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
        let mut live = HashMap::new();
        live.insert(
            "live".to_string(),
            TmuxPlacement {
                session_name: "s".into(),
                window_index: "1".into(),
                window_name: "w".into(),
                pane_id: None,
            },
        );
        let mut sidecar = ConversationSidecar::default();
        sidecar
            .conversations
            .insert("noted".into(), overlay("keep this", false, Some("hive")));
        sidecar
            .conversations
            .insert("parent-only".into(), overlay("", false, Some("hive")));
        let mut reg =
            ConversationRegistry::from_shadow(&HookState::default(), &disk, &live, &sidecar);
        reg.conversations.get_mut("frozen").unwrap().frozen = Some(FrozenInfo {
            note: String::new(),
            pinned: true,
            frozen_at: "2026-12-01T00:00:00Z".into(),
        });
        // Every one but "chat" is a headless transcript.
        let headless: std::collections::HashSet<&str> =
            ids.iter().copied().filter(|i| *i != "chat").collect();
        reg.drop_headless(&headless, &sidecar);
        let mut kept: Vec<&str> = reg.conversations.keys().map(String::as_str).collect();
        kept.sort();
        // The cached parent is written by the gather itself: alone it keeps nothing.
        assert_eq!(kept, vec!["chat", "frozen", "live", "noted"]);
    }

    #[test]
    fn a_row_that_is_live_with_nowhere_to_run_is_listed_as_closed() {
        let mut c = wire_conv("x", true, "s", false);
        c.placement = None;
        let reg = merged("mini", vec![c]);
        assert!(!reg.conversations["x"].lifecycle.is_actionable_here());
    }

    #[test]
    fn a_local_window_beats_a_remote_claim_but_a_stale_local_copy_does_not() {
        let mut reg = ConversationRegistry::default();
        for (id, live, frozen) in [
            ("running-here", true, false),
            ("copied", false, false),
            ("frozen-here", false, true),
            ("frozen-here-running-there", false, true),
        ] {
            reg.conversations
                .insert(id.into(), wire_conv(id, live, "local", frozen));
        }
        reg.merge_remote(
            "mini",
            vec![
                wire_conv("running-here", true, "remote", false),
                wire_conv("copied", true, "remote", false),
                wire_conv("frozen-here", false, "", false),
                wire_conv("frozen-here-running-there", true, "remote", false),
            ],
            false,
            14,
            merge_day(),
        );
        let host = |id: &str| reg.conversations[id].host.clone();
        assert_eq!(host("running-here"), None, "the process here wins");
        assert_eq!(host("frozen-here"), None, "parked here beats closed there");
        assert_eq!(host("copied").as_deref(), Some("mini"));
        assert_eq!(
            host("frozen-here-running-there").as_deref(),
            Some("mini"),
            "a running process is the stronger claim"
        );
    }

    #[test]
    fn a_third_machines_row_is_never_taken() {
        let mut c = wire_conv("x", true, "s", false);
        c.host = Some("other".into());
        assert!(merged("mini", vec![c]).conversations.is_empty());
    }

    #[test]
    fn an_id_that_is_not_a_plain_id_is_not_taken() {
        for bad in [
            "",
            "a b",
            "../../etc",
            "s#1",
            "x;rm",
            "a/b",
            &"a".repeat(65),
        ] {
            let c = wire_conv(bad, true, "s", false);
            assert!(merged("mini", vec![c]).conversations.is_empty(), "{bad:?}");
            assert!(!is_plain_id(bad));
        }
        assert!(is_plain_id("0b6f3c1e-1111-4222-8333-444455556666"));
    }

    #[test]
    fn a_silent_machines_rows_are_kept_and_marked() {
        let mut reg = ConversationRegistry::default();
        reg.merge_remote(
            "mini",
            vec![wire_conv("x", true, "s", false)],
            true,
            14,
            merge_day(),
        );
        let c = &reg.conversations["x"];
        assert!(c.host_unreachable);
        assert!(c.lifecycle.is_actionable_here(), "the last state seen");
        // Runtime-only: it is never sent on, even by a build that sent the row.
        assert!(!serde_json::to_string(c).unwrap().contains("unreachable"));
    }

    #[test]
    fn every_refusal_names_the_machine() {
        let reg = merged("mini", vec![wire_conv("abcdef0123", true, "s", false)]);
        let c = &reg.conversations["abcdef0123"];
        assert_eq!(
            c.remote_refusal("freeze").as_deref(),
            Some("abcdef01 runs on mini, not here: freeze it there")
        );
        assert_eq!(
            wire_conv("l", true, "s", false).remote_refusal("freeze"),
            None
        );
    }

    #[test]
    fn a_remote_row_without_a_project_gets_a_group_of_its_own() {
        let mut c = wire_conv("x", true, "s", false);
        c.parent = None;
        let reg = merged("mini", vec![c]);
        assert_eq!(
            reg.conversations["x"].parent.as_deref(),
            Some("(unassigned) @mini"),
            "never this machine's (unassigned) bucket"
        );
    }

    /// An overlay written by the earlier build (`remote-boxes`): `location` on the one
    /// conversation that was moved. The field is unknown here; the load must not fail, and
    /// saving must not lose it (a build that knows it may read the file again).
    #[test]
    fn an_overlay_written_by_the_earlier_build_loads_and_keeps_its_fields() {
        let text = r#"{"conversations": {
            "0b6f3c1e-1111-4222-8333-444455556666": {
                "note": "moved", "pinned": true, "location": "homeserver",
                "parent": "argus", "stage": "blocked"
            }}}"#;
        let dir = std::env::temp_dir().join(format!("hive-old-overlay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("conversations.json");
        std::fs::write(&path, text).unwrap();
        let sidecar = ConversationSidecar::load_from(&path);
        let o = &sidecar.conversations["0b6f3c1e-1111-4222-8333-444455556666"];
        assert!(o.pinned && o.note == "moved");
        assert_eq!(o.stage, Some(Stage::Waiting));
        sidecar.save_to(&path).unwrap();
        let again = std::fs::read_to_string(&path).unwrap();
        assert!(again.contains(r#""location""#) && again.contains("homeserver"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A build from before `discuss` fails the whole file on a mode it can't name, and
    /// then saves the empty result. So `discuss` is never written under `mode`, and a
    /// mode THIS build can't name costs that one value, not the file.
    #[test]
    fn a_mode_older_builds_cannot_name_is_kept_out_of_their_way() {
        use crate::common::modes::Mode;
        let dir = std::env::temp_dir().join(format!("hive-mode-ext-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("conversations.json");
        let mut sc = ConversationSidecar::default();
        for (id, mode) in [
            ("d", Mode::Discuss),
            ("s", Mode::Ship),
            ("c", Mode::Coordinator),
            ("t", Mode::Task),
        ] {
            sc.conversations.insert(
                id.into(),
                ConversationOverlay {
                    mode: Some(mode),
                    pinned: true,
                    ..Default::default()
                },
            );
        }
        sc.save_to(&path).unwrap();
        let disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let d = &disk["conversations"]["d"];
        assert!(d.get("mode").is_none(), "an older build would fail on it");
        assert_eq!(d["mode_ext"], "discuss");
        for (id, name) in [("c", "coordinator"), ("t", "task")] {
            let o = &disk["conversations"][id];
            assert!(o.get("mode").is_none());
            assert_eq!(o["mode_ext"], name);
        }
        assert_eq!(disk["conversations"]["s"]["mode"], "ship");
        assert!(disk["conversations"]["s"].get("mode_ext").is_none());
        // Read back as the mode, with nothing left in the disk-only field.
        let back = ConversationSidecar::load_from(&path);
        assert_eq!(back.conversations["d"].mode, Some(Mode::Discuss));
        assert_eq!(back.conversations["d"].mode_ext, None);
        assert_eq!(back.conversations["s"].mode, Some(Mode::Ship));
        assert_eq!(back.conversations, sc.conversations);

        std::fs::write(
            &path,
            r#"{"conversations": {"x": {"pinned": true, "mode": "review"},
                                  "y": {"note": "n", "mode_ext": "later", "mode": "ship"}}}"#,
        )
        .unwrap();
        let newer = ConversationSidecar::load_from(&path);
        assert!(newer.conversations["x"].pinned);
        assert_eq!(newer.conversations["x"].mode, None);
        assert_eq!(newer.conversations["y"].mode, Some(Mode::Ship));
        assert_eq!(newer.conversations["y"].mode_ext, None);

        // A mode only a NEWER build can name: no mode here, and still there after a
        // save that changed something else. A value that isn't a string is no mode,
        // not a file that can't be read.
        std::fs::write(
            &path,
            r#"{"conversations": {"x": {"pinned": true, "mode_ext": "later"},
                                  "z": {"note": "n", "mode": 7}}}"#,
        )
        .unwrap();
        let mut newer = ConversationSidecar::load_from(&path);
        assert_eq!(newer.conversations["x"].mode, None);
        assert_eq!(newer.conversations["z"].note, "n");
        newer.conversations.get_mut("x").unwrap().note = "edited".into();
        newer.save_to(&path).unwrap();
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(disk.contains(r#""mode_ext": "later""#), "{disk}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
