//! Detection of individual Claude instances across tmux windows/panes.
//!
//! A single tmux session can host several Claude instances — one per window (or pane),
//! often all in the same working directory (e.g. multiple `claude` windows in one project
//! session). The rest of hive historically assumed one Claude per tmux session: both the
//! TUI and the web server walked the pane tree and stopped at the first Claude they found.
//!
//! This module is the shared source of truth that replaces those duplicated walks. It
//! enumerates *every* Claude-running pane and resolves each one to its conversation by
//! linking the tmux pane id to the Claude `session_id` that hooks recorded in
//! [`SessionState::tmux_pane`]. Since a `session_id` is exactly the `<session_id>.jsonl`
//! basename, that link lets consumers load the correct transcript and status per instance,
//! even when instances share a cwd.
//!
//! When a pane has no recorded pane id yet (e.g. a session that hasn't fired a hook since
//! upgrading), resolution falls back to the most-recently-active hook session for the cwd —
//! the same behaviour as before, with the same same-cwd ambiguity.

use std::collections::HashMap;
use std::path::Path;

use sysinfo::System;

use crate::common::process::{
    build_children_map, build_cmdline_map, collect_descendants, get_process_info, is_claude_process,
};
use crate::common::types::TmuxSession;
use crate::ipc::messages::{HookState, SessionState};

/// A single Claude instance running in a specific tmux pane.
#[derive(Debug, Clone)]
pub struct ClaudeInstance {
    /// tmux session name the pane belongs to.
    pub session_name: String,
    /// tmux window index (string, as tmux reports it).
    pub window_index: String,
    /// tmux window name.
    pub window_name: String,
    /// tmux global pane id (e.g. "%1").
    pub pane_id: String,
    /// Working directory of the pane.
    pub cwd: String,
    /// Resolved Claude session id (the `<session_id>.jsonl` basename), when known.
    pub session_id: Option<String>,
    /// True when `session_id` is the hook session of the DIRECTORY, not of this pane: the
    /// last conversation that fired a hook there, which a window just opened is not.
    pub session_from_cwd: bool,
    /// True when this cwd hosts more than one Claude window. A window with no pane-bound
    /// hook session can't be told apart from its siblings by cwd alone, so callers must not
    /// borrow a sibling's session/status via the cwd fallback when this is set.
    pub cwd_shared: bool,
    /// No Claude runs here: the pane shows the quick view of `session_id`, which was put to
    /// sleep (`common::asleep`). It holds its conversation like a Claude does, so whatever
    /// asks who is in a session or a directory must see it.
    pub asleep: bool,
    /// PIDs of the Claude pane's process tree (the pane pid + descendants).
    pub pids: Vec<u32>,
}

/// Index over hook state for resolving a pane (or cwd) to its recorded Claude session.
///
/// Two indexes are built once per gather pass: by tmux pane id (the precise link) and by
/// cwd (the legacy fallback). Both keep the most-recently-active session when keys collide.
pub struct HookIndex<'a> {
    by_pane: HashMap<String, &'a SessionState>,
    by_cwd: HashMap<String, &'a SessionState>,
}

impl<'a> HookIndex<'a> {
    /// Build the pane and cwd indexes from hook state.
    pub fn build(hook_state: &'a HookState) -> Self {
        let mut by_pane: HashMap<String, &SessionState> = HashMap::new();
        let mut by_cwd: HashMap<String, &SessionState> = HashMap::new();

        for session in hook_state.sessions.values() {
            if let Some(pane) = &session.tmux_pane {
                let is_newer = by_pane
                    .get(pane)
                    .is_none_or(|existing| session.last_activity > existing.last_activity);
                if is_newer {
                    by_pane.insert(pane.clone(), session);
                }
            }

            let is_newer = by_cwd
                .get(&session.cwd)
                .is_none_or(|existing| session.last_activity > existing.last_activity);
            if is_newer {
                by_cwd.insert(session.cwd.clone(), session);
            }
        }

        Self { by_pane, by_cwd }
    }

    /// Resolve the hook session for a pane: prefer an exact pane-id match, fall back to cwd.
    pub fn resolve(&self, pane_id: &str, cwd: &str) -> Option<&'a SessionState> {
        self.by_pane
            .get(pane_id)
            .copied()
            .or_else(|| self.by_cwd.get(cwd).copied())
    }

    /// Resolve strictly by tmux pane id — the precise link, with no cwd fallback. Use when a
    /// cwd may host several Claude windows, where the cwd fallback would borrow whichever
    /// sibling happens to be most recently active.
    pub fn resolve_pane(&self, pane_id: &str) -> Option<&'a SessionState> {
        self.by_pane.get(pane_id).copied()
    }
}

/// Walk every pane of every tmux session and return one [`ClaudeInstance`] per pane that is
/// running a Claude process.
///
/// `session_id` is resolved from the pane's own hook session first; the cwd fallback is
/// applied afterwards and *only* for cwds hosting a single Claude window — a shared cwd can't
/// disambiguate sibling windows, so such a window is left with `session_id == None` and
/// `cwd_shared == true` rather than borrowing a neighbour's identity.
///
/// `children_map` should be built once per gather pass (see
/// [`crate::common::process::build_children_map`]) so the descendant walk is in-memory.
pub fn detect_claude_instances(
    sessions: &[TmuxSession],
    sys: &System,
    children_map: &HashMap<u32, Vec<u32>>,
    hook_index: &HookIndex,
    cmdlines: &HashMap<u32, String>,
) -> Vec<ClaudeInstance> {
    let mut instances = Vec::new();

    for session in sessions {
        for window in &session.windows {
            for pane in &window.panes {
                let mut pids = vec![pane.pid];
                collect_descendants(children_map, pane.pid, &mut pids);

                // First: the path of the hive that draws it may well say "claude".
                let view = pids
                    .iter()
                    .filter_map(|pid| cmdlines.get(pid))
                    .find_map(|cmd| crate::common::asleep::view_id(cmd));
                let has_claude = pids.iter().any(|&pid| {
                    get_process_info(sys, pid)
                        .map(|info| is_claude_process(&info))
                        .unwrap_or(false)
                });
                if !has_claude && view.is_none() {
                    continue;
                }

                // Pane-bound match only here; the cwd fallback is resolved below, where we
                // know whether the cwd is shared by multiple Claude windows.
                let asleep = view.is_some();
                let session_id = view.or_else(|| {
                    hook_index
                        .resolve_pane(&pane.id)
                        .map(|s| s.session_id.clone())
                });

                instances.push(ClaudeInstance {
                    session_name: session.name.clone(),
                    window_index: window.index.clone(),
                    window_name: window.name.clone(),
                    pane_id: pane.id.clone(),
                    cwd: pane.cwd.clone(),
                    session_id,
                    session_from_cwd: false,
                    cwd_shared: false,
                    asleep,
                    pids,
                });
            }
        }
    }

    fill_from_cwd(&mut instances, hook_index);
    instances
}

/// Flag cwds hosting more than one Claude window, then fill in session ids from the cwd
/// fallback only where it's unambiguous (a single Claude window for that cwd), marked as
/// such: it is the directory's last conversation, not proven to be this window's.
fn fill_from_cwd(instances: &mut [ClaudeInstance], hook_index: &HookIndex) {
    let mut cwd_counts: HashMap<String, usize> = HashMap::new();
    for inst in instances.iter() {
        *cwd_counts.entry(inst.cwd.clone()).or_default() += 1;
    }
    for inst in instances.iter_mut() {
        inst.cwd_shared = cwd_counts.get(&inst.cwd).copied().unwrap_or(0) > 1;
        if inst.session_id.is_none() && !inst.cwd_shared {
            inst.session_id = hook_index
                .resolve(&inst.pane_id, &inst.cwd)
                .map(|s| s.session_id.clone());
            inst.session_from_cwd = inst.session_id.is_some();
        }
    }
}

/// Detect every live Claude instance across all tmux sessions, building the heavy
/// inputs (process table, children map, hook index) on demand. One-shot — not for
/// per-refresh use, where the caller should reuse a long-lived `System` and build the
/// indexes once. Returns empty if tmux isn't running.
pub fn detect_all_instances() -> Vec<ClaudeInstance> {
    let sessions = crate::common::tmux::get_tmux_sessions().unwrap_or_default();
    detect_instances_in(&sessions, &build_cmdline_map())
}

/// [`detect_all_instances`] over a listing the caller already has: the gather calls it on
/// every refresh and keeps the listing for the session view.
/// `cmdlines`: every process's argv, which the gather has too.
pub fn detect_instances_in(
    sessions: &[TmuxSession],
    cmdlines: &HashMap<u32, String>,
) -> Vec<ClaudeInstance> {
    if sessions.is_empty() {
        return Vec::new();
    }
    let sys = System::new_all();
    let children_map = build_children_map();
    let hook_state = HookState::load();
    let hook_index = HookIndex::build(&hook_state);
    detect_claude_instances(sessions, &sys, &children_map, &hook_index, cmdlines)
}

/// [`detect_all_instances`] for a decision to delete something: an error when tmux can't be
/// asked. Asked again for a moment first: a server that is just ending answers with one.
pub fn detect_all_checked() -> anyhow::Result<Vec<ClaudeInstance>> {
    let mut tries = 3;
    loop {
        match crate::common::tmux::get_tmux_sessions_checked() {
            Ok(sessions) => {
                let cmdlines = build_cmdline_map();
                // This process is in it, so an empty one means that `ps` failed: views of
                // sleeping conversations would be missing here.
                if cmdlines.is_empty() {
                    anyhow::bail!("the running processes can't be listed");
                }
                return Ok(detect_instances_in(&sessions, &cmdlines));
            }
            Err(e) if tries == 1 => return Err(e),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
        tries -= 1;
    }
}

/// Every Claude that would be hit if the worktree at `dir`, whose tmux session is `session`,
/// were deleted: the ones in that session, and the ones in that directory from any other.
pub fn claudes_at(session: &str, dir: &Path) -> anyhow::Result<Vec<ClaudeInstance>> {
    let mut all = detect_all_checked()?;
    all.retain(|i| i.session_name == session || is_inside(&i.cwd, dir));
    Ok(all)
}

/// Is `cwd` the directory `dir`, or below it? Both resolved: tmux reports a pane's real path.
pub fn is_inside(cwd: &str, dir: &Path) -> bool {
    use crate::common::prune::real_path;
    real_path(Path::new(cwd)).starts_with(real_path(dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::messages::SessionStatus;

    fn session(id: &str, cwd: &str, pane: Option<&str>, activity: &str) -> SessionState {
        SessionState {
            session_id: id.to_string(),
            cwd: cwd.to_string(),
            status: SessionStatus::Working,
            needs_attention: false,
            last_activity: Some(activity.to_string()),
            tmux_pane: pane.map(|p| p.to_string()),
        }
    }

    fn state_with(sessions: Vec<SessionState>) -> HookState {
        let mut state = HookState::default();
        for s in sessions {
            state.sessions.insert(s.session_id.clone(), s);
        }
        state
    }

    fn window(pane: &str, cwd: &str, session_id: Option<&str>) -> ClaudeInstance {
        ClaudeInstance {
            session_name: "s".into(),
            window_index: "1".into(),
            window_name: String::new(),
            pane_id: pane.into(),
            cwd: cwd.into(),
            session_id: session_id.map(str::to_string),
            session_from_cwd: false,
            cwd_shared: false,
            asleep: false,
            pids: Vec::new(),
        }
    }

    /// An id taken from the directory's hook entry says so: the gather puts it below
    /// what the window's own Claude says (a window just opened is not that conversation).
    #[test]
    fn an_id_from_the_directory_is_marked_and_one_from_the_pane_is_not() {
        let state = state_with(vec![
            session("a", "/one", Some("%1"), "2025-01-01T00:00:01Z"),
            session("closed", "/two", Some("%7"), "2025-01-01T00:00:02Z"),
            session("b", "/three", Some("%3"), "2025-01-01T00:00:03Z"),
        ]);
        let index = HookIndex::build(&state);
        let mut all = vec![
            window("%1", "/one", Some("a")),
            window("%2", "/two", None),
            window("%3", "/three", Some("b")),
            window("%4", "/three", None),
        ];
        fill_from_cwd(&mut all, &index);
        assert_eq!(
            (all[0].session_id.as_deref(), all[0].session_from_cwd),
            (Some("a"), false)
        );
        assert_eq!(
            (all[1].session_id.as_deref(), all[1].session_from_cwd),
            (Some("closed"), true)
        );
        // A shared directory: no borrowing at all.
        assert!(all[3].cwd_shared && all[3].session_id.is_none() && !all[3].session_from_cwd);
    }

    #[test]
    fn a_directory_holds_what_is_below_it_and_not_its_namesake() {
        let dir = Path::new("/nowhere/wt/feat");
        assert!(is_inside("/nowhere/wt/feat", dir));
        assert!(is_inside("/nowhere/wt/feat/api", dir));
        assert!(!is_inside("/nowhere/wt/feat-2", dir));
        assert!(!is_inside("/nowhere/wt", dir));
    }

    #[test]
    fn test_resolve_prefers_pane_id_over_cwd() {
        // Two sessions in the same cwd, distinguished only by their tmux pane.
        let state = state_with(vec![
            session("a", "/proj", Some("%1"), "2025-01-01T00:00:01Z"),
            session("b", "/proj", Some("%2"), "2025-01-01T00:00:02Z"),
        ]);
        let index = HookIndex::build(&state);

        assert_eq!(index.resolve("%1", "/proj").unwrap().session_id, "a");
        assert_eq!(index.resolve("%2", "/proj").unwrap().session_id, "b");
    }

    #[test]
    fn test_resolve_falls_back_to_cwd_when_pane_unknown() {
        let state = state_with(vec![session(
            "a",
            "/proj",
            Some("%1"),
            "2025-01-01T00:00:01Z",
        )]);
        let index = HookIndex::build(&state);

        // Unknown pane id, but the cwd is known → fall back to the cwd-indexed session.
        assert_eq!(index.resolve("%99", "/proj").unwrap().session_id, "a");
    }

    #[test]
    fn test_resolve_none_when_nothing_matches() {
        let state = state_with(vec![session(
            "a",
            "/proj",
            Some("%1"),
            "2025-01-01T00:00:01Z",
        )]);
        let index = HookIndex::build(&state);

        assert!(index.resolve("%99", "/other").is_none());
    }

    #[test]
    fn test_resolve_pane_never_falls_back_to_cwd() {
        // Two windows share a cwd; only %1 reported a hook. resolve_pane must NOT hand %2's
        // (or %99's) lookup the cwd-indexed sibling — that's the status-borrowing bug.
        let state = state_with(vec![session(
            "a",
            "/proj",
            Some("%1"),
            "2025-01-01T00:00:01Z",
        )]);
        let index = HookIndex::build(&state);

        assert_eq!(index.resolve_pane("%1").unwrap().session_id, "a");
        // No pane match → None, even though the cwd is known (unlike `resolve`).
        assert!(index.resolve_pane("%2").is_none());
        assert!(index.resolve_pane("%99").is_none());
    }

    #[test]
    fn test_cwd_index_keeps_most_recent() {
        // No pane ids recorded (legacy sessions): cwd index should keep the newer one.
        let state = state_with(vec![
            session("old", "/proj", None, "2025-01-01T00:00:01Z"),
            session("new", "/proj", None, "2025-01-01T00:00:09Z"),
        ]);
        let index = HookIndex::build(&state);

        assert_eq!(index.resolve("%1", "/proj").unwrap().session_id, "new");
    }

    #[test]
    fn test_pane_index_keeps_most_recent_for_same_pane() {
        // Same pane id reused across resumed sessions: keep the most recently active.
        let state = state_with(vec![
            session("old", "/proj", Some("%1"), "2025-01-01T00:00:01Z"),
            session("new", "/proj", Some("%1"), "2025-01-01T00:00:09Z"),
        ]);
        let index = HookIndex::build(&state);

        assert_eq!(index.resolve("%1", "/proj").unwrap().session_id, "new");
    }
}
