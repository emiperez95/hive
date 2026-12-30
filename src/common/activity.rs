//! Session activity log — the instrumentation layer behind recovery and usage metrics.
//!
//! A single `record_*` / `log_*` layer feeds two projections (see
//! `docs/session-activity-log.md`): the mutable `open-windows.json` snapshot of what's open
//! right now, and the append-only `activity.jsonl` history of discrete lifecycle/focus events
//! for metrics. The two are defined in their own sections below. The snapshot is what lets hive
//! show "here's what you had open" after a machine restart wipes every tmux session — the
//! conversation JSONL survives on disk, but *which* conversations were open, grouped into
//! which sessions, and their **titles** (which live only on the live tmux pane title) do not.
//!
//! The snapshot is a write-through current-state view, not a replay of events. Its writer is
//! [`sync_open_windows`], driven by the registry gather, which reconciles the file to the
//! live set each refresh — adding what appeared and dropping what vanished. Hooks
//! ([`record_window_seen`]) and the explicit removals (clean close, freeze, kill-session)
//! still top it up, but they can only ever report presence; only the gather sees a window
//! stop existing. A crash fires no removal *and* stops the gather, so what is left on disk
//! is the frame that was open at that moment. Entries are pruned by age so a never-recovered
//! window doesn't linger forever.
//!
//! Entries deliberately mirror [`crate::common::frozen::FrozenEntry`] so that Phase 2 restore
//! can reuse the same recreate-session + `claude --resume` path.

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::common::machine::{self, SleepLog};
use crate::common::persistence::cache_dir;

/// Drop snapshot entries whose `last_seen` is older than this many days. Bounds the file so a
/// window that crashed and was never recovered eventually ages out of the recovery list.
const PRUNE_AFTER_DAYS: i64 = 7;

// ─── Types ───────────────────────────────────────────────────────────────────

/// One Claude window that is (or was, until a crash) open. Keyed in the snapshot by its
/// Claude `session_id`, which the hook always has.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OpenWindow {
    /// Parent tmux/display session name (e.g. `🐝 hive`).
    pub session_name: String,
    /// tmux window name — mirrors the Claude conversation title once one is set.
    #[serde(default)]
    pub window_name: String,
    /// tmux window index (string, as tmux reports it).
    #[serde(default)]
    pub window_index: String,
    /// Working directory of the window.
    pub cwd: String,
    /// Claude conversation id (the `<session_id>.jsonl` basename) — used to `--resume`.
    pub claude_session_id: String,
    /// `CLAUDE_CONFIG_DIR` (auth profile) the window runs under, if any.
    #[serde(default)]
    pub claude_config_dir: Option<String>,
    /// RFC3339 timestamp of when this window was first recorded.
    pub first_seen: String,
    /// RFC3339 timestamp of the most recent hook that touched this window.
    pub last_seen: String,
}

/// The fields a hook fire knows about a window — input to [`OpenWindowsState::upsert`].
#[derive(Debug, Clone)]
pub struct WindowSeen {
    pub claude_session_id: String,
    pub session_name: String,
    pub window_index: String,
    pub window_name: String,
    pub cwd: String,
    pub claude_config_dir: Option<String>,
}

/// Top-level snapshot file, keyed by Claude `session_id`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OpenWindowsState {
    #[serde(default)]
    pub windows: HashMap<String, OpenWindow>,
}

impl OpenWindowsState {
    fn file_path() -> Option<PathBuf> {
        cache_dir().map(|p| p.join("open-windows.json"))
    }

    /// Load the snapshot from disk. Returns empty state on any error.
    pub fn load() -> Self {
        let Some(path) = Self::file_path() else {
            return Self::default();
        };
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str(&content).unwrap_or_else(|e| {
            crate::common::persistence::warn_unparsed(&path, &e);
            Self::default()
        })
    }

    /// The snapshot to change and save: an error when the file is there and can't be read
    /// (`persistence::read_to_change`). After a reboot it is the only list of what to reopen, so
    /// nothing is recorded over it until someone looks at it; the TUI says so when it opens and
    /// on `R`.
    pub fn load_strict() -> Result<Self> {
        crate::common::persistence::read_json_to_change(Self::file_path())
    }

    /// Held across a load-modify-save of the file: every hook and every refresh does one.
    fn write_lock() -> Option<std::fs::File> {
        crate::common::persistence::write_lock("open-windows.lock")
    }

    /// Save the snapshot atomically (write .tmp, rename).
    pub fn save(&self) -> Result<()> {
        let path = Self::file_path().ok_or_else(|| anyhow!("Cannot determine cache directory"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(self)?;
        // Our own: two writers of one temporary file can leave the tail of the longer text
        // behind the shorter, and nothing writes over a file that doesn't parse.
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, &content)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Insert or update a window from a hook fire. `first_seen` is set once; `last_seen`,
    /// `window_name` (latest title), cwd, and config dir are refreshed every time.
    pub fn upsert(&mut self, seen: &WindowSeen, now: DateTime<Utc>) {
        let now_str = now.to_rfc3339();
        self.windows
            .entry(seen.claude_session_id.clone())
            .and_modify(|w| {
                w.session_name = seen.session_name.clone();
                w.window_index = seen.window_index.clone();
                w.window_name = seen.window_name.clone();
                w.cwd = seen.cwd.clone();
                w.claude_config_dir = seen.claude_config_dir.clone();
                w.last_seen = now_str.clone();
            })
            .or_insert_with(|| OpenWindow {
                session_name: seen.session_name.clone(),
                window_name: seen.window_name.clone(),
                window_index: seen.window_index.clone(),
                cwd: seen.cwd.clone(),
                claude_session_id: seen.claude_session_id.clone(),
                claude_config_dir: seen.claude_config_dir.clone(),
                first_seen: now_str.clone(),
                last_seen: now_str,
            });
    }

    /// Remove a window by its Claude session id. Returns whether anything was removed.
    pub fn remove(&mut self, claude_session_id: &str) -> bool {
        self.windows.remove(claude_session_id).is_some()
    }

    /// Remove every window belonging to a session (e.g. on kill-session). Returns whether
    /// anything was removed.
    pub fn remove_for_session(&mut self, session_name: &str) -> bool {
        let before = self.windows.len();
        self.windows.retain(|_, w| w.session_name != session_name);
        self.windows.len() != before
    }

    /// Drop entries older than [`PRUNE_AFTER_DAYS`] by `last_seen`. An unparseable timestamp
    /// is treated as stale and dropped.
    pub fn prune(&mut self, now: DateTime<Utc>) {
        self.windows.retain(|_, w| {
            DateTime::parse_from_rfc3339(&w.last_seen)
                .map(|t| (now - t.with_timezone(&Utc)).num_days() < PRUNE_AFTER_DAYS)
                .unwrap_or(false)
        });
    }

    /// Entries sorted newest-`last_seen` first, for display.
    #[allow(dead_code)] // retained + tested; no live caller since classic went
    pub fn sorted(&self) -> Vec<&OpenWindow> {
        let mut entries: Vec<&OpenWindow> = self.windows.values().collect();
        entries.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
        entries
    }
}

// ─── Recording (the instrumentation layer) ────────────────────────────────────

/// Record that a Claude window was seen by a hook fire: upsert it into the snapshot, prune
/// stale entries, and persist. Best-effort — failures are swallowed so a hook never breaks.
pub fn record_window_seen(seen: &WindowSeen) {
    if seen.claude_session_id.is_empty() || seen.claude_session_id == "unknown" {
        return;
    }
    let _lock = OpenWindowsState::write_lock();
    let Ok(mut state) = OpenWindowsState::load_strict() else {
        return;
    };
    // A sid absent from the snapshot is a window we haven't seen before → append an
    // `window_open` lifecycle event. (After a fresh install the snapshot is empty, so the
    // first hook of an already-running session logs a one-off open — harmless.)
    let is_new = !state.windows.contains_key(&seen.claude_session_id);
    let now = Utc::now();
    state.upsert(seen, now);
    state.prune(now);
    let _ = state.save();
    if is_new {
        append_event(&ActivityEntry::new(EVENT_WINDOW_OPEN, now).with(
            &seen.claude_session_id,
            &seen.session_name,
            &seen.window_index,
            &seen.window_name,
        ));
    }
}

/// Remove a window from the snapshot by Claude session id (clean close / freeze).
pub fn remove_window(claude_session_id: &str) {
    let _lock = OpenWindowsState::write_lock();
    let Ok(mut state) = OpenWindowsState::load_strict() else {
        return;
    };
    if state.remove(claude_session_id) {
        let _ = state.save();
    }
}

/// Remove every window of a session from the snapshot (kill-session).
pub fn remove_windows_for_session(session_name: &str) {
    let _lock = OpenWindowsState::write_lock();
    let Ok(mut state) = OpenWindowsState::load_strict() else {
        return;
    };
    if state.remove_for_session(session_name) {
        let _ = state.save();
    }
}

/// The snapshot the live set implies, or `None` when the file already says it.
///
/// Pure half of [`sync_open_windows`] — takes the current entries and the live set so the
/// reconcile rules are unit-testable without touching the real `open-windows.json`.
///
/// Every live window is stamped with the same `now`. That is what makes the file a coherent
/// frame rather than a pile of independent sightings: after a crash, one `last_seen`
/// describes the whole set. Hook-written entries cannot have that property — each carries
/// whenever *that* window last fired.
pub fn reconcile_open_windows(
    before: &HashMap<String, OpenWindow>,
    live: &[WindowSeen],
    now: DateTime<Utc>,
) -> Option<HashMap<String, OpenWindow>> {
    // An empty live set teaches us nothing and would destroy everything: the state right
    // after a reboot is "no Claude running", and the first gather would otherwise wipe the
    // frame we are about to recover from. Deliberately closing every window instead leaves a
    // stale frame that ages out on its own — the harmless direction to be wrong in.
    if live.is_empty() {
        return None;
    }

    let now_str = now.to_rfc3339();
    let mut next: HashMap<String, OpenWindow> = HashMap::new();
    for seen in live {
        if seen.claude_session_id.is_empty() || seen.claude_session_id == "unknown" {
            continue;
        }
        // Carry `first_seen` across for a window we already knew — it is the only field
        // that must survive the rebuild.
        let first_seen = before
            .get(&seen.claude_session_id)
            .map(|w| w.first_seen.clone())
            .unwrap_or_else(|| now_str.clone());
        next.insert(
            seen.claude_session_id.clone(),
            OpenWindow {
                session_name: seen.session_name.clone(),
                window_name: seen.window_name.clone(),
                window_index: seen.window_index.clone(),
                cwd: seen.cwd.clone(),
                claude_session_id: seen.claude_session_id.clone(),
                claude_config_dir: seen.claude_config_dir.clone(),
                first_seen,
                last_seen: now_str.clone(),
            },
        );
    }

    // `last_seen` moves every second, so comparing whole entries would write every tick.
    // What matters is the SET, and each window's placement and title within it.
    let unchanged = before.len() == next.len()
        && next.iter().all(|(id, w)| {
            before.get(id).is_some_and(|b| {
                b.session_name == w.session_name
                    && b.window_index == w.window_index
                    && b.window_name == w.window_name
                    && b.cwd == w.cwd
                    && b.claude_config_dir == w.claude_config_dir
            })
        });

    (!unchanged).then_some(next)
}

/// Reconcile the recovery snapshot to the set of Claude windows that are live right now.
///
/// This is the snapshot's real writer; [`record_window_seen`] only tops it up. A hook fires
/// from inside a running Claude, so it can report **presence** and nothing else: a window
/// that hasn't run a turn since it opened never fires one and stays invisible. That failure
/// peaks exactly when it matters — right after a restore, every window is idle by
/// definition.
///
/// The gather sees the whole live set each refresh, so it also sees **absence**. A window
/// that is no longer there was closed while hive was watching, and it leaves the snapshot.
/// What remains is therefore always "what is open now" — and when hive dies *with* the
/// machine, no removal runs, so the last write left behind is the frame that was open at
/// that moment. Nothing has to detect the shutdown; a reboot is just the mirror going still.
///
/// Best-effort and cheap on the common path: an unchanged set never touches the disk, which
/// matters because this runs on a 1s refresh loop.
pub fn sync_open_windows(live: &[WindowSeen]) -> bool {
    let _lock = OpenWindowsState::write_lock();
    let Ok(mut state) = OpenWindowsState::load_strict() else {
        return false;
    };
    let now = Utc::now();
    let Some(next) = reconcile_open_windows(&state.windows, live, now) else {
        return false;
    };
    state.windows = next;
    state.prune(now);
    let _ = state.save();
    true
}

// ─── Append-only activity log (metrics) ───────────────────────────────────────
//
// The second projection: an immutable, append-only history of discrete lifecycle and focus
// events. Where the snapshot answers "what's open now", this answers "what happened, when"
// — the basis for usage metrics (session counts, freeze/skip frequency, time per session).
//
// Only discrete, human-paced events are appended. The per-hook `window_seen` heartbeat is NOT
// logged (it would bloat the file); it only bumps the snapshot. Each event is one JSON line;
// lines stay well under `PIPE_BUF` (4096B) so `O_APPEND` writes from concurrent hook
// processes are atomic on POSIX without locking.

/// Lifecycle: a Claude window first appeared.
pub const EVENT_WINDOW_OPEN: &str = "window_open";
/// Lifecycle: a window ended cleanly (SessionEnd hook).
pub const EVENT_WINDOW_CLOSE: &str = "window_close";
/// Lifecycle: a window was frozen (moved to frozen.json).
pub const EVENT_WINDOW_FREEZE: &str = "window_freeze";
/// Lifecycle: a frozen window was thawed.
pub const EVENT_WINDOW_THAW: &str = "window_thaw";
/// Lifecycle: a conversation was put to sleep: its window stays, without a Claude.
pub const EVENT_WINDOW_SLEEP: &str = "window_sleep";
/// Lifecycle: a sleeping conversation has its Claude again.
pub const EVENT_WINDOW_WAKE: &str = "window_wake";
/// Lifecycle: a whole session was killed.
pub const EVENT_SESSION_KILL: &str = "session_kill";
/// Focus: hive switched the active session/window (cycle/window commands). Note: only
/// captures switches made *through* hive's commands — native tmux switching (`prefix s`,
/// `prefix n`, clicking) is invisible here. Full coverage needs tmux focus hooks (Phase 3b).
pub const EVENT_FOCUS: &str = "focus";
/// Web: the browser is viewing a session (or the list, when `session` is absent). A *separate*
/// stream from tmux [`EVENT_FOCUS`] — remote viewing, not local tmux focus.
pub const EVENT_WEB_VIEW: &str = "web_view";
/// Web: the browser lost focus (tab hidden) or closed — stop counting web viewing time.
pub const EVENT_WEB_BLUR: &str = "web_blur";
/// tmux: the client stopped looking at tmux — detached (terminal closed, `prefix+d`) or the
/// terminal lost OS focus (`client-focus-out`). Bounds a focus interval. From tmux hooks.
pub const EVENT_BLUR: &str = "blur";
/// A session was skipped / unskipped (set aside from cycling).
pub const EVENT_SKIP: &str = "skip";
pub const EVENT_UNSKIP: &str = "unskip";
/// Terminal panes spread into N / collapsed back to one.
pub const EVENT_SPREAD: &str = "spread";
pub const EVENT_COLLAPSE: &str = "collapse";

/// One line in `activity.jsonl`. Flat and permissive: unknown/optional fields are omitted on
/// write and tolerated on read, so the log survives format evolution across versions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ActivityEntry {
    /// RFC3339 timestamp.
    pub ts: String,
    /// Event name — one of the `EVENT_*` constants (or a focus event added in Phase 3b).
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    /// tmux client (focus events, Phase 3b).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// Window title at the time (open events).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Why Claude ended (close events): its SessionEnd `reason`, verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ActivityEntry {
    /// A bare event stamped with `now`.
    pub fn new(event: &str, now: DateTime<Utc>) -> Self {
        Self {
            ts: now.to_rfc3339(),
            event: event.to_string(),
            session: None,
            window: None,
            sid: None,
            client: None,
            title: None,
            reason: None,
        }
    }

    /// Attach window identity (sid/session/window/title). Empty strings become `None`.
    fn with(mut self, sid: &str, session: &str, window: &str, title: &str) -> Self {
        self.sid = non_empty(sid);
        self.session = non_empty(session);
        self.window = non_empty(window);
        self.title = non_empty(title);
        self
    }
}

fn non_empty(s: &str) -> Option<String> {
    (!s.is_empty()).then(|| s.to_string())
}

fn log_file_path() -> Option<PathBuf> {
    cache_dir().map(|p| p.join("activity.jsonl"))
}

/// Append one event as a JSON line. Best-effort — swallows errors so it never breaks a hook.
///
/// The newline is part of the buffer and the write is a **single** `write_all`, deliberately.
/// `writeln!` goes through `write_fmt`, which issues one `write()` syscall per format piece —
/// so `writeln!(f, "{line}")` is two syscalls, one for the JSON and one for the `\n`. `O_APPEND`
/// makes each individual write atomic but gives no guarantee across a pair, so two hooks firing
/// at once could interleave as:
///
/// ```text
/// {"event":"focus",...}{"event":"blur",...}
/// ```
///
/// — two objects on one physical line, which breaks every line-oriented reader. This is not
/// hypothetical: 9 such lines exist in the log as of 2026-07-30, and hive runs a hook on every
/// tool call across a fleet of concurrent sessions, so collisions get more likely as concurrency
/// rises. One buffer, one syscall, one line.
pub fn append_event(entry: &ActivityEntry) {
    use std::io::Write;
    let Some(path) = log_file_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Some(line) = entry_line(entry) else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

/// One entry as one complete log line, trailing newline included.
///
/// Split out so the single-buffer invariant is testable: the whole point is that the caller
/// hands the OS one buffer ending in `\n`, never a JSON write followed by a separate newline
/// write.
fn entry_line(entry: &ActivityEntry) -> Option<String> {
    let mut line = serde_json::to_string(entry).ok()?;
    line.push('\n');
    Some(line)
}

/// The SessionEnd `reason` Claude sends when the user ended the session from the prompt
/// (`/exit`, Ctrl-D, Ctrl-C) — the one deliberate close among its reasons.
pub const SESSION_END_PROMPT_EXIT: &str = "prompt_input_exit";

/// Whether a SessionEnd with this `reason` should drop the window from the recovery frame.
///
/// Only a deliberate exit does. Claude's other reasons are either not a close at all —
/// `clear` and `resume` swap the conversation but keep the window, `logout` likewise — or the
/// catch-all `other`, which is what a **signal** produces: a reboot, `tmux kill-server`, a
/// kill-window. A reboot fires SessionEnd in every running Claude at once, and before this
/// rule those hooks deleted the frame one window at a time, under the empty-set guard in
/// [`reconcile_open_windows`] that exists precisely to keep a reboot from doing that. Measured
/// on 2026-10-19: nine `window_close` lines within 300ms of the reboot, and a frame left
/// holding the one entry that survived their load-modify-save race.
///
/// Keeping an entry is always the safe direction: the gather drops a window it no longer sees,
/// and an entry nothing reconciles merely gets *offered* on the `R` screen, never reopened.
pub fn session_end_drops_window(reason: Option<&str>) -> bool {
    reason == Some(SESSION_END_PROMPT_EXIT)
}

/// Log a window close (SessionEnd), with Claude's `reason` when it sent one.
pub fn log_window_close(sid: &str, session: &str, reason: Option<&str>) {
    let mut entry = ActivityEntry::new(EVENT_WINDOW_CLOSE, Utc::now()).with(sid, session, "", "");
    entry.reason = reason.and_then(non_empty);
    append_event(&entry);
}

/// Log a window freeze.
pub fn log_window_freeze(sid: &str, session: &str) {
    append_event(&ActivityEntry::new(EVENT_WINDOW_FREEZE, Utc::now()).with(sid, session, "", ""));
}

/// Log a frozen-window thaw.
pub fn log_window_thaw(sid: &str, session: &str) {
    append_event(&ActivityEntry::new(EVENT_WINDOW_THAW, Utc::now()).with(sid, session, "", ""));
}

/// Append a `window_sleep` event.
pub fn log_window_sleep(sid: &str, session: &str) {
    append_event(&ActivityEntry::new(EVENT_WINDOW_SLEEP, Utc::now()).with(sid, session, "", ""));
}

/// Append a `window_wake` event.
pub fn log_window_wake(sid: &str, session: &str) {
    append_event(&ActivityEntry::new(EVENT_WINDOW_WAKE, Utc::now()).with(sid, session, "", ""));
}

/// Append a `session_kill` event.
pub fn log_session_kill(session: &str) {
    append_event(&ActivityEntry::new(EVENT_SESSION_KILL, Utc::now()).with("", session, "", ""));
}

/// Log a hive-initiated focus change to `session` (and `window` index, when known).
pub fn log_focus(session: &str, window: Option<&str>) {
    append_event(&ActivityEntry::new(EVENT_FOCUS, Utc::now()).with(
        "",
        session,
        window.unwrap_or(""),
        "",
    ));
}

/// Log that the web dashboard is viewing `session` (None = the session list). Separate stream
/// from tmux [`log_focus`] — see [`EVENT_WEB_VIEW`].
pub fn log_web_view(session: Option<&str>) {
    append_event(&ActivityEntry::new(EVENT_WEB_VIEW, Utc::now()).with(
        "",
        session.unwrap_or(""),
        "",
        "",
    ));
}

/// Log that the web dashboard lost focus or closed (stop counting web viewing time).
pub fn log_web_blur() {
    append_event(&ActivityEntry::new(EVENT_WEB_BLUR, Utc::now()));
}

/// Log that the tmux client stopped looking at tmux (detach / terminal focus-out).
pub fn log_blur() {
    append_event(&ActivityEntry::new(EVENT_BLUR, Utc::now()));
}

/// Log a skip / unskip toggle for a session.
pub fn log_skip(session: &str, skipped: bool) {
    let event = if skipped { EVENT_SKIP } else { EVENT_UNSKIP };
    append_event(&ActivityEntry::new(event, Utc::now()).with("", session, "", ""));
}

/// Log a terminal pane spread (into `count` panes) or collapse.
pub fn log_spread(count: usize) {
    append_event(&ActivityEntry::new(EVENT_SPREAD, Utc::now()).with(
        "",
        &format!("{count}"),
        "",
        "",
    ));
}

pub fn log_collapse() {
    append_event(&ActivityEntry::new(EVENT_COLLAPSE, Utc::now()));
}

/// One log line with its time parsed.
struct LoggedEvent {
    at: DateTime<Utc>,
    entry: ActivityEntry,
}

/// `activity.jsonl` as read so far: every parsed line, oldest first (file order).
///
/// The file only grows, so [`refresh`](Self::refresh) parses just what was appended since the
/// last call. Unparseable lines are skipped.
#[derive(Default)]
struct ActivityLog {
    events: Vec<LoggedEvent>,
    /// Bytes read so far. Always the end of a complete line.
    offset: u64,
    /// Device and inode of the file those bytes came from.
    file: (u64, u64),
    /// The last line read, newline included. Lines carry a microsecond timestamp, so finding
    /// it again right before `offset` tells an appended file from a rewritten one.
    last_line: Vec<u8>,
}

impl ActivityLog {
    /// Take in the lines appended since the last call, or the whole file if it is not the
    /// file that was read before: shorter, replaced or rewritten.
    fn refresh(&mut self, path: &Path) {
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::NotFound {
                    *self = Self::default();
                }
                return;
            }
        };
        let Ok(meta) = file.metadata() else {
            return;
        };
        let id = (meta.dev(), meta.ino());
        if self.file != id || meta.len() < self.offset || !self.last_line_still_in(&mut file) {
            *self = Self {
                file: id,
                ..Self::default()
            };
        }

        let mut added = Vec::new();
        if file.seek(SeekFrom::Start(self.offset)).is_err() || file.read_to_end(&mut added).is_err()
        {
            return;
        }
        // A line still being written has no newline yet: leave it for the next call.
        let Some(end) = added.iter().rposition(|&b| b == b'\n') else {
            return;
        };
        let complete = &added[..=end];
        self.events
            .extend(complete.split(|&b| b == b'\n').filter_map(parse_event));
        self.offset += complete.len() as u64;
        let last_start = complete[..end]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |nl| nl + 1);
        self.last_line = complete[last_start..].to_vec();
    }

    fn last_line_still_in(&self, file: &mut std::fs::File) -> bool {
        let mut found = vec![0; self.last_line.len()];
        file.seek(SeekFrom::Start(self.offset - self.last_line.len() as u64))
            .and_then(|_| file.read_exact(&mut found))
            .is_ok()
            && found == self.last_line
    }
}

fn parse_event(line: &[u8]) -> Option<LoggedEvent> {
    let entry: ActivityEntry = serde_json::from_slice(line).ok()?;
    let at = DateTime::parse_from_rfc3339(&entry.ts).ok()?.to_utc();
    Some(LoggedEvent { at, entry })
}

/// One day's window-open tally, for the stats bar chart.
#[derive(Debug, Clone, Serialize)]
pub struct DayCount {
    pub day: String,
    pub count: usize,
}

/// Aggregated usage over a window of days — shared by `hive stats` and the web `/api/stats`
/// endpoint so both surfaces compute identically. Phase 3a fields (lifecycle counts); focus
/// time is added in Phase 3b.
#[derive(Debug, Clone, Default, Serialize)]
pub struct StatsSummary {
    pub days: i64,
    pub opened: usize,
    pub closed: usize,
    pub frozen: usize,
    pub thawed: usize,
    pub killed: usize,
    /// Hive-initiated session/window switches (cycle & window commands). Partial — see
    /// [`EVENT_FOCUS`].
    pub switches: usize,
    /// Web dashboard session views (separate stream from tmux focus — see [`EVENT_WEB_VIEW`]).
    pub web_views: usize,
    /// Distinct sessions viewed in the web dashboard.
    pub web_sessions: usize,
    /// Windows currently tracked as open (from the snapshot, not the log).
    pub open_now: usize,
    /// Window opens per calendar day (UTC), oldest first.
    pub opens_by_day: Vec<DayCount>,
    /// Most recent tmux/lifecycle events (open/close/freeze/thaw/kill/switch), newest first.
    pub recent_sessions: Vec<ActivityEntry>,
    /// Most recent web-viewing events (web_view/web_blur), newest first.
    pub recent_web: Vec<ActivityEntry>,
    /// Up to when the time fields below are counted (RFC 3339): as far as machine sleep is
    /// known ([`SleepLog::known_until`]). `None` until the first reading of the power log, and
    /// those fields are empty.
    pub time_until: Option<String>,
    /// Active time per session from the tmux focus stream (seconds, desc). Crash/sleep-robust
    /// via per-interval caps — see [`accumulate_time`].
    pub active_by_session: Vec<SessionTime>,
    /// Total active tmux time (seconds).
    pub active_total_secs: i64,
    /// Time per session viewed in the web dashboard (seconds, desc).
    pub web_by_session: Vec<SessionTime>,
    /// Total web viewing time (seconds).
    pub web_total_secs: i64,
    /// Machine sleep time within the window (seconds), subtracted from active time above.
    pub slept_secs: i64,
}

/// Backstop cap on a single focus/view interval *after* machine-sleep is subtracted. Actual
/// sleep comes from the OS log (see [`crate::common::machine`]); this only bounds the residue —
/// a hard shutdown/crash (not logged as sleep) or an awake-but-idle-focused stretch. Generous
/// (2h) because sleep, the main cause of huge gaps, is now removed precisely rather than capped.
const INTERVAL_CAP_SECS: i64 = 2 * 60 * 60;

/// Seconds of `[a_start, a_end)` that overlap `[b_start, b_end)`.
fn overlap_secs(
    a_start: DateTime<Utc>,
    a_end: DateTime<Utc>,
    b_start: DateTime<Utc>,
    b_end: DateTime<Utc>,
) -> i64 {
    let start = a_start.max(b_start);
    let end = a_end.min(b_end);
    (end - start).num_seconds().max(0)
}

/// Active seconds for one session.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SessionTime {
    pub session: String,
    pub secs: i64,
}

/// Sum active time per session from an ordered (oldest-first) event slice: each `focus_ev`
/// (which carries the session) opens an interval closed by the next focus or a `blur_ev`. Time
/// is counted up to `sleep.known_until`: a still-open interval is closed there and later events
/// are left for a later reading, so a total never holds time that turns out to be sleep. From
/// each interval we subtract the machine-sleep time that fell inside it and then clamp the
/// remainder to [`INTERVAL_CAP_SECS`]. Returns (per-session desc, total secs).
fn accumulate_time(
    events: &[&LoggedEvent],
    focus_ev: &str,
    blur_ev: &str,
    sleep: &SleepLog,
) -> (Vec<SessionTime>, i64) {
    let awake_secs = |start: DateTime<Utc>, at: DateTime<Utc>| {
        let raw = (at - start).num_seconds();
        let first = sleep.spans.partition_point(|(_, end)| *end <= start);
        let slept: i64 = sleep.spans[first..]
            .iter()
            .take_while(|(ss, _)| *ss < at)
            .map(|(ss, se)| overlap_secs(start, at, *ss, *se))
            .sum();
        (raw - slept).clamp(0, INTERVAL_CAP_SECS)
    };
    let mut totals: HashMap<&str, i64> = HashMap::new();
    let mut cur: Option<(&str, DateTime<Utc>)> = None;
    for LoggedEvent { at, entry } in events {
        let is_focus = entry.event == focus_ev;
        if (!is_focus && entry.event != blur_ev) || *at > sleep.known_until {
            continue;
        }
        if let Some((sess, start)) = cur.take() {
            *totals.entry(sess).or_default() += awake_secs(start, *at);
        }
        if is_focus {
            cur = entry.session.as_deref().map(|sess| (sess, *at));
        }
    }
    if let Some((sess, start)) = cur {
        *totals.entry(sess).or_default() += awake_secs(start, sleep.known_until);
    }

    let total: i64 = totals.values().sum();
    let mut per: Vec<SessionTime> = totals
        .into_iter()
        .map(|(session, secs)| SessionTime {
            session: session.to_string(),
            secs,
        })
        .collect();
    per.sort_by(|a, b| b.secs.cmp(&a.secs).then_with(|| a.session.cmp(&b.session)));
    (per, total)
}

/// Longest lookback, 100 years: in effect the whole log.
pub const ALL_TIME_DAYS: i64 = 36_500;

/// Compute a usage summary over the last `days` days (at least 1). Waits for the power log,
/// which takes seconds: for a one-shot command. A server uses [`compute_stats_nowait`].
pub fn compute_stats(days: i64) -> StatsSummary {
    stats_with(days, Some(&machine::read_sleep_log()))
}

/// [`compute_stats`] on what is already known about sleep, so it never waits for the power
/// log. The time fields reach only to [`StatsSummary::time_until`].
pub fn compute_stats_nowait(days: i64) -> StatsSummary {
    stats_with(days, machine::known_sleep_log().as_deref())
}

fn stats_with(days: i64, sleep: Option<&SleepLog>) -> StatsSummary {
    // Kept for the life of the process: `hive web` is asked again every few seconds.
    static LOG: Mutex<Option<ActivityLog>> = Mutex::new(None);
    let mut log = LOG.lock().unwrap_or_else(PoisonError::into_inner);
    let log = log.get_or_insert_with(ActivityLog::default);
    if let Some(path) = log_file_path() {
        log.refresh(&path);
    }
    let open_now = OpenWindowsState::load().windows.len();
    summarize(&log.events, days, Utc::now(), sleep, open_now)
}

/// The aggregation itself, over events that are already read.
fn summarize(
    events: &[LoggedEvent],
    days: i64,
    now: DateTime<Utc>,
    sleep: Option<&SleepLog>,
    open_now: usize,
) -> StatsSummary {
    use std::collections::{BTreeMap, BTreeSet};
    let days = days.clamp(1, ALL_TIME_DAYS);
    let cutoff = now - chrono::Duration::days(days);
    let window: Vec<&LoggedEvent> = events.iter().filter(|e| e.at >= cutoff).collect();

    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut by_day: BTreeMap<String, usize> = BTreeMap::new();
    let mut web_sessions: BTreeSet<&str> = BTreeSet::new();
    for LoggedEvent { at, entry } in &window {
        *counts.entry(&entry.event).or_default() += 1;
        match entry.event.as_str() {
            EVENT_WINDOW_OPEN => {
                *by_day.entry(at.format("%Y-%m-%d").to_string()).or_default() += 1;
            }
            EVENT_WEB_VIEW => web_sessions.extend(entry.session.as_deref()),
            _ => {}
        }
    }
    let count = |name: &str| counts.get(name).copied().unwrap_or(0);

    let recent = |web: bool| -> Vec<ActivityEntry> {
        window
            .iter()
            .rev()
            .map(|e| &e.entry)
            .filter(|e| matches!(e.event.as_str(), EVENT_WEB_VIEW | EVENT_WEB_BLUR) == web)
            .take(20)
            .cloned()
            .collect()
    };

    // Active time per session. Subtract actual machine-sleep (from the OS log) so closed-lid
    // time isn't counted; the interval cap is only a backstop for the rest.
    let time = |focus_ev, blur_ev| {
        sleep.map_or_else(Default::default, |sleep| {
            accumulate_time(&window, focus_ev, blur_ev, sleep)
        })
    };
    let (active_by_session, active_total_secs) = time(EVENT_FOCUS, EVENT_BLUR);
    let (web_by_session, web_total_secs) = time(EVENT_WEB_VIEW, EVENT_WEB_BLUR);
    let slept_secs = sleep.map_or(0, |sleep| {
        sleep
            .spans
            .iter()
            .map(|(s, e)| overlap_secs(*s, *e, cutoff, sleep.known_until))
            .sum()
    });

    StatsSummary {
        days,
        opened: count(EVENT_WINDOW_OPEN),
        closed: count(EVENT_WINDOW_CLOSE),
        frozen: count(EVENT_WINDOW_FREEZE),
        thawed: count(EVENT_WINDOW_THAW),
        killed: count(EVENT_SESSION_KILL),
        switches: count(EVENT_FOCUS),
        web_views: count(EVENT_WEB_VIEW),
        web_sessions: web_sessions.len(),
        open_now,
        opens_by_day: by_day
            .into_iter()
            .map(|(day, count)| DayCount { day, count })
            .collect(),
        recent_sessions: recent(false),
        recent_web: recent(true),
        time_until: sleep.map(|sleep| sleep.known_until.to_rfc3339()),
        active_by_session,
        active_total_secs,
        web_by_session,
        web_total_secs,
        slept_secs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One entry must produce exactly one line, newline at the end and nowhere else.
    ///
    /// This is the invariant that keeps the log parseable under concurrent hooks. It broke
    /// once: `writeln!` splits into one `write()` per format piece, so the JSON and the `\n`
    /// went out as separate syscalls and two simultaneous hooks interleaved into a single
    /// physical line carrying two objects (9 such lines existed in the real log).
    #[test]
    fn entry_line_is_exactly_one_line() {
        let entry = ActivityEntry::new(EVENT_WINDOW_OPEN, Utc::now()).with(
            "sid-1",
            "🐝 hive",
            "2",
            "a window title",
        );
        let line = entry_line(&entry).expect("serializes");
        assert!(line.ends_with('\n'), "line must end with a newline");
        assert_eq!(
            line.matches('\n').count(),
            1,
            "exactly one newline, at the end: {line:?}"
        );
        assert!(
            serde_json::from_str::<ActivityEntry>(line.trim_end()).is_ok(),
            "the line without its newline must be one parseable object"
        );
    }

    /// A session name carrying a literal newline must not split the record across lines.
    #[test]
    fn entry_line_escapes_embedded_newlines() {
        let entry =
            ActivityEntry::new(EVENT_FOCUS, Utc::now()).with("sid", "we\nird", "1", "t\nitle");
        let line = entry_line(&entry).expect("serializes");
        assert_eq!(
            line.matches('\n').count(),
            1,
            "JSON must escape interior newlines"
        );
    }

    fn seen(sid: &str, session: &str, idx: &str, title: &str) -> WindowSeen {
        WindowSeen {
            claude_session_id: sid.to_string(),
            session_name: session.to_string(),
            window_index: idx.to_string(),
            window_name: title.to_string(),
            cwd: "/proj".to_string(),
            claude_config_dir: None,
        }
    }

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn upsert_sets_first_seen_once_and_bumps_last_seen_and_title() {
        let mut state = OpenWindowsState::default();
        state.upsert(
            &seen("sid-1", "🐝 hive", "1", ""),
            ts("2026-06-30T10:00:00Z"),
        );
        state.upsert(
            &seen("sid-1", "🐝 hive", "1", "Plan activity log"),
            ts("2026-06-30T11:00:00Z"),
        );

        let w = &state.windows["sid-1"];
        assert_eq!(w.first_seen, "2026-06-30T10:00:00+00:00");
        assert_eq!(w.last_seen, "2026-06-30T11:00:00+00:00");
        // The latest title wins.
        assert_eq!(w.window_name, "Plan activity log");
        assert_eq!(state.windows.len(), 1);
    }

    /// The guard that protects the whole feature: right after a reboot nothing is running,
    /// so the first gather sees an empty live set. Writing it through would erase the frame
    /// we are about to recover *from*.
    #[test]
    fn session_end_drops_the_window_only_on_a_deliberate_exit() {
        assert!(session_end_drops_window(Some("prompt_input_exit")));
        // A signal — reboot, kill-server, kill-window — arrives as the catch-all.
        assert!(!session_end_drops_window(Some("other")));
        // These swap the conversation inside a window that stays open.
        assert!(!session_end_drops_window(Some("clear")));
        assert!(!session_end_drops_window(Some("resume")));
        assert!(!session_end_drops_window(Some("logout")));
        // An older Claude that sends no reason: keep, same as any unknown.
        assert!(!session_end_drops_window(None));
        assert!(!session_end_drops_window(Some("")));
    }

    #[test]
    fn close_entry_carries_the_reason_and_omits_it_when_absent() {
        let mut e = ActivityEntry::new(EVENT_WINDOW_CLOSE, ts("2026-10-19T18:15:27Z")).with(
            "sid-1",
            "🐝 hive",
            "",
            "",
        );
        e.reason = Some("other".into());
        let line = entry_line(&e).unwrap();
        assert!(line.contains(r#""reason":"other""#), "{line}");
        let back: ActivityEntry = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(back, e);

        e.reason = None;
        assert!(!entry_line(&e).unwrap().contains("reason"));
        // A line written before the field existed still parses.
        let old: ActivityEntry = serde_json::from_str(
            r#"{"ts":"2026-10-19T18:15:27+00:00","event":"window_close","sid":"x"}"#,
        )
        .unwrap();
        assert_eq!(old.reason, None);
    }

    #[test]
    fn empty_live_set_never_overwrites_the_frame() {
        let mut before = HashMap::new();
        let now = ts("2026-09-05T21:30:00Z");
        let seeded =
            reconcile_open_windows(&before, &[seen("sid-1", "🐝 hive", "1", "work")], now).unwrap();
        before = seeded;

        assert!(
            reconcile_open_windows(&before, &[], ts("2026-09-06T09:00:00Z")).is_none(),
            "a post-reboot gather must not wipe what it is meant to restore"
        );
    }

    /// The half a hook can never report: a window that stopped existing while hive watched
    /// was closed on purpose, so it leaves the frame.
    #[test]
    fn a_vanished_window_leaves_and_first_seen_survives() {
        let now = ts("2026-09-05T21:30:00Z");
        let before = reconcile_open_windows(
            &HashMap::new(),
            &[
                seen("sid-1", "🐝 hive", "1", "work"),
                seen("sid-2", "🐝 hive", "2", "other"),
            ],
            now,
        )
        .unwrap();

        let later = ts("2026-09-05T22:00:00Z");
        let next = reconcile_open_windows(&before, &[seen("sid-1", "🐝 hive", "1", "work")], later)
            .expect("the set shrank, so it must be written");
        assert_eq!(next.len(), 1);
        assert!(!next.contains_key("sid-2"), "closed window drops out");
        // A window that persisted keeps the moment it was first seen…
        assert_eq!(next["sid-1"].first_seen, now.to_rfc3339());
        // …while last_seen tracks the frame.
        assert_eq!(next["sid-1"].last_seen, later.to_rfc3339());
    }

    /// One `last_seen` across the whole set is what lets recovery say "these 11 were open
    /// together, 3 hours ago". Hook-written entries are stamped independently and can't.
    #[test]
    fn every_live_window_shares_one_timestamp() {
        let now = ts("2026-09-05T21:30:00Z");
        let next = reconcile_open_windows(
            &HashMap::new(),
            &[
                seen("sid-1", "🐝 hive", "1", "a"),
                seen("sid-2", "📁 thesis", "1", "b"),
                seen("sid-3", "📊 Avateen", "2", "c"),
            ],
            now,
        )
        .unwrap();
        let stamps: std::collections::HashSet<&str> =
            next.values().map(|w| w.last_seen.as_str()).collect();
        assert_eq!(stamps.len(), 1, "the frame has a single 'as of' moment");
    }

    /// This runs on a 1s loop, so the steady state must not touch the disk — even though
    /// `last_seen` would differ on every tick.
    #[test]
    fn an_unchanged_set_is_not_rewritten() {
        let live = [
            seen("sid-1", "🐝 hive", "1", "work"),
            seen("sid-2", "📁 thesis", "1", "paper"),
        ];
        let before =
            reconcile_open_windows(&HashMap::new(), &live, ts("2026-09-05T21:30:00Z")).unwrap();

        assert!(
            reconcile_open_windows(&before, &live, ts("2026-09-05T21:30:01Z")).is_none(),
            "same set one second later → no write"
        );
        // …but a retitled or moved window is a real change and must land.
        let renamed = [
            seen("sid-1", "🐝 hive", "1", "work"),
            seen("sid-2", "📁 thesis", "3", "paper"),
        ];
        assert!(
            reconcile_open_windows(&before, &renamed, ts("2026-09-05T21:30:02Z")).is_some(),
            "a window that moved must be rewritten"
        );
    }

    #[test]
    fn remove_and_remove_for_session() {
        let mut state = OpenWindowsState::default();
        state.upsert(&seen("a", "🐝 hive", "1", "x"), ts("2026-06-30T10:00:00Z"));
        state.upsert(&seen("b", "🐝 hive", "2", "y"), ts("2026-06-30T10:00:00Z"));
        state.upsert(&seen("c", "🌳 Clear", "1", "z"), ts("2026-06-30T10:00:00Z"));

        assert!(state.remove("a"));
        assert!(!state.remove("a")); // already gone
        assert_eq!(state.windows.len(), 2);

        assert!(state.remove_for_session("🐝 hive")); // removes b, leaves c
        assert_eq!(state.windows.len(), 1);
        assert!(state.windows.contains_key("c"));
    }

    #[test]
    fn prune_drops_old_and_unparseable() {
        let mut state = OpenWindowsState::default();
        state.upsert(&seen("recent", "s", "1", ""), ts("2026-06-30T10:00:00Z"));
        state.upsert(&seen("old", "s", "2", ""), ts("2026-06-20T10:00:00Z"));
        state.windows.get_mut("old").unwrap().last_seen = "garbage".to_string();

        state.prune(ts("2026-06-30T12:00:00Z"));
        assert!(state.windows.contains_key("recent"));
        assert!(!state.windows.contains_key("old"));
    }

    #[test]
    fn sorted_is_newest_last_seen_first() {
        let mut state = OpenWindowsState::default();
        state.upsert(&seen("a", "🐝 hive", "1", ""), ts("2026-06-30T10:00:00Z"));
        state.upsert(&seen("b", "🌳 Clear", "1", ""), ts("2026-06-30T11:00:00Z"));
        state.upsert(&seen("c", "🦀 rust", "1", ""), ts("2026-06-30T09:00:00Z"));

        let ids: Vec<&str> = state
            .sorted()
            .iter()
            .map(|w| w.claude_session_id.as_str())
            .collect();
        assert_eq!(ids, vec!["b", "a", "c"]);
    }

    #[test]
    fn roundtrip_serialization() {
        let mut state = OpenWindowsState::default();
        state.upsert(
            &seen("a", "🐝 hive", "1", "title"),
            ts("2026-06-30T10:00:00Z"),
        );
        let json = serde_json::to_string(&state).unwrap();
        let back: OpenWindowsState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.windows, state.windows);
    }

    fn ev(event: &str, session: Option<&str>, at: &str) -> LoggedEvent {
        LoggedEvent {
            at: ts(at),
            entry: ActivityEntry {
                ts: at.to_string(),
                ..ActivityEntry::new(event, ts(at)).with("", session.unwrap_or(""), "", "")
            },
        }
    }

    fn sleep_log(spans: &[(&str, &str)], known_until: DateTime<Utc>) -> SleepLog {
        SleepLog {
            spans: spans.iter().map(|(s, e)| (ts(s), ts(e))).collect(),
            known_until,
        }
    }

    #[test]
    fn accumulate_time_attributes_switches_blur_and_caps() {
        let now = ts("2026-07-02T12:00:00Z");
        let events = [
            ev(EVENT_FOCUS, Some("A"), "2026-07-02T10:00:00Z"), // A opens
            ev(EVENT_FOCUS, Some("B"), "2026-07-02T10:05:00Z"), // switch → A gets 5m
            ev(EVENT_BLUR, None, "2026-07-02T10:07:00Z"),       // blur → B gets 2m, stop
            ev(EVENT_FOCUS, Some("A"), "2026-07-02T11:00:00Z"), // A again, still open → 60m
        ];
        let (per, total) = accumulate_time(
            &events.iter().collect::<Vec<_>>(),
            EVENT_FOCUS,
            EVENT_BLUR,
            &sleep_log(&[], now),
        );
        let secs = |s: &str| per.iter().find(|x| x.session == s).unwrap().secs;
        assert_eq!(secs("A"), 5 * 60 + 60 * 60); // 5m + the 60m open interval (under 2h cap)
        assert_eq!(secs("B"), 2 * 60);
        assert_eq!(total, secs("A") + secs("B"));
        assert_eq!(per[0].session, "A"); // sorted desc
    }

    #[test]
    fn accumulate_time_subtracts_machine_sleep() {
        let now = ts("2026-07-02T12:00:00Z");
        // One focus interval 10:00 → now(12:00) = 120m raw; machine slept 10:30–11:30 (60m).
        let events = [ev(EVENT_FOCUS, Some("A"), "2026-07-02T10:00:00Z")];
        let sleep = sleep_log(&[("2026-07-02T10:30:00Z", "2026-07-02T11:30:00Z")], now);
        let (per, total) = accumulate_time(
            &events.iter().collect::<Vec<_>>(),
            EVENT_FOCUS,
            EVENT_BLUR,
            &sleep,
        );
        assert_eq!(per[0].secs, 60 * 60); // 120m − 60m slept = 60m
        assert_eq!(total, 60 * 60);
    }

    #[test]
    fn accumulate_time_subtracts_every_sleep_in_an_interval() {
        // 10:00 → 12:00 on A, then away.
        let events = [
            ev(EVENT_FOCUS, Some("A"), "2026-07-02T10:00:00Z"),
            ev(EVENT_BLUR, None, "2026-07-02T12:00:00Z"),
        ];
        let sleep = sleep_log(
            &[
                ("2026-07-02T08:00:00Z", "2026-07-02T09:00:00Z"), // before
                ("2026-07-02T09:50:00Z", "2026-07-02T10:07:00Z"), // 7m, over the start
                ("2026-07-02T10:20:00Z", "2026-07-02T10:25:00Z"), // 5m
                ("2026-07-02T10:40:00Z", "2026-07-02T10:43:00Z"), // 3m
                ("2026-07-02T11:59:00Z", "2026-07-02T12:30:00Z"), // 1m, over the end
                ("2026-07-02T13:00:00Z", "2026-07-02T14:00:00Z"), // after
            ],
            ts("2026-07-02T15:00:00Z"),
        );
        let events: Vec<_> = events.iter().collect();
        let (_, total) = accumulate_time(&events, EVENT_FOCUS, EVENT_BLUR, &sleep);
        assert_eq!(total, (120 - 7 - 5 - 3 - 1) * 60);
    }

    #[test]
    fn summarize_fills_every_field() {
        let now = ts("2026-07-03T12:00:00Z");
        let mut events = vec![
            ev(EVENT_WINDOW_OPEN, Some("old"), "2026-07-02T11:59:59Z"), // before the window
            ev(EVENT_WINDOW_OPEN, Some("A"), "2026-07-02T12:00:00Z"),   // exactly at its start
            ev(EVENT_WINDOW_OPEN, Some("B"), "2026-07-03T08:00:00Z"),
            ev(EVENT_WINDOW_OPEN, Some("B"), "2026-07-03T08:01:00Z"),
            ev(EVENT_WINDOW_CLOSE, Some("B"), "2026-07-03T08:02:00Z"),
            ev(EVENT_WINDOW_FREEZE, Some("B"), "2026-07-03T08:03:00Z"),
            ev(EVENT_WINDOW_THAW, Some("B"), "2026-07-03T08:04:00Z"),
            ev(EVENT_SESSION_KILL, Some("B"), "2026-07-03T08:05:00Z"),
            ev(EVENT_WEB_VIEW, Some("W"), "2026-07-03T09:00:00Z"),
            ev(EVENT_WEB_VIEW, None, "2026-07-03T09:04:00Z"), // the list: no session
            ev(EVENT_WEB_VIEW, Some("W"), "2026-07-03T09:05:00Z"),
            ev(EVENT_WEB_BLUR, None, "2026-07-03T09:06:00Z"),
        ];
        for min in 0..25 {
            let at = format!("2026-07-03T10:{min:02}:00Z");
            events.push(ev(EVENT_FOCUS, Some(["A", "B"][min % 2]), &at));
        }
        events.push(ev(EVENT_BLUR, None, "2026-07-03T10:25:00Z"));
        let sleep = sleep_log(
            &[
                ("2026-07-02T11:00:00Z", "2026-07-02T12:10:00Z"), // 10m of it in the window
                ("2026-07-03T10:00:10Z", "2026-07-03T10:00:40Z"), // 30s of A
            ],
            ts("2026-07-03T11:58:00Z"),
        );

        let s = summarize(&events, 1, now, Some(&sleep), 4);
        assert_eq!((s.days, s.open_now), (1, 4));
        assert_eq!((s.opened, s.closed, s.killed), (3, 1, 1));
        assert_eq!((s.frozen, s.thawed), (1, 1));
        assert_eq!((s.switches, s.web_views, s.web_sessions), (25, 3, 1));
        let days: Vec<_> = s.opens_by_day.iter().map(|d| (&*d.day, d.count)).collect();
        assert_eq!(days, [("2026-07-02", 1), ("2026-07-03", 2)]);
        assert_eq!(s.time_until.as_deref(), Some("2026-07-03T11:58:00+00:00"));
        assert_eq!(s.slept_secs, 10 * 60 + 30);
        let time = |session: &str, secs| SessionTime {
            session: session.to_string(),
            secs,
        };
        assert_eq!(
            s.active_by_session,
            [time("A", 13 * 60 - 30), time("B", 12 * 60)]
        );
        assert_eq!(s.active_total_secs, 25 * 60 - 30);
        assert_eq!(s.web_by_session, [time("W", 5 * 60)]);
        assert_eq!(s.web_total_secs, 5 * 60);

        // Newest first, 20 at most, and the two streams apart.
        assert_eq!(s.recent_sessions.len(), 20);
        assert_eq!(s.recent_sessions[0].event, EVENT_BLUR);
        assert_eq!(s.recent_sessions[1].ts, "2026-07-03T10:24:00Z");
        let web: Vec<_> = s.recent_web.iter().map(|e| &*e.event).collect();
        assert_eq!(
            web,
            [
                EVENT_WEB_BLUR,
                EVENT_WEB_VIEW,
                EVENT_WEB_VIEW,
                EVENT_WEB_VIEW
            ]
        );
    }

    /// `days` comes from a query string, and chrono panics on a duration that is too long.
    #[test]
    fn any_number_of_days_is_accepted() {
        let now = ts("2026-07-03T12:00:00Z");
        for (asked, used) in [(i64::MAX, ALL_TIME_DAYS), (0, 1), (i64::MIN, 1)] {
            assert_eq!(summarize(&[], asked, now, None, 0).days, used);
        }
    }

    /// Prometheus reads any decrease of a counter as a reset. The machine sleeps with a window
    /// focused: the total must not hold that sleep at any reading, or the next takes it back.
    #[test]
    fn active_time_never_falls_as_sleep_becomes_known() {
        let events = [
            ev(EVENT_FOCUS, Some("A"), "2026-07-02T10:00:00Z"),
            ev(EVENT_FOCUS, Some("B"), "2026-07-02T19:05:00Z"),
        ];
        let events: Vec<_> = events.iter().collect();
        let night = ("2026-07-02T10:30:00Z", "2026-07-02T19:00:00Z");
        let mut last = 0;
        for (spans, known_until, a_mins) in [
            (&[][..], "2026-07-02T10:20:00Z", 20),
            // Asked just after the wake, which the power log had not written yet.
            (&[][..], "2026-07-02T10:30:00Z", 30),
            (&[night][..], "2026-07-02T19:03:00Z", 33),
            (&[night][..], "2026-07-02T19:15:00Z", 35),
        ] {
            let sleep = sleep_log(spans, ts(known_until));
            let (per, total) = accumulate_time(&events, EVENT_FOCUS, EVENT_BLUR, &sleep);
            let a = per.iter().find(|s| s.session == "A").unwrap().secs;
            assert_eq!(a, a_mins * 60, "known until {known_until}");
            assert!(total >= last, "fell at {known_until}");
            last = total;
        }
    }

    #[test]
    fn time_is_left_out_until_sleep_is_known() {
        let now = ts("2026-07-02T12:00:00Z");
        let events = [ev(EVENT_FOCUS, Some("A"), "2026-07-02T10:00:00Z")];
        let stats = summarize(&events, 7, now, None, 0);
        assert_eq!(stats.switches, 1);
        assert_eq!(stats.time_until, None);
        assert!(stats.active_by_session.is_empty());
        assert_eq!(stats.active_total_secs, 0);
    }

    /// A log file of its own, removed with the test.
    struct LogFile(PathBuf);

    impl LogFile {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("hive-log-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir.join("activity.jsonl"))
        }

        fn append(&self, bytes: &[u8]) {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.0)
                .unwrap();
            file.write_all(bytes).unwrap();
        }

        /// What a reader that never saw this file before makes of it.
        fn read_whole(&self) -> ActivityLog {
            let mut log = ActivityLog::default();
            log.refresh(&self.0);
            log
        }
    }

    impl Drop for LogFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    fn sessions(log: &ActivityLog) -> Vec<&str> {
        log.events
            .iter()
            .map(|e| e.entry.session.as_deref().unwrap_or(""))
            .collect()
    }

    fn focus_line(session: &str, at: &str) -> String {
        entry_line(&ev(EVENT_FOCUS, Some(session), at).entry).unwrap()
    }

    /// Reading the log piece by piece gives the numbers of one full read, wherever a read
    /// happens to fall: also in the middle of a line, or of a character.
    #[test]
    fn incremental_stats_equal_a_full_compute() {
        let kinds = [
            EVENT_WINDOW_OPEN,
            EVENT_FOCUS,
            EVENT_WEB_VIEW,
            EVENT_BLUR,
            EVENT_FOCUS,
            EVENT_WEB_BLUR,
            EVENT_WINDOW_FREEZE,
            EVENT_WINDOW_THAW,
            EVENT_FOCUS,
            EVENT_SESSION_KILL,
            EVENT_WINDOW_CLOSE,
        ];
        let start = ts("2026-07-01T00:00:00Z");
        let mut bytes = Vec::new();
        for i in 0..400_i64 {
            let at = start + chrono::Duration::seconds(i * 997);
            let session = format!("🐝 proj-{}", i % 7);
            let entry = ActivityEntry::new(kinds[i as usize % kinds.len()], at)
                .with("sid", &session, "1", "título");
            bytes.extend(entry_line(&entry).unwrap().into_bytes());
            match i {
                100 => bytes.extend(b"{\"ts\":\"glued\"}{\"ts\":\"line\"}\n"),
                200 => bytes.extend(b"\xff not utf-8\n\n"),
                _ => {}
            }
        }
        let now = start + chrono::Duration::seconds(400 * 997);
        let sleep = sleep_log(
            &[
                ("2026-07-02T01:00:00Z", "2026-07-02T06:30:00Z"),
                ("2026-07-03T02:00:00Z", "2026-07-03T02:10:00Z"),
            ],
            now,
        );

        let file = LogFile::new("incremental");
        let mut log = ActivityLog::default();
        for piece in bytes.chunks(331) {
            file.append(piece);
            log.refresh(&file.0);
            let full = file.read_whole();
            assert_eq!(log.offset, full.offset);
            for days in [1, 3, ALL_TIME_DAYS] {
                let json = |events: &[LoggedEvent]| {
                    serde_json::to_value(summarize(events, days, now, Some(&sleep), 3)).unwrap()
                };
                assert_eq!(json(&log.events), json(&full.events), "{days} days");
            }
        }
        assert_eq!(log.events.len(), 400);
        assert_eq!(log.offset, bytes.len() as u64);
    }

    #[test]
    fn only_appended_lines_are_parsed_again() {
        let file = LogFile::new("appended");
        file.append(focus_line("A", "2026-07-02T10:00:00Z").as_bytes());
        let mut log = file.read_whole();
        // Marks what was parsed before: a reread would bring the name in the file back.
        log.events[0].entry.session = Some("kept".into());
        log.refresh(&file.0);
        file.append(focus_line("B", "2026-07-02T10:01:00Z").as_bytes());
        log.refresh(&file.0);
        assert_eq!(sessions(&log), ["kept", "B"]);
    }

    #[test]
    fn a_shrunk_replaced_rewritten_or_deleted_log_is_read_again() {
        let file = LogFile::new("replaced");
        let line = |s: &str, min: u32| focus_line(s, &format!("2026-07-02T10:{min:02}:00Z"));
        file.append((line("A", 0) + &line("B", 1)).as_bytes());
        let mut log = file.read_whole();
        assert_eq!(sessions(&log), ["A", "B"]);

        // Shorter.
        std::fs::write(&file.0, line("C", 2)).unwrap();
        log.refresh(&file.0);
        assert_eq!(sessions(&log), ["C"]);

        // Rewritten in place, and longer than what was read.
        std::fs::write(&file.0, line("D", 3) + &line("E", 4)).unwrap();
        log.refresh(&file.0);
        assert_eq!(sessions(&log), ["D", "E"]);

        // Another file under the name, whose last line is where it was.
        let other = file.0.with_extension("new");
        std::fs::write(&other, line("F", 3) + &line("E", 4)).unwrap();
        std::fs::rename(&other, &file.0).unwrap();
        log.refresh(&file.0);
        assert_eq!(sessions(&log), ["F", "E"]);

        std::fs::remove_file(&file.0).unwrap();
        log.refresh(&file.0);
        assert!(log.events.is_empty());
        file.append(line("G", 5).as_bytes());
        log.refresh(&file.0);
        assert_eq!(sessions(&log), ["G"]);
    }
}
