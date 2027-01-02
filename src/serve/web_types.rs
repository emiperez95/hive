//! Serializable types for the web dashboard JSON API.
//!
//! `SessionView` is produced by `serve::server::gather_active_views()` (the
//! Active view projected from the conversation registry) and returned by
//! `/api/active`; `ConversationView` by `build_conversation_views()` for
//! `/api/conversations`. `ConversationMessage` is returned by `/api/messages`.

use crate::common::jsonl;
use crate::ipc::messages::SessionStatus;
use serde::{Deserialize, Serialize};

fn is_zero(v: &u32) -> bool {
    *v == 0
}

fn left_out<S: serde::Serializer>(_: &[ProcessView], s: S) -> Result<S::Ok, S::Error> {
    s.collect_seq(std::iter::empty::<ProcessView>())
}

/// One session as exposed to the web dashboard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionView {
    /// tmux session name
    pub name: String,
    /// Claude status from hook state (None if no Claude process)
    pub status: Option<SessionStatus>,
    /// Total CPU usage across all processes
    pub cpu: f32,
    /// Total memory usage in KB
    pub mem_kb: u64,
    /// Listening TCP ports
    pub ports: Vec<u16>,
    /// Process info for the info window, which reads it from `/api/session-info`. The list is
    /// polled and never shows it, and it was most of its bytes, so it goes out empty. Not
    /// absent: a sidebar of an older build that is still running refuses a list without it.
    #[serde(default, serialize_with = "left_out")]
    pub processes: Vec<ProcessView>,
    /// Working directory (from first pane)
    pub cwd: Option<String>,
    /// Last activity timestamp (ISO 8601)
    pub last_activity: Option<String>,
    /// Session is attached to another tmux client
    pub attached: bool,
    /// (session, window, pane) for routing send-keys
    pub pane: Option<(String, String, String)>,
    /// No Claude is running AND the pane shows `claude -c`'s "No conversation found to
    /// continue" error — i.e. it's safe to offer starting a fresh Claude. False otherwise.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub claude_continue_failed: bool,
    /// Session is in the skipped list
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
    /// Active todo count for this session
    #[serde(default, skip_serializing_if = "is_zero")]
    pub todo_count: u32,
    /// Conversation messages for the dashboard (user + assistant)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<ConversationMessage>,
    /// The machine this session runs on, when it is not this one (a `[[remotes]]` name).
    /// `name` then reads `"<session> @<host>"`, so it cannot collide with a local session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// `host` is not answering: this is the last state that was seen of it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreachable: bool,
    /// No Claude runs in it, and it is the worktree of a child that is finished
    /// (`WindowView::finished`): its Claude ended, the window is still there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<crate::common::finished::Finished>,
    /// One entry per Claude instance running in this tmux session. When more than
    /// one window is present the web dashboard renders the session as an accordion
    /// so a specific window can be selected. Empty when no Claude is running.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<WindowView>,
}

/// The headings of the Recent view, by `WindowView::recent_group`. Not "yesterday" or "this week":
/// after midnight, or on a Monday, those say nothing. `web.html` has the same list.
pub const RECENT_GROUPS: [&str; 5] = [
    "ACTIVE",
    "LAST HOUR",
    "LAST 24 HOURS",
    "LAST 7 DAYS",
    "OLDER",
];

/// One Claude instance (tmux window/pane) within a session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowView {
    /// The machine this window runs on (`None` = here); see `SessionView::host`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The conversation's own title, for a window whose tmux name says nothing (a machine
    /// with a stock tmux leaves it as the process name, `2.1.322`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// tmux global pane id (e.g. "%1") — the unique selector used by the web API.
    pub pane_id: String,
    /// tmux window index.
    pub window_index: String,
    /// tmux window name.
    pub window_name: String,
    /// Resolved Claude session id (jsonl basename), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Claude status for this specific window.
    pub status: Option<SessionStatus>,
    /// CPU usage across this window's Claude process tree.
    pub cpu: f32,
    /// Memory usage in KB across this window's Claude process tree.
    pub mem_kb: u64,
    /// Listening TCP ports for this window's processes.
    pub ports: Vec<u16>,
    /// Working directory of the window's pane.
    pub cwd: Option<String>,
    /// Last activity timestamp (ISO 8601) for this window.
    pub last_activity: Option<String>,
    /// When the prompt cache expires (see `common/cache_warmth.rs`); absent = unknown.
    #[serde(
        default,
        deserialize_with = "crate::common::cache_warmth::lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache: Option<crate::common::cache_warmth::CacheInfo>,
    /// (session, window, pane) for routing send-keys to this window.
    pub pane: Option<(String, String, String)>,
    /// Attention tier: 0 blocked · 1 ready for review · 2 idle · 3 working.
    ///
    /// Computed in Rust rather than in the frontend so there is exactly one
    /// definition of "needs you" — the JS has no test harness, and a second
    /// implementation would drift from `SessionStatus::blocks_human`.
    #[serde(default)]
    pub attention: u8,
    /// This window's worktree holds work nobody has looked at. Only ever computed
    /// for idle windows (see `annotate_attention`).
    #[serde(default)]
    pub unreviewed_work: bool,
    /// Seconds this window has held its current status, or `None` when it was
    /// already in that status the first time hive saw it (i.e. since the web server
    /// last started) and Claude has no transition timestamp to seed it from.
    /// Displayed as the age of a working or blocked row — `last_activity` there is
    /// always "now", since every tool call stamps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_secs: Option<u32>,
    /// This window's position in the attention order, 0 = most wanting a human.
    /// `None` for a window in a skipped session, which is not a routing target.
    ///
    /// The ORDER lives in Rust for the same reason the tier does. It has two
    /// consumers that must agree — the sidebar's attention view and `cycle-free`
    /// on `Ctrl+g` — and a keybinding that visits conversations in a different
    /// order than the panel showing them is worse than either order alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_rank: Option<u32>,
    /// This window's place in the Recent view (`rank_recent`): by `recent_group`, then the last
    /// used first, and active ones by session and window. `None` in a skipped session, and from an
    /// older dashboard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_rank: Option<u32>,
    /// The day it was last used, for the Recent view's headings: 0 today · 1 yesterday ·
    /// 2 the last 7 days · 3 older. By this machine's calendar, so every client agrees. Always 0
    /// for an active one, which stands on top.
    /// Only for a sidebar older than `recent_group`: it has no heading for a new value here.
    #[serde(default)]
    pub recent_day: u8,
    /// Its heading in the Recent view, an index into `RECENT_GROUPS`. The rows of one group stand
    /// together in `recent_rank`. `None` from an older dashboard: then `recent_day` gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_group: Option<u8>,
    /// This window pinged — its turn ended, or it started waiting on a decision —
    /// and nobody has looked at it since. Sticky until a tmux client lands on the
    /// window (clicking the row does that). See `UnseenPings`.
    #[serde(default)]
    pub unseen: bool,
    /// Since when it sleeps (`common/asleep.rs`; empty = asleep, and not recorded since when). A
    /// window that is there shows a view of it, and nothing is to be typed there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asleep: Option<String>,
    /// It sleeps and wants nothing of a person, so "hide sleeping" may leave it out
    /// (`mark_hideable`). False from an older dashboard: then nothing is hidden.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hideable: bool,
    /// It is a finished child (`common/finished.rs`) and wants nothing of a person, so the lists
    /// fold it away, and under what (`mark_finished`). The client keeps the one on its screen.
    /// Absent from an older dashboard: then nothing is folded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<crate::common::finished::Finished>,
    /// It reported, and nothing came to it since (`finished::handed_in`). False while it works:
    /// its transcript is not read then. For `mark_pings` and `mark_finished`, so it is not sent.
    #[serde(skip)]
    pub handed_in: bool,
    /// Automatic sleep would end this Claude, and something is in the way: what, as of its last
    /// look. Absent for one in use, and when automatic sleep is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_awake: Option<crate::common::auto_sleep::KeptAwake>,
    /// Why it is active though it doesn't work itself, the most concrete first: "1 child working",
    /// "waiting for a report", "wakes at 15:40". Empty for any other, and from an older dashboard.
    /// The Recent view draws the first on its row, the details all of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_why: Vec<String>,
    /// It is idle, and these timers are certainly on (`common/timers.rs`), in words. Becomes a part
    /// of `active_why`, so it is not sent.
    #[serde(skip)]
    pub timers: Vec<String>,
    /// Mode, spawn tree and messages (`hive msg`, `hive mode`). `None` when there is
    /// nothing to mark — the common case. Computed in Rust; the sidebar only draws it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marks: Option<crate::common::reports::ConvMarks>,
    /// When Claude says this window entered its current status (epoch ms). Seeds
    /// `StateAges` on first sighting; not sent to the browser, which gets the
    /// resulting `state_secs`.
    #[serde(skip)]
    pub status_since_ms: Option<i64>,
}

/// One conversation as exposed to the web dashboard's new conversation-first API
/// (`/api/conversations`). A faithful serialization of a [`crate::common::registry::Conversation`]
/// plus a few derived conveniences (short id, project emoji/key, auth profile,
/// frozen relative time) the frontend would otherwise recompute.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationView {
    /// Claude conversation UUID (the transcript basename) — the stable key.
    pub id: String,
    /// The machine it lives on, when it is not this one. Nothing is done to such a row
    /// here: a thaw or resume of it is forwarded to that machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// foreman holds it, under this name: live, and with no `placement` nothing here can open it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreman: Option<String>,
    /// `host` is not answering: this is the last state that was seen of it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreachable: bool,
    /// First 8 chars of the id ("—" for legacy composite `session#window` keys).
    pub short_id: String,
    /// User/AI conversation title, when the transcript carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Working directory the conversation runs/ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// "live" (running here now) or "closed" (known, resumable, not running here).
    pub lifecycle: String,
    /// Activity status (Working/Waiting/NeedsPermission/…); None for closed with
    /// no recovered status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<SessionStatus>,
    /// Last activity timestamp (ISO 8601).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<String>,
    /// When the prompt cache expires (see `common/cache_warmth.rs`); absent = unknown.
    #[serde(
        default,
        deserialize_with = "crate::common::cache_warmth::lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache: Option<crate::common::cache_warmth::CacheInfo>,
    /// Where it currently runs (live only) — session/window/pane for routing actions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<PlacementView>,
    /// Logical parent key (a project key like "hive" or a worktree key "hive/CSD-1").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Registered project key this belongs to (parent's project part), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_key: Option<String>,
    /// Project emoji for display (empty when no registered project).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub emoji: String,
    /// Since when it sleeps (`common/asleep.rs`; empty = asleep, and not recorded since when). A
    /// window that is there shows a view of it, and nothing is to be typed there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asleep: Option<String>,
    /// Frozen facet: this is a hibernated (pinned+noted Closed) conversation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub frozen: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_note: Option<String>,
    /// Free-text overlay note (from conversations.json).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub archived: bool,
    /// Auth profile to resume under ("work" etc.); None = default `~/.claude`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_profile: Option<String>,
    /// Live CPU% across the conversation's process tree (0 for closed).
    #[serde(default, skip_serializing_if = "is_zero_f32")]
    pub cpu: f32,
    /// Live memory (KB) across the conversation's process tree (0 for closed).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub mem_kb: u64,
    /// Listening TCP ports for the live process tree (empty for closed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<u16>,
}

fn is_zero_f32(v: &f32) -> bool {
    *v == 0.0
}
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// One card on the board (`/board`, `GET /api/board`): a live, skipped or frozen
/// conversation plus the stage set on it by hand. Built from the same gather as
/// `/api/active` — the runtime fields (`status`, `attention`, `unseen`) are what
/// Claude is doing now, `stage` is where the work stands; the board shows both.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoardCard {
    pub id: String,
    /// The machine it lives on, when it is not this one. Such a card cannot be moved here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreachable: bool,
    pub short_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Never unset on the wire: a conversation nobody has placed is in Now.
    pub stage: crate::common::registry::Stage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_note: Option<String>,
    /// `live` | `skipped` | `frozen` | `closed` (only ever in Done) | `foreman` (it runs there,
    /// with no window here: it can only change column).
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<SessionStatus>,
    /// Attention tier as in [`WindowView::attention`]; frozen cards report idle.
    pub attention: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_rank: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unseen: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_secs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<String>,
    /// When the prompt cache expires (see `common/cache_warmth.rs`); absent = unknown.
    #[serde(
        default,
        deserialize_with = "crate::common::cache_warmth::lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub cache: Option<crate::common::cache_warmth::CacheInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<PlacementView>,
    /// Working directory — what `/api/freeze` records for the thaw.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Swimlane keys: project (`project_key`, else the parent, else none) and env.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub emoji: String,
    /// `.claude-<name>` suffix; `None` = the default `~/.claude`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_profile: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_note: Option<String>,
    /// Since when it sleeps (`common/asleep.rs`; empty = asleep, and not recorded since when). A
    /// window that is there shows a view of it, and nothing is to be typed there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asleep: Option<String>,
    /// The conversation's hive mode (its icon: `Mode::icon`), from its overlay.
    /// Lenient, as in the marks: a newer dashboard's mode must not cost the whole board.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::common::registry::lenient_mode"
    )]
    pub mode: Option<crate::common::modes::Mode>,
    /// As in [`ConvMarks`](crate::common::reports::ConvMarks::mode_untold).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::common::registry::lenient_mode"
    )]
    pub mode_untold: Option<crate::common::modes::Mode>,
}

/// Where a live conversation currently runs, for routing send/switch/freeze.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlacementView {
    pub session_name: String,
    pub window_index: String,
    pub window_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
}

/// One message in the conversation (user or assistant text).
///
/// `role` is `user` | `assistant`, plus one synthetic value: **`workflow`**, carrying
/// `running` — a background launch that hasn't reported back. Those have no transcript
/// entry of their own (the launch is wherever Claude called the tool, often hundreds of
/// messages earlier), so the server appends them after the last real message and the
/// chat renders them as live cards at the end.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationMessage {
    pub role: String,
    /// Text content (may be empty if message is tool-use only)
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Tool uses in this assistant message
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolSummary>,
    /// Set when this entry is a `<task-notification>`: the parsed completion report.
    /// The raw markup is stripped from `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskNotificationView>,
    /// Set on synthetic `role: "workflow"` entries: a launch still in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<RunningTaskView>,
}

/// Compact summary of a tool use for the dashboard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSummary {
    /// Tool name (Bash, Write, Edit, Read, Grep, etc.)
    pub name: String,
    /// Short display text (command, file path, etc.)
    pub summary: String,
    /// Full detail for modal view (full command, content, etc.)
    pub detail: String,
    /// `Workflow` launches only: the script's `meta`, so the card can show the plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowMetaView>,
    /// `Artifact` calls only: the claude.ai page, so the card can open it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// A workflow's declared `meta` — name and the phases it will run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowMetaView {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<WorkflowPhaseView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowPhaseView {
    pub title: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// A background launch's completion report (`<task-notification>`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskNotificationView {
    pub status: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub result: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TaskUsageView>,
}

/// Per-run totals from a workflow notification. `agents_error` is the one that
/// matters most and has no other surface: a workflow reports `completed` while
/// some of its agents failed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskUsageView {
    pub agent_count: u32,
    pub agents_done: u32,
    pub agents_error: u32,
    pub agents_skipped: u32,
    pub subagent_tokens: u64,
    pub tool_uses: u32,
    pub duration_ms: u64,
}

/// An in-flight background launch, rendered as a live card at the end of the chat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningTaskView {
    /// `workflow` | `agent` | `bash`
    pub kind: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// ISO 8601. The elapsed clock ticks client-side from this: a server-rendered
    /// duration would differ on every 2s poll and defeat the chat's re-render guard.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<WorkflowPhaseView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_started: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_done: Option<u32>,
}

// ── jsonl → wire conversions ────────────────────────────────────────────────
// The parsing lives in `common::jsonl` (shared with the TUI); these are the
// serializable projections of it.

impl From<jsonl::WorkflowPhase> for WorkflowPhaseView {
    fn from(p: jsonl::WorkflowPhase) -> Self {
        Self {
            title: p.title,
            detail: p.detail,
        }
    }
}

impl From<jsonl::WorkflowMeta> for WorkflowMetaView {
    fn from(m: jsonl::WorkflowMeta) -> Self {
        Self {
            name: m.name,
            description: m.description,
            phases: m.phases.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<jsonl::TaskUsage> for TaskUsageView {
    fn from(u: jsonl::TaskUsage) -> Self {
        Self {
            agent_count: u.agent_count,
            agents_done: u.agents_done,
            agents_error: u.agents_error,
            agents_skipped: u.agents_skipped,
            subagent_tokens: u.subagent_tokens,
            tool_uses: u.tool_uses,
            duration_ms: u.duration_ms,
        }
    }
}

impl From<jsonl::TaskNotification> for TaskNotificationView {
    fn from(n: jsonl::TaskNotification) -> Self {
        Self {
            status: n.status,
            summary: n.summary,
            result: n.result,
            output_file: n.output_file,
            usage: n.usage.map(Into::into),
        }
    }
}

impl From<jsonl::ToolSummary> for ToolSummary {
    fn from(t: jsonl::ToolSummary) -> Self {
        Self {
            name: t.name,
            summary: t.summary,
            detail: t.detail,
            workflow: t.workflow.map(Into::into),
            url: t.url,
        }
    }
}

impl From<jsonl::ConversationMessage> for ConversationMessage {
    fn from(m: jsonl::ConversationMessage) -> Self {
        Self {
            role: m.role,
            text: m.text,
            tools: m.tools.into_iter().map(Into::into).collect(),
            task: m.task.map(Into::into),
            running: None,
        }
    }
}

impl From<jsonl::RunningTask> for RunningTaskView {
    fn from(t: jsonl::RunningTask) -> Self {
        Self {
            kind: match t.kind {
                jsonl::BackgroundKind::Workflow => "workflow",
                jsonl::BackgroundKind::Agent => "agent",
                jsonl::BackgroundKind::Bash => "bash",
            }
            .to_string(),
            label: t.label,
            description: t.description,
            started_at: t.started_at,
            phases: t.phases.into_iter().map(Into::into).collect(),
            agents_started: t.agents_started,
            agents_done: t.agents_done,
        }
    }
}

impl ConversationMessage {
    /// Wrap an in-flight launch as the synthetic trailing entry the chat renders as a
    /// live card. Not a transcript message — see the `role` note on this struct.
    pub fn running_card(task: jsonl::RunningTask) -> Self {
        Self {
            role: "workflow".to_string(),
            text: String::new(),
            tools: Vec::new(),
            task: None,
            running: Some(task.into()),
        }
    }
}

/// Minimal process info for the dashboard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessView {
    pub pid: u32,
    pub name: String,
    pub cpu_percent: f32,
    pub memory_kb: u64,
    pub command: String,
}
