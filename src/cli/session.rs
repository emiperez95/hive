//! Session management commands: connect, cycle, spread, collapse, start.

use anyhow::Result;

use crate::cli::sidebar::{step, Here, Lists, Prefs, Stop};
use crate::common::persistence::{load_skipped_sessions, save_skipped_sessions};
use crate::common::projects::{activate_project, connect_project, ProjectRegistry};
use crate::common::tmux::{
    display_message_for_pane, get_current_tmux_pane, get_current_tmux_session,
    get_current_tmux_session_names, get_current_tmux_window, get_other_client_sessions,
    pane_places, select_window, switch_to, switch_to_session,
};
use crate::serve::web_types::SessionView;

/// The dashboard's own list (`/api/active`), when one is running on this machine: one
/// localhost request, no other machine contacted on a keypress. It is what the sidebar
/// draws, remote rows included, already ranked — so a key that reads it visits what is on
/// screen. `None` when the dashboard is down; the keys then fall back to what tmux has.
fn dashboard_active() -> Option<Vec<SessionView>> {
    dashboard(
        crate::common::config::HiveConfig::load().web.port,
        "/api/active",
    )
}

fn dashboard<T: serde::de::DeserializeOwned>(port: u16, path: &str) -> Option<T> {
    let api = format!("127.0.0.1:{port}");
    let body = crate::common::federation::http_get_quick(&api, path).ok()?;
    serde_json::from_str(&body).ok()
}

/// Where the keypress came from, as the lists name it: a pane of an attach window is ON
/// the remote row it shows (`"<session> @<host>"`, that machine's window index).
fn shown(session: Option<String>, window: Option<String>) -> (Option<String>, Option<String>) {
    match (session, window) {
        (Some(s), Some(w)) if s == crate::common::config::REMOTE_SESSION => {
            let (s, w) = crate::common::remote::shown_position(
                &s,
                &w,
                &crate::common::remote::attach_windows(),
            );
            (Some(s), Some(w))
        }
        other => other,
    }
}

/// Say why nothing moved. A key binding has no other place for it than the status line.
fn say(what: &str) {
    let _ = crate::common::tmux::command()
        .args(["display-message", &format!("hive: {what}")])
        .status();
}

/// Go to a window: a local one by switching, a remote one by opening (or finding) the
/// window attached to it and switching to that.
fn go_to(session: &str, window: Option<&str>, host: Option<&str>) {
    let (session, window) = match host {
        Some(h) => match crate::common::remote::open_window(h, session, window.unwrap_or("0")) {
            Ok((s, w)) => (s, Some(w)),
            Err(e) => {
                say(&e.to_string());
                return;
            }
        },
        None => (session.to_string(), window.map(str::to_string)),
    };
    switch_to_session(&session);
    if let Some(w) = window {
        select_window(&session, &w);
    }
}

/// Resolve the session that owns `pane` — the pane that triggered the keybind,
/// passed as `#{pane_id}`. Falls back to the attached client's current session
/// when no pane is given (e.g. `hive cycle-next` run by hand). See
/// [`display_message_for_pane`] for why the pane must be passed explicitly.
fn current_session(pane: Option<&str>) -> Option<String> {
    match pane {
        Some(p) => display_message_for_pane(p, "#{session_name}"),
        None => get_current_tmux_session(),
    }
}

/// Resolve the window index of `pane`, falling back to the client's current window.
fn current_window(pane: Option<&str>) -> Option<String> {
    match pane {
        Some(p) => display_message_for_pane(p, "#{window_index}"),
        None => get_current_tmux_window(),
    }
}

/// The sort key the sidebar's project lists use: the project's env (auth profile),
/// then its name. A worktree session (`📊 [key] branch`) takes its project's; a
/// session no project claims sorts by its own name, in the default env.
fn project_sort_key(session: &str, projects: &ProjectRegistry) -> (String, String) {
    let tagged = match (session.find('['), session.find(']')) {
        (Some(o), Some(c)) if o < c => Some(&session[o + 1..c]),
        _ => None,
    };
    let found = tagged
        .and_then(|k| projects.projects.get_key_value(k))
        .or_else(|| {
            projects
                .projects
                .iter()
                .find(|(k, c)| ProjectRegistry::session_name(k, c) == session)
        });
    match found {
        Some((key, c)) => (
            c.auth_profile.as_deref().unwrap_or("").to_lowercase(),
            c.display_name.as_deref().unwrap_or(key).to_lowercase(),
        ),
        None => {
            let name = session.split_once(' ').map_or(session, |(_, r)| r);
            (String::new(), tagged.unwrap_or(name).to_lowercase())
        }
    }
}

/// Sessions by project, about as the Live view has them. Only for [`cycle_sessions`]: where the
/// sidebar's list is known, its order is [`step`]'s. Stable: sessions of one project keep tmux order.
fn sidebar_order(mut sessions: Vec<String>, projects: &ProjectRegistry) -> Vec<String> {
    sessions.sort_by_cached_key(|s| project_sort_key(s, projects));
    sessions
}

/// Go to the row below (or above) the current conversation, in the list that the sidebar
/// shows, or showed last. Where no sidebar was ever used, or no dashboard answers, to the next
/// session ([`cycle_sessions`]).
/// `pane` is the triggering pane (`#{pane_id}`) used to locate the current one.
pub fn run_cycle(forward: bool, pane: Option<&str>) -> Result<()> {
    let off_limits = || {
        let mut all = load_skipped_sessions();
        all.extend(get_other_client_sessions());
        all
    };
    let Some(prefs) = Prefs::saved() else {
        return cycle_sessions(forward, pane, dashboard_active(), &off_limits());
    };
    let port = crate::common::config::HiveConfig::load().web.port;
    // All at once: a person waits for this.
    let (active, frozen, projects, panes, off_limits) = std::thread::scope(|s| {
        let active = s.spawn(|| dashboard(port, "/api/active"));
        let frozen = s.spawn(|| dashboard(port, "/api/frozen"));
        let projects = s.spawn(|| dashboard(port, "/api/projects"));
        let panes = s.spawn(pane_places);
        let off_limits = off_limits();
        (
            active.join().ok().flatten(),
            frozen.join().ok().flatten(),
            projects.join().ok().flatten(),
            panes.join().unwrap_or_default(),
            off_limits,
        )
    });
    // A dashboard that has just started answers with an empty list until its first look.
    let active = active.filter(|a: &Vec<SessionView>| !a.is_empty());
    let pane_id = pane.map(str::to_string).or_else(get_current_tmux_pane);
    let at = pane_id.as_ref().and_then(|p| Some((p, panes.get(p)?)));
    let (active, projects, (pane_id, at)) = match (active, projects, at) {
        (Some(active), Some(projects), Some(at)) => (active, projects, at),
        (active, ..) => return cycle_sessions(forward, pane, active, &off_limits),
    };
    let lists = Lists {
        active,
        // Never a stop. Without them a child of a frozen one stands elsewhere, no more.
        frozen: frozen.unwrap_or_default(),
        projects,
    };
    let here = Here {
        pane: pane_id,
        at,
        remote: (at.session == crate::common::config::REMOTE_SESSION).then(|| {
            let windows = crate::common::remote::attach_windows();
            crate::common::remote::shown_position(&at.session, &at.window_index, &windows)
        }),
        panes: &panes,
    };
    match step(&prefs, &lists, &here, &off_limits, forward) {
        Some(Stop::Local(target)) => switch_to(&target),
        Some(Stop::Remote {
            host,
            session,
            window,
        }) => go_to(&session, Some(&window), Some(&host)),
        // All closed in the Projects view, for one. A key that does nothing looks broken.
        None => say("no other conversation to go to in the sidebar's list"),
    }
    Ok(())
}

/// Cycle to next/prev tmux session, one stop each, in the order of the Live view's projects.
/// `active`: the dashboard's list, for the sessions on other machines.
fn cycle_sessions(
    forward: bool,
    pane: Option<&str>,
    active: Option<Vec<SessionView>>,
    off_limits: &std::collections::HashSet<String>,
) -> Result<()> {
    let (current, _) = shown(current_session(pane), current_window(pane));
    // Sessions on other machines, from the dashboard: listed name → (host, first window).
    let remote: std::collections::HashMap<String, (String, String)> = active
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.unreachable)
        .filter_map(|s| {
            let host = s.host.clone()?;
            let first = s.windows.first()?.window_index.clone();
            Some((s.name, (host, first)))
        })
        .collect();
    let target = cycle_among(forward, current, remote.keys().cloned().collect(), |name| {
        !off_limits.contains(name)
    });
    if let Some(name) = target {
        match remote.get(&name) {
            Some((host, window)) => go_to(&name, Some(window), Some(host)),
            None => go_to(&name, None, None),
        }
    }
    Ok(())
}

/// Jump to the next non-busy Claude *window*. The unit is the window, not the
/// session: a session can host several Claude windows, so this lands precisely
/// on a free one — inside the current session first, then out to other sessions.
///
/// "Free" = a Claude window whose status isn't Working or a running background
/// workflow, in a session that isn't skipped or attached to another client.
/// Always moves forward — it's a single "jump to a free window" action.
/// `pane` is the triggering pane (`#{pane_id}`) used to locate the current window.
pub fn run_cycle_free(pane: Option<&str>) -> Result<()> {
    use crate::ipc::messages::SessionStatus;
    use sysinfo::System;

    let skipped = load_skipped_sessions();
    let other_clients = get_other_client_sessions();

    // Reuse the dashboard's per-window status resolution (the conversation
    // registry) so "busy" stays consistent across the app.
    // The dashboard's list first: it is the very list the panel draws, remote rows and
    // held-for times included. Without a dashboard, compute the local one here
    // (a full process scan: heavier than a plain cycle, but it is one keypress).
    let from_dashboard = dashboard_active();
    let on_dashboard = from_dashboard.is_some();
    let mut session_data = match from_dashboard {
        Some(views) => views,
        None => {
            let mut sys = System::new_all();
            sys.refresh_all();
            let reg = crate::common::conversations::gather_conversations_stats(&mut sys);
            crate::serve::server::gather_active_views(&reg, &sys)
        }
    };
    // `gather_active_views` leaves `attention_rank` unset — the ranking is a separate
    // pass because it does I/O (the git probe) and needs a clock. The web data thread
    // runs it every tick; a one-shot keypress has to run it itself, or every rank is
    // `None` and the sort below silently degrades to session-name order.
    //
    // `StateAges` is process-lifetime state, so a one-shot has none and `state_secs`
    // comes back `None` for every window. That only affects the tie-break *within*
    // the blocked and working tiers (longest-held first), which falls back to
    // session/window; the tiers themselves — the part that decides where you land —
    // match the panel exactly.
    if !on_dashboard {
        let mut ages = crate::serve::server::StateAges::default();
        crate::serve::server::annotate_attention(
            &mut session_data,
            &mut ages,
            &mut |cwd| {
                crate::common::worktree_health::health_for_cwd(cwd)
                    .is_some_and(|h| h.has_unreviewed_work())
            },
            std::time::Instant::now(),
        );
    }

    // Flatten to one entry per Claude window, in the SIDEBAR'S order — by attention
    // rank, not tmux order. `Ctrl+g` and the attention panel are two views of one
    // question ("where do you want me next"), and a key that answers it differently
    // from the panel in front of you is worse than either answer alone.
    //
    // The cost is the old property that a forward scan exhausted the current session
    // before leaving it. That was a consequence of tmux ordering, never the goal:
    // priority doesn't stop at a session boundary.
    let mut windows: Vec<(String, String, bool, u32)> = Vec::new(); // (session, window, free, rank)
    let mut hosts: std::collections::HashMap<String, String> = Default::default();
    for sv in &session_data {
        if let Some(h) = &sv.host {
            hosts.insert(sv.name.clone(), h.clone());
        }
        // A machine that is not answering has nothing to attach to.
        let session_blocked =
            skipped.contains(&sv.name) || other_clients.contains(&sv.name) || sv.unreachable;
        for w in &sv.windows {
            let Some((s, win, _pane)) = w.pane.clone() else {
                continue;
            };
            let busy = matches!(
                w.status,
                Some(SessionStatus::Working) | Some(SessionStatus::RunningWorkflow { .. })
            );
            // Unranked (skipped session) sorts last; it is never `free` anyway.
            let rank = w.attention_rank.unwrap_or(u32::MAX);
            windows.push((s, win, !busy && !session_blocked, rank));
        }
    }
    windows.sort_by_key(|(s, w, _, rank)| (*rank, s.clone(), w.clone()));

    if !windows.iter().any(|(_, _, free, _)| *free) {
        return Ok(());
    }

    // Locate the current window, then scan forward (wrapping) for the next free
    // one. Starting at current+1 means a free current window is only revisited
    // last — so the keypress always moves if anywhere else is free.
    let (cur_session, cur_window) = shown(current_session(pane), current_window(pane));
    let cur_idx = match (&cur_session, &cur_window) {
        (Some(s), Some(w)) => windows.iter().position(|(ws, ww, _, _)| ws == s && ww == w),
        _ => None,
    };

    let n = windows.len();
    let start = cur_idx.map(|i| i + 1).unwrap_or(0);
    let target = (0..n)
        .map(|step| &windows[(start + step) % n])
        .find(|(_, _, free, _)| *free);

    if let Some((s, w, _, _)) = target {
        // Avoid a no-op switch when the only free window is the current one.
        if Some(s) != cur_session.as_ref() || Some(w) != cur_window.as_ref() {
            go_to(s, Some(w), hosts.get(s).map(String::as_str));
        }
    }
    Ok(())
}

/// Shared cycle core: switch to the next/prev session among those for which
/// `eligible` returns true, preserving tmux's session order. When the current
/// session isn't eligible (e.g. it's busy/skipped), fall back to the nearest
/// eligible neighbor in the requested direction. `current` is the resolved
/// current session (from the triggering pane).
fn cycle_among(
    forward: bool,
    current: Option<String>,
    // Sessions that are not on this tmux server (the ones on other machines).
    extra: Vec<String>,
    eligible: impl Fn(&String) -> bool,
) -> Option<String> {
    let mut names = get_current_tmux_session_names();
    names.extend(extra);
    let all_sessions = sidebar_order(names, &ProjectRegistry::load());

    let filtered: Vec<&String> = all_sessions.iter().filter(|name| eligible(name)).collect();

    if filtered.is_empty() {
        return None;
    }

    let current_idx = current
        .as_ref()
        .and_then(|c| filtered.iter().position(|name| *name == c));

    let target = match current_idx {
        Some(idx) => {
            if filtered.len() <= 1 {
                return None;
            }
            if forward {
                filtered[(idx + 1) % filtered.len()]
            } else {
                filtered[(idx + filtered.len() - 1) % filtered.len()]
            }
        }
        None => {
            // Current session is not in `filtered` (e.g. it was just skipped).
            // Find its position in the full session list and pick the nearest
            // non-skipped neighbor in the requested direction.
            let full_idx = current
                .as_ref()
                .and_then(|c| all_sessions.iter().position(|name| name == c));
            match full_idx {
                Some(idx) => {
                    let n = all_sessions.len();
                    let mut target = None;
                    for step in 1..=n {
                        let probe = if forward {
                            (idx + step) % n
                        } else {
                            (idx + n - step) % n
                        };
                        let name = &all_sessions[probe];
                        if filtered.contains(&name) {
                            target = Some(name);
                            break;
                        }
                    }
                    target?
                }
                None => filtered[0],
            }
        }
    };

    Some(target.clone())
}

/// Cycle to next/prev tmux window within the current session. `pane` is the
/// triggering pane (`#{pane_id}`); its session is targeted explicitly so the
/// right session advances even with multiple attached clients.
pub fn run_window_cycle(forward: bool, pane: Option<&str>) -> Result<()> {
    let cmd = if forward {
        "next-window"
    } else {
        "previous-window"
    };
    let session = current_session(pane);
    let mut command = crate::common::tmux::command();
    command.arg(cmd);
    if let Some(ref session) = session {
        command.args(["-t", &crate::common::tmux::exact(session)]);
    }
    command.status().ok();
    // Focus is logged by the tmux `after-select-window` hook (covers this and native
    // `prefix n`/`p`), so no explicit log here.
    Ok(())
}

/// Append an activity event on behalf of a tmux focus hook (`hive event <kind> …`).
pub fn run_event(kind: &str, session: Option<&str>, window: Option<&str>) -> Result<()> {
    use crate::common::activity;
    match kind {
        "focus" => {
            if let Some(s) = session.filter(|s| !s.is_empty()) {
                activity::log_focus(s, window.filter(|w| !w.is_empty()));
                // Wake the sidebar now rather than at its next poll.
                crate::serve::web::nudge_focus();
            }
        }
        "blur" => activity::log_blur(),
        _ => {}
    }
    Ok(())
}

/// Spread tmux sessions into N side-by-side terminal panes (Ghostty)
pub fn run_spread(count: usize) -> Result<()> {
    if count <= 1 {
        return Ok(());
    }
    crate::common::tmux::set_all_sessions_layout("spread");
    crate::common::terminal::spread_panes(count - 1);
    crate::common::activity::log_spread(count);
    Ok(())
}

/// Collapse terminal panes back to a single pane
pub fn run_collapse() -> Result<()> {
    crate::common::terminal::collapse_panes();
    crate::common::tmux::set_all_sessions_layout("collapse");
    crate::common::activity::log_collapse();
    Ok(())
}

/// Connect to a registered project by key
pub fn run_connect(key: &str) -> Result<()> {
    let registry = ProjectRegistry::load();
    let config = registry
        .projects
        .get(key)
        .ok_or_else(|| anyhow::anyhow!("Project '{}' not found in registry", key))?;

    let session_name = ProjectRegistry::session_name(key, config);
    if !connect_project(&session_name) {
        anyhow::bail!("Failed to create/connect session for '{}'", key);
    }
    // Connecting is choosing to work here: unskip the session (below) and unarchive
    // the project, whose startup command is usually `claude`.
    activate_project(key);
    // Unskip if it was skipped — user explicitly chose to connect
    let mut skipped = load_skipped_sessions();
    if skipped.remove(&session_name) {
        save_skipped_sessions(&skipped);
    }
    switch_to_session(&session_name);
    Ok(())
}

/// Find the first tmux session not skipped and not attached to another client.
pub fn run_start() -> Result<Option<String>> {
    let skipped = load_skipped_sessions();
    let other_clients = get_other_client_sessions();
    let sessions: Vec<String> = get_current_tmux_session_names()
        .into_iter()
        .filter(|name| !skipped.contains(name))
        .collect();

    // Prefer a session not attached elsewhere, fall back to any non-skipped session
    let target = sessions
        .iter()
        .find(|name| !other_clients.contains(*name))
        .or_else(|| sessions.first());

    Ok(target.cloned())
}

#[cfg(test)]
mod order_tests {
    use super::*;
    use crate::common::projects::ProjectConfig;

    fn reg(entries: &[(&str, &str, Option<&str>)]) -> ProjectRegistry {
        let mut r = ProjectRegistry::default();
        for (key, emoji, env) in entries {
            r.projects.insert(
                key.to_string(),
                ProjectConfig {
                    emoji: emoji.to_string(),
                    auth_profile: env.map(str::to_string),
                    ..Default::default()
                },
            );
        }
        r
    }

    #[test]
    fn cycle_follows_env_then_name_and_keeps_worktrees_with_their_project() {
        let r = reg(&[
            ("aws-hub", "⛅", Some("work")),
            ("hive", "🐝", None),
            ("network", "🌐", None),
        ]);
        let tmux = ["⛅ aws-hub", "🐝 hive", "🌐 [network] wt", "🌐 network"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            sidebar_order(tmux, &r),
            ["🐝 hive", "🌐 [network] wt", "🌐 network", "⛅ aws-hub"]
        );
    }
}
