//! Frozen (hibernated) Claude windows — types, state persistence, and freeze/thaw lifecycle.
//!
//! A *frozen* entry is a single Claude window (one conversation) whose tmux window — and the
//! Claude process in it — has been killed to free resources, but whose conversation is
//! recoverable. We capture the Claude `session_id` so thaw can `claude --resume <id>` straight
//! back into the conversation.
//!
//! Granularity is the **window**, not the tmux session: a project session can host several
//! Claude windows, and each can be frozen/thawed independently. Freezing one window leaves the
//! session (and its other windows) alive; freezing the last window lets the session die
//! naturally. This is distinct from *skip* (skipped.txt), which keeps a session live and merely
//! excludes it from cycling.

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

use crate::common::persistence::cache_dir;
use crate::common::projects::ensure_tmux_session_named;

// ─── Types ───────────────────────────────────────────────────────────────────

/// A single frozen Claude window persisted in frozen.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FrozenEntry {
    /// Parent tmux/display session name (e.g. `🌳 Clear Session`).
    pub session_name: String,
    /// tmux window name (for display and to recreate the window).
    #[serde(default)]
    pub window_name: String,
    /// Original tmux window index (informational; ordering may differ on thaw).
    #[serde(default)]
    pub window_index: String,
    /// Working directory of the window.
    pub cwd: String,
    /// Claude conversation id to `--resume`. `None` falls back to `claude -c`.
    #[serde(default)]
    pub claude_session_id: Option<String>,
    /// `CLAUDE_CONFIG_DIR` captured from the live session (auth profile), if any.
    #[serde(default)]
    pub claude_config_dir: Option<String>,
    /// Freeform note/theme so you know why you parked it.
    #[serde(default)]
    pub note: String,
    /// RFC3339 timestamp of when it was frozen.
    pub frozen_at: String,
}

impl FrozenEntry {
    /// Stable, unique registry key. A Claude `session_id` is a UUID (globally unique); when
    /// it's missing we fall back to session+window, which is unique among live windows.
    pub fn key(&self) -> String {
        match &self.claude_session_id {
            Some(id) => id.clone(),
            None => format!("{}#{}", self.session_name, self.window_index),
        }
    }

    /// Short label for the window within its session (window name, else `win N`).
    /// Empty when no window info was captured (pre-window-level entries).
    #[allow(dead_code)] // retained + tested; no live caller since classic went
    pub fn window_label(&self) -> String {
        if !self.window_name.is_empty() {
            self.window_name.clone()
        } else if !self.window_index.is_empty() {
            format!("win {}", self.window_index)
        } else {
            String::new()
        }
    }
}

/// Top-level state file for all frozen windows, keyed by [`FrozenEntry::key`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FrozenState {
    #[serde(default)]
    pub frozen: HashMap<String, FrozenEntry>,
}

impl FrozenState {
    fn file_path() -> Option<PathBuf> {
        cache_dir().map(|p| p.join("frozen.json"))
    }

    /// Load frozen state from disk. Returns empty state on any error.
    pub fn load() -> Self {
        let Some(path) = Self::file_path() else {
            return Self::default();
        };
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        let mut state: Self = serde_json::from_str(&content).unwrap_or_else(|e| {
            crate::common::persistence::warn_unparsed(&path, &e);
            Self::default()
        });
        state.normalize_keys();
        state
    }

    /// The entries to change and save, or to decide by that one is not there: an error when
    /// the file is there and can't be read (`persistence::read_to_change`).
    pub fn load_strict() -> Result<Self> {
        let mut state: Self = crate::common::persistence::read_json_to_change(Self::file_path())?;
        state.normalize_keys();
        Ok(state)
    }

    /// Re-key every entry by [`FrozenEntry::key`] (older ones were keyed by session name), so
    /// that the map key is always what `key()` returns. Idempotent; cheap no-op when already
    /// normalized. The re-keyed map is persisted on the next freeze/thaw/discard save.
    fn normalize_keys(&mut self) {
        let needs = self.frozen.iter().any(|(k, e)| k != &e.key());
        if !needs {
            return;
        }
        let entries: Vec<FrozenEntry> = self.frozen.drain().map(|(_, e)| e).collect();
        for e in entries {
            self.frozen.insert(e.key(), e);
        }
    }

    /// Load, apply `f` and save, under a lock: two writers at once keep both changes. An
    /// error from `f`, or a file that can't be read, saves nothing. The only way to write the
    /// file.
    pub fn edit<R>(f: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
        let _lock = crate::common::persistence::write_lock("frozen.lock");
        let mut state = Self::load_strict()?;
        let out = f(&mut state)?;
        state.save()?;
        Ok(out)
    }

    /// Save frozen state to disk atomically (write .tmp, rename).
    fn save(&self) -> Result<()> {
        let path = Self::file_path().ok_or_else(|| anyhow!("Cannot determine cache directory"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &content)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn get(&self, key: &str) -> Option<&FrozenEntry> {
        self.frozen.get(key)
    }

    /// Take out the entry at `key`, unless another freeze has replaced `thawed` since.
    fn remove_thawed(&mut self, key: &str, thawed: &FrozenEntry) {
        if self
            .get(key)
            .is_some_and(|e| e.frozen_at == thawed.frozen_at)
        {
            self.frozen.remove(key);
        }
    }

    /// Entries sorted newest-frozen first, for display.
    #[allow(dead_code)] // retained + tested; no live caller since classic went
    pub fn sorted(&self) -> Vec<&FrozenEntry> {
        let mut entries: Vec<&FrozenEntry> = self.frozen.values().collect();
        entries.sort_by(|a, b| b.frozen_at.cmp(&a.frozen_at));
        entries
    }
}

// ─── Lifecycle ───────────────────────────────────────────────────────────────

/// `CLAUDE_CONFIG_DIR` in a tmux environment (`scope`: `-t =<session>` or `-g`).
fn env_config_dir(scope: &[&str]) -> Option<String> {
    let out = crate::common::tmux::command()
        .arg("show-environment")
        .args(scope)
        .arg("CLAUDE_CONFIG_DIR")
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let line = String::from_utf8_lossy(&out.stdout);
    // Either "CLAUDE_CONFIG_DIR=/path" or "-CLAUDE_CONFIG_DIR" (unset).
    line.trim()
        .strip_prefix("CLAUDE_CONFIG_DIR=")
        .map(|v| v.to_string())
}

/// Read `CLAUDE_CONFIG_DIR` from a live tmux session's environment, if set.
pub(crate) fn capture_config_dir(session_name: &str) -> Option<String> {
    env_config_dir(&["-t", &crate::common::tmux::exact(session_name)])
}

/// What to type before `claude` so that it runs under the DEFAULT profile in `session`:
/// a window inherits the session's `CLAUDE_CONFIG_DIR` (or the server's), and `-e` can
/// only set one. Empty when there is nothing to undo, so an alias for `claude` still works.
pub(crate) fn default_profile_prefix(session: &str) -> &'static str {
    if capture_config_dir(session)
        .or_else(|| env_config_dir(&["-g"]))
        .is_some()
    {
        "env -u CLAUDE_CONFIG_DIR "
    } else {
        ""
    }
}

/// The profile (`None` = the default) a conversation runs under, from where its
/// transcript is. A cross-profile fork leaves a copy under the same id, so with several
/// the session's own profile wins when it holds one, else the newest copy.
pub(crate) fn transcript_profile(id: &str, session: Option<String>) -> Option<Option<String>> {
    let mut copies = crate::common::jsonl::transcripts_of(id);
    copies.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
    let profiles: Vec<Option<String>> = copies
        .iter()
        .map(|p| crate::common::fork::config_dir_of(p))
        .collect();
    if profiles.contains(&session) {
        return Some(session);
    }
    profiles.last().cloned()
}

/// What to freeze: a single Claude window identified within its parent session.
#[derive(Debug, Clone)]
pub struct FreezeTarget {
    pub session_name: String,
    pub window_index: String,
    pub window_name: String,
    /// The pane its Claude was seen in (`%12`): what is killed, once it is known to hold the
    /// conversation still.
    pub pane_id: Option<String>,
    pub cwd: String,
    pub claude_session_id: Option<String>,
    /// Set when the window runs on another machine: the freeze is then done THERE, through
    /// its own dashboard, and `session_name` is that machine's own name for the session.
    pub host: Option<String>,
}

/// Freeze one Claude window: record its resume metadata, then kill just that tmux window.
///
/// The parent session and its other windows are left running; if this was the session's last
/// window, tmux destroys the (now empty) session on its own. Returns the new entry's key.
///
/// A target with a `host` is another machine's window: that machine is asked to do all of
/// the above, nothing is recorded or killed here, and the conversation's id is returned.
pub fn freeze_window(target: &FreezeTarget, note: &str) -> Result<String> {
    // Another machine's window: it freezes it, and keeps the entry. Nothing is recorded
    // or killed here.
    if let Some(host) = &target.host {
        crate::common::federation::proxy_post(
            host,
            "/api/freeze",
            &serde_json::json!({
                "session": target.session_name,
                "window_index": target.window_index,
                "window_name": target.window_name,
                "cwd": target.cwd,
                "session_id": target.claude_session_id,
                "note": note,
            }),
        )?;
        return Ok(target.claude_session_id.clone().unwrap_or_default());
    }
    // The entry below is written BEFORE the window is killed, so a target that names no
    // session on this tmux server must stop here: otherwise it leaves a frozen entry for a
    // window that was never ours. That is exactly what a remote row's placement
    // (`"<session> @<host>"`) is, should one ever get past the callers' own checks.
    let here = crate::common::tmux::command()
        .args([
            "has-session",
            "-t",
            &crate::common::tmux::exact(&target.session_name),
        ])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !here {
        return Err(anyhow!(
            "no tmux session '{}' on this machine — nothing was frozen",
            target.session_name
        ));
    }
    // Capture the auth profile before we touch the window.
    // The transcript's own profile first: a window can run under another one than its
    // session (`hive ask` / `hive fork` set it per window), and resuming under the
    // session's then says "No conversation found".
    let of_session = capture_config_dir(&target.session_name);
    let claude_config_dir = target
        .claude_session_id
        .as_deref()
        .and_then(|id| transcript_profile(id, of_session.clone()))
        .unwrap_or(of_session);

    // Last thing before the entry is written: the target may be as old as the note is long.
    let nothing = "nothing was frozen";
    let kill = match (&target.claude_session_id, &target.pane_id) {
        (Some(id), seen) => {
            crate::common::conversations::pane_to_kill(id, seen.as_deref(), nothing)?
        }
        (None, Some(pane)) => pane.clone(),
        (None, None) => return Err(anyhow!("no conversation and no pane given: {nothing}")),
    };
    let entry = FrozenEntry {
        session_name: target.session_name.clone(),
        window_name: target.window_name.clone(),
        window_index: target.window_index.clone(),
        cwd: target.cwd.clone(),
        claude_session_id: target.claude_session_id.clone(),
        claude_config_dir,
        note: note.trim().to_string(),
        frozen_at: chrono::Utc::now().to_rfc3339(),
    };
    let key = entry.key();

    FrozenState::edit(|s| Ok(s.frozen.insert(key.clone(), entry)))?;
    // A sleeping one is set aside for good now, with the wait it slept for, and its window goes
    // like any other.
    if let Some(id) = &target.claude_session_id {
        // The entry above wins over the record, should this fail.
        let _ = crate::common::asleep::forget(id);
    }

    // `session_name` here is where the window is RUNNING (the live tmux placement), recorded
    // as observed; the kill below goes by pane id. When it
    // disagrees with the parent that owns the cwd, say so: thaw restores by the cwd's
    // owner (see `restore_session_name`), and this is the moment the divergence appears.
    let owner = crate::common::registry::resolve_parent_session_name(
        &target.cwd,
        &crate::common::worktree::WorktreeState::load(),
        &crate::common::projects::ProjectRegistry::load(),
    );
    if let Some(owner) = owner {
        if owner != target.session_name {
            crate::common::debug::debug_log(&format!(
                "freeze: window is in session '{}' but cwd '{}' belongs to '{}' — thaw will restore to the owner",
                target.session_name, target.cwd, owner
            ));
        }
    }

    // This window now lives in frozen.json; drop it from the "currently open" recovery
    // snapshot so it isn't double-listed, and log the freeze.
    if let Some(sid) = &target.claude_session_id {
        crate::common::activity::remove_window(sid);
        crate::common::activity::log_window_freeze(sid, &target.session_name);
    }

    // Kill just this window — frees the Claude process. The conversation JSONL on disk is
    // untouched, so it stays resumable.
    let killed = crate::common::tmux::command()
        .args(["kill-window", "-t", &kill])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !killed {
        crate::common::debug::debug_log(&format!(
            "freeze: kill-window returned non-zero for '{kill}' (may already be gone)"
        ));
    }
    Ok(key)
}

/// Where a frozen window should be restored TO.
///
/// `entry.session_name` records where the window happened to be *running* when it was
/// frozen, which is not always where the conversation belongs: a pane can sit in one
/// worktree's tmux session with its shell cwd in another (freeze captures the session
/// from the live tmux placement and the cwd from the hook payload, and nothing forces
/// them to agree). Restoring by that name reopens the conversation under a sibling
/// worktree — the right transcript, the right directory, the wrong session. The name
/// also simply goes stale: an entry can sit parked for weeks while sessions are killed,
/// recreated and renamed around it.
///
/// The cwd is the durable fact, so the owning parent's session name wins; the recorded
/// name stays as the fallback for a cwd no project or worktree claims.
///
/// Pure (states passed in) so the divergent case is unit-testable without tmux.
pub fn restore_session_name(
    entry: &FrozenEntry,
    worktrees: &crate::common::worktree::WorktreeState,
    projects: &crate::common::projects::ProjectRegistry,
) -> String {
    crate::common::registry::resolve_parent_session_name(&entry.cwd, worktrees, projects)
        .unwrap_or_else(|| entry.session_name.clone())
}

/// What to call the window a thaw opens: the conversation's title now, else the name the
/// window had when it was frozen, unless tmux had made that one up (`claude`, `2.1.319`).
/// Such a name given back with `-n` would stay.
fn thawed_window_name(title: Option<&str>, recorded: &str) -> Option<String> {
    use crate::common::tmux::{is_automatic_window_name, window_name_arg};
    title.and_then(window_name_arg).or_else(|| {
        Some(recorded)
            .filter(|name| !is_automatic_window_name(name))
            .and_then(window_name_arg)
    })
}

/// The title in the transcript this entry resumes: the copy in its own profile.
fn title_on_disk(entry: &FrozenEntry) -> Option<String> {
    let id = entry.claude_session_id.as_deref()?;
    crate::common::jsonl::transcripts_of(id)
        .into_iter()
        .find(|p| crate::common::fork::config_dir_of(p) == entry.claude_config_dir)
        .and_then(|p| crate::common::jsonl::read_conversation_meta(&p).1)
}

/// Thaw a frozen window: re-add it to its session (or recreate the session) and resume.
///
/// Returns the session name to switch to. An error means that no window was opened and the
/// entry stays, or that the conversation runs again but a file could not be changed; it says so.
pub fn thaw_window(key: &str) -> Result<String> {
    thaw_window_in(key, false)
}

/// [`thaw_window`], optionally in the `background`: the new window is not made its
/// session's current one, so a client sitting in that session keeps its screen. Used
/// by the wake of a waiting manager (`reports::wake_if_due`): nobody asked to be moved.
pub fn thaw_window_in(key: &str, background: bool) -> Result<String> {
    // Strict: "no frozen window" must not be the answer of a file that can't be read, and a
    // thaw that can't take its entry out would open a second window the next time.
    let entry = FrozenState::load_strict()?
        .frozen
        .get(key)
        .cloned()
        .ok_or_else(|| anyhow!("no frozen window for key '{key}'"))?;
    if let Some(id) = &entry.claude_session_id {
        crate::common::foreman::check(id)?;
    }
    crate::common::foreman::check_folder(&entry.cwd)?;

    // Restore by the cwd's owner, not by where the window happened to live at freeze
    // time — see `restore_session_name`.
    let session_name = restore_session_name(
        &entry,
        &crate::common::worktree::WorktreeState::load(),
        &crate::common::projects::ProjectRegistry::load(),
    );
    if session_name != entry.session_name {
        crate::common::debug::debug_log(&format!(
            "thaw: '{}' owns cwd '{}'; frozen entry recorded session '{}' — restoring to the owner",
            session_name, entry.cwd, entry.session_name
        ));
    }

    let startup = match &entry.claude_session_id {
        Some(id) => format!(
            "claude{} --resume {id}",
            crate::common::registry::tier_flags(
                crate::common::registry::ConversationSidecar::load()
                    .conversations
                    .get(id)
            )
        ),
        None => crate::common::foreman::without_continue("claude -c", &entry.cwd),
    };
    let startup = match &entry.claude_config_dir {
        Some(_) => startup,
        None => format!("{}{startup}", default_profile_prefix(&session_name)),
    };

    // Exact match — a bare `-t` prefix-matches a longer session name (see `tmux::exact`),
    // which would thaw the window into a different project's session.
    let tmux_target = crate::common::tmux::exact(&session_name);
    let session_alive = crate::common::tmux::command()
        .args(["has-session", "-t", &tmux_target])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    let window_name = thawed_window_name(title_on_disk(&entry).as_deref(), &entry.window_name);
    if session_alive {
        // Add a new window to the existing session and resume in it.
        let mut cmd = crate::common::tmux::command();
        cmd.args(["new-window", "-t", &tmux_target]);
        if let Some(name) = &window_name {
            cmd.args(["-n", name]);
        }
        cmd.args(["-c", &entry.cwd]);
        // New windows inherit the session environment, but pass it explicitly too in case the
        // live session was created without it.
        if let Some(dir) = &entry.claude_config_dir {
            cmd.arg("-e").arg(format!("CLAUDE_CONFIG_DIR={dir}"));
        }
        // In the background the window is not the active one, so the keys go to the
        // pane id `-P` prints, never to "the session's active pane".
        if background {
            cmd.args(["-d", "-P", "-F", "#{pane_id}"]);
        }
        let out = cmd.output().ok().filter(|o| o.status.success());
        let Some(out) = out else {
            return Err(anyhow!(
                "Failed to add window to session '{}'",
                session_name
            ));
        };
        // new-window makes the new window active; send the resume command to its
        // active PANE (`tmux_target` is a session target — send-keys rejects it).
        let pane = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let keys_to = if background && pane.starts_with('%') {
            pane
        } else {
            crate::common::tmux::exact_active_pane(&session_name)
        };
        let _ = crate::common::tmux::command()
            .args(["send-keys", "-t", &keys_to, &startup, "Enter"])
            .output();
    } else {
        // Session is gone (last window was frozen) — recreate it with this window.
        let env: Vec<(String, String)> = match &entry.claude_config_dir {
            Some(dir) => vec![("CLAUDE_CONFIG_DIR".to_string(), dir.clone())],
            None => Vec::new(),
        };
        if !ensure_tmux_session_named(
            &session_name,
            &entry.cwd,
            Some(&startup),
            &env,
            window_name.as_deref(),
        ) {
            return Err(anyhow!("Failed to recreate session '{}'", session_name));
        }
    }

    // Of the file as it is now: others may have been frozen since it was read above. This
    // one too, again, and that entry is not the one just used.
    let mut recorded = FrozenState::edit(|s| {
        s.remove_thawed(key, &entry);
        Ok(())
    });
    if let Some(sid) = &entry.claude_session_id {
        crate::common::activity::log_window_thaw(sid, &session_name);
        // Running again also ends a `hive wait`: thawed by its wake or by hand, it is
        // no longer waiting, and a later freeze by hand must not be woken by a report.
        if let Err(e) = crate::common::registry::ConversationSidecar::edit(sid, |o| {
            o.return_to_now();
            o.wait = None;
        }) {
            recorded = recorded.and(Err(e));
        }
        // Reports that arrived while it was frozen are announced once Claude is up.
        crate::common::reports::deliver_after_reopen(sid);
    }
    // The window is back whatever happened to the files, and the error must not read as if it
    // were not.
    recorded.map_err(|e| {
        anyhow!("the conversation runs again in '{session_name}', but that wasn't recorded: {e}")
    })?;
    Ok(session_name)
}

/// Discard a frozen window without restoring it (conversation history stays on disk).
pub fn discard_frozen(key: &str) -> Result<bool> {
    if FrozenState::load_strict()?.get(key).is_none() {
        return Ok(false);
    }
    let removed = FrozenState::edit(|s| Ok(s.frozen.remove(key).is_some()))?;
    if removed {
        // A spawned child discarded before it reported: its manager may be waiting.
        crate::common::reports::note_ended(key, "discarded while frozen");
    }
    Ok(removed)
}

/// Human-friendly "2h ago" style relative time from an RFC3339 timestamp.
pub fn relative_time(rfc3339: &str) -> String {
    let Ok(then) = chrono::DateTime::parse_from_rfc3339(rfc3339) else {
        return String::new();
    };
    let now = chrono::Utc::now();
    let secs = (now - then.with_timezone(&chrono::Utc))
        .num_seconds()
        .max(0);
    match secs {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::common::projects::{ProjectConfig, ProjectRegistry};
    use crate::common::worktree::{WorktreeEntry, WorktreeState};

    #[test]
    fn a_thawed_window_is_named_after_the_conversation_not_its_program() {
        let name = |title, recorded| thawed_window_name(title, recorded);
        assert_eq!(name(Some("Mistral"), "claude").as_deref(), Some("Mistral"));
        // Renamed while frozen, or since the window last showed it: the title wins.
        assert_eq!(name(Some("New"), "Old").as_deref(), Some("New"));
        assert_eq!(name(None, "Old").as_deref(), Some("Old"));
        // Nothing to say: left to tmux, so the hook's mirror still finds it unpinned.
        assert_eq!(name(None, "2.1.263"), None);
        assert_eq!(name(None, ""), None);
    }

    /// Two worktrees of one project, each with its own registered tmux session — the
    /// shape that produced the real mis-restore (a sos-avatar conversation frozen from
    /// a window living in the live-avatar session).
    fn avateen_worktrees() -> WorktreeState {
        let mut w = WorktreeState::default();
        for branch in ["sos-avatar", "live-avatar"] {
            let e: WorktreeEntry = serde_json::from_str(&format!(
                r#"{{"project_key":"avateen","branch":"{branch}","worktree_type":"worktree","path":"/home/u/wt/avateen/{branch}","session_name":"📊 [avateen] {branch}","created_at":""}}"#
            ))
            .unwrap();
            w.worktrees
                .insert(WorktreeState::make_key("avateen", branch), e);
        }
        w
    }

    fn avateen_projects() -> ProjectRegistry {
        let mut r = ProjectRegistry::default();
        let c: ProjectConfig =
            serde_json::from_str(r#"{"emoji":"📊","project_root":"/home/u/avateen"}"#).unwrap();
        r.projects.insert("avateen".to_string(), c);
        r
    }

    #[test]
    fn test_restore_session_prefers_cwd_owner_over_recorded_session() {
        // Recorded: running in live-avatar's session. Real home: sos-avatar (the cwd).
        // Restoring by the recorded name reopens the conversation under the wrong
        // worktree — the whole point of resolving from the cwd instead.
        let mut e = entry("📊 [avateen] live-avatar", "1", Some("abc"), "");
        e.cwd = "/home/u/wt/avateen/sos-avatar".to_string();
        assert_eq!(
            restore_session_name(&e, &avateen_worktrees(), &avateen_projects()),
            "📊 [avateen] sos-avatar"
        );
    }

    #[test]
    fn test_restore_session_agreeing_entry_is_unchanged() {
        let mut e = entry("📊 [avateen] sos-avatar", "1", Some("abc"), "");
        e.cwd = "/home/u/wt/avateen/sos-avatar/avatar-lab".to_string();
        assert_eq!(
            restore_session_name(&e, &avateen_worktrees(), &avateen_projects()),
            "📊 [avateen] sos-avatar"
        );
    }

    #[test]
    fn test_restore_session_falls_back_when_cwd_unclaimed() {
        // No project or worktree owns the cwd — the recorded name is all we have.
        let mut e = entry("scratch", "1", Some("abc"), "");
        e.cwd = "/totally/foreign/path".to_string();
        assert_eq!(
            restore_session_name(&e, &avateen_worktrees(), &avateen_projects()),
            "scratch"
        );
    }

    fn entry(session: &str, window_idx: &str, sid: Option<&str>, ts: &str) -> FrozenEntry {
        FrozenEntry {
            session_name: session.to_string(),
            window_name: "claude".to_string(),
            window_index: window_idx.to_string(),
            cwd: "/tmp/proj".to_string(),
            claude_session_id: sid.map(|s| s.to_string()),
            claude_config_dir: None,
            note: "blocked on API".to_string(),
            frozen_at: ts.to_string(),
        }
    }

    #[test]
    fn key_prefers_session_id_else_session_window() {
        let with_id = entry(
            "🌳 Clear Session",
            "1",
            Some("abc-123"),
            "2026-06-12T10:00:00Z",
        );
        assert_eq!(with_id.key(), "abc-123");
        let no_id = entry("🌳 Clear Session", "2", None, "2026-06-12T10:00:00Z");
        assert_eq!(no_id.key(), "🌳 Clear Session#2");
    }

    #[test]
    fn a_thaw_leaves_the_entry_of_a_later_freeze() {
        let thawed = entry("s", "1", Some("sid"), "2026-06-12T10:00:00Z");
        let again = entry("s", "1", Some("sid"), "2026-06-12T10:00:05Z");
        let mut state = FrozenState::default();
        state.frozen.insert("sid".into(), again.clone());
        state.remove_thawed("sid", &thawed);
        assert!(state.get("sid").is_some());
        state.remove_thawed("sid", &again);
        assert!(state.get("sid").is_none());
    }

    #[test]
    fn frozen_state_roundtrip_keyed_by_window() {
        let mut state = FrozenState::default();
        // Two windows of the SAME session frozen independently.
        for (idx, sid) in [("1", "sid-1"), ("2", "sid-2")] {
            let e = entry("🌳 Clear Session", idx, Some(sid), "2026-06-12T10:00:00Z");
            state.frozen.insert(e.key(), e);
        }
        let json = serde_json::to_string(&state).unwrap();
        let back: FrozenState = serde_json::from_str(&json).unwrap();
        assert_eq!(back.frozen.len(), 2);
        assert_eq!(back.get("sid-1").unwrap().window_index, "1");
        assert_eq!(back.get("sid-2").unwrap().window_index, "2");
    }

    #[test]
    fn normalize_rekeys_legacy_session_keyed_entries() {
        // Legacy file: map keyed by session name, entry carries a conversation id and no
        // window info. After normalize, the map key must equal entry.key() (the sid).
        let legacy = r#"{
            "frozen": {
                "🌳 [clear-session] CSD-2629": {
                    "session_name": "🌳 [clear-session] CSD-2629",
                    "cwd": "/proj",
                    "claude_session_id": "a41e043a",
                    "note": "After prod deploy",
                    "frozen_at": "2026-06-12T14:22:32Z"
                }
            }
        }"#;
        let mut state: FrozenState = serde_json::from_str(legacy).unwrap();
        // Before normalize: keyed by session name, lookup by sid misses.
        assert!(state.get("a41e043a").is_none());
        state.normalize_keys();
        // After: keyed by sid, so the picker's get(entry.key()) resolves.
        let e = state.get("a41e043a").expect("re-keyed by sid");
        assert_eq!(e.note, "After prod deploy");
        assert_eq!(e.window_label(), ""); // no window info → no suffix
        assert_eq!(state.frozen.len(), 1);
    }

    #[test]
    fn sorted_is_newest_first() {
        let mut state = FrozenState::default();
        for (sid, ts) in [("a", "2026-06-10T10:00:00Z"), ("b", "2026-06-12T10:00:00Z")] {
            let e = entry("s", "1", Some(sid), ts);
            state.frozen.insert(e.key(), e);
        }
        let sorted = state.sorted();
        assert_eq!(sorted[0].claude_session_id.as_deref(), Some("b"));
        assert_eq!(sorted[1].claude_session_id.as_deref(), Some("a"));
    }

    #[test]
    fn relative_time_buckets() {
        let now = chrono::Utc::now();
        let five_min = (now - chrono::Duration::minutes(5)).to_rfc3339();
        assert_eq!(relative_time(&five_min), "5m ago");
        let three_hours = (now - chrono::Duration::hours(3)).to_rfc3339();
        assert_eq!(relative_time(&three_hours), "3h ago");
        let two_days = (now - chrono::Duration::days(2)).to_rfc3339();
        assert_eq!(relative_time(&two_days), "2d ago");
        assert_eq!(relative_time("garbage"), "");
    }
}
