//! HTTP web server for mobile dashboard.
//!
//! Serves an embedded single-page app and JSON API for monitoring
//! and interacting with Claude sessions from a mobile browser.

use crate::common::config::{HiveConfig, WEB_SESSION};
use crate::common::foreman;
use crate::common::persistence::{
    edit_active_todos, edit_todos, load_auto_approve_sessions, load_completed_todos,
    load_favorite_sessions, load_session_todos, load_skipped_sessions, save_auto_approve_sessions,
    save_favorite_sessions, save_skipped_sessions, Todos,
};
use crate::common::projects::{connect_project, ProjectRegistry};
use crate::common::tmux::sh_quote;
use crate::common::tmux::{get_current_tmux_session_names, kill_tmux_session, send_text_to_pane};
use crate::serve::guard::{local_name, Guard};
use crate::serve::server::{build_conversation_views, gather_active_views};
use crate::serve::web_types::{ConversationView, RunningTaskView, SessionView};
use crate::serve::wire;

use anyhow::Result;
use serde::Deserialize;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use sysinfo::System;
use tiny_http::{Header, Method, Response, Server};

/// How long `/api/ambient-wait` holds a request open before answering anyway. Well
/// under the usual idle-connection timeouts, so nothing between the page and the
/// server drops the request first.
const FOCUS_WAIT: Duration = Duration::from_secs(25);

/// "The tmux client moved" — a counter the focus hooks bump (via
/// `/api/focus-nudge`) and `/api/ambient-wait` blocks on.
///
/// Without it the sidebar learns about a switch only on its next 1.5s poll, so
/// the marker trails a keyboard switch by ~0.75s on average and 1.5s at worst —
/// while the page itself redraws in ~3ms. tmux already reports every switch to
/// `hive event focus`; this is the wire from there to the page.
///
/// A generation counter rather than a flag: a waiter says which generation it has
/// seen, so a nudge that lands between two waits is never lost.
#[derive(Default)]
struct FocusSignal {
    gen: Mutex<u64>,
    cv: Condvar,
}

impl FocusSignal {
    fn current(&self) -> u64 {
        *self.gen.lock().unwrap()
    }

    fn bump(&self) {
        *self.gen.lock().unwrap() += 1;
        self.cv.notify_all();
    }

    /// Block until the generation moves past `seen`, or `timeout` passes. Returns
    /// the generation at wake-up either way.
    fn wait_past(&self, seen: u64, timeout: Duration) -> u64 {
        let guard = self.gen.lock().unwrap();
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, timeout, |g| *g <= seen)
            .unwrap();
        *guard
    }
}

/// The ambient payload (`/api/ambient`, `/api/ambient-wait`): where the attached
/// client is, the mute flags, and the focus generation it reflects. `gen` lets the
/// page drop a slow poll answer that a pushed one has already overtaken.
/// A project's registered worktrees for `/api/projects`: branch, session, and whether
/// that session is up.
fn project_worktrees(
    worktrees: &crate::common::worktree::WorktreeState,
    key: &str,
    existing: &[String],
) -> Vec<serde_json::Value> {
    let mut wts: Vec<(String, serde_json::Value)> = worktrees
        .worktrees
        .values()
        .filter(|w| w.project_key == key)
        .map(|w| {
            (
                w.branch.clone(),
                serde_json::json!({
                    "branch": w.branch,
                    "session_name": w.session_name,
                    "exists": existing.contains(&w.session_name),
                }),
            )
        })
        .collect();
    wts.sort_by(|a, b| a.0.cmp(&b.0));
    wts.into_iter().map(|(_, v)| v).collect()
}

fn ambient_json(gen: u64) -> String {
    let clients = crate::common::tmux::list_clients();
    let muted = crate::common::persistence::is_globally_muted();
    let mut muted_projects: Vec<String> = crate::common::persistence::load_muted_projects()
        .into_iter()
        .collect();
    muted_projects.sort();
    let client = crate::common::tmux::pick_client(&clients);
    // A client sitting in an attach window is ON that remote conversation: report the row
    // the lists draw for it, not the hidden session that holds the ssh window.
    let at = client.map(|c| {
        if c.session == crate::common::config::REMOTE_SESSION {
            crate::common::remote::shown_position(
                &c.session,
                &c.window_index,
                &crate::common::remote::attach_windows(),
            )
        } else {
            (c.session.clone(), c.window_index.clone())
        }
    });
    serde_json::json!({
        "session": at.as_ref().map(|a| a.0.clone()),
        "window_index": at.as_ref().map(|a| a.1.clone()),
        "tty": client.map(|c| c.tty.clone()),
        "global_mute": muted,
        "muted_projects": muted_projects,
        // The machines listed here that are not answering: `@name ✗` in a title bar.
        "remotes_down": crate::common::federation::down_remotes()
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        "gen": gen,
    })
    .to_string()
}

/// Tell a running dashboard that the tmux client moved — called from the focus
/// hooks (`hive event focus`). Best-effort and bounded: nothing listening is an
/// immediate `ECONNREFUSED`, and the hook runs under `run-shell -b`, so even the
/// worst case never delays tmux.
pub fn nudge_focus() {
    let port = HiveConfig::load().web.port;
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(100)) else {
        return;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let req = "POST /api/focus-nudge HTTP/1.1\r\nHost: localhost\r\n\
               Content-Length: 0\r\nConnection: close\r\n\r\n";
    if stream.write_all(req.as_bytes()).is_ok() {
        // Wait for the answer rather than hanging up mid-request, so the server
        // never sees a reset before it has read the request.
        let _ = stream.read(&mut [0u8; 64]);
    }
}

/// True if a TCP server is already accepting on `127.0.0.1:port`. A localhost
/// probe with a tight timeout — when nothing listens the OS returns
/// `ECONNREFUSED` immediately (no DNS, no network round-trip), so this is
/// effectively free. Used once at TUI startup to make autostart idempotent.
fn web_server_listening(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
}

/// Ensure a web server is running, if `[web].autostart` is set — called ONCE at
/// TUI startup, never in the refresh loop. Idempotent and best-effort: if a
/// server is already up (localhost probe) it does nothing, and any failure is
/// swallowed so it can never delay or block opening the TUI.
///
/// The server is launched as the detached, hidden `WEB_SESSION` tmux session so
/// it outlives the ephemeral TUI popup (a thread inside the popup process would
/// die when the popup closes). Runs non-`--dev` (embedded HTML): the popup's cwd
/// is arbitrary, so serving `web.html` from disk wouldn't resolve anyway.
pub fn ensure_web_autostart() {
    let web = HiveConfig::load().web;
    if !web.autostart || web_server_listening(web.port) {
        return;
    }
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "hive".to_string());
    let mut cmd = format!("{} web --port {}", sh_quote(&exe), web.port);
    if let Some(host) = &web.tts_host {
        cmd.push_str(&format!(" --tts-host {}", sh_quote(host)));
    }
    // `new-session` on an existing name is a harmless no-op error (we already
    // returned when the server was up); ignore the status either way.
    let _ = crate::common::tmux::command()
        .args(["new-session", "-d", "-s", WEB_SESSION, &cmd])
        .status();
}

/// Embedded HTML frontend, included at compile time.
const WEB_HTML: &str = include_str!("web.html");
/// The board (`/board`) — its own page rather than a mode of `web.html`, which is
/// built mobile-first for the phone and the 280px sidebar; a board is wide.
const BOARD_HTML: &str = include_str!("board.html");
const TASKS_HTML: &str = include_str!("tasks.html");
const BOARD_COMMON_CSS: &str = include_str!("board-common.css");
const BOARD_COMMON_JS: &str = include_str!("board-common.js");

const HTML: &str = "text/html; charset=utf-8";

/// In dev mode, re-read web.html from disk on every request.
/// Falls back to the embedded version if the file isn't found.
fn get_html(dev_path: &Option<PathBuf>) -> String {
    get_page(dev_path, WEB_HTML)
}

/// Where `web.html` holds its own id. An open page compares it with the one on `/api/active`.
const PAGE_ID_MARK: &str = "__HIVE_PAGE__";

/// The phone page as it goes out, with its id in it.
fn phone_page(dev_path: &Option<PathBuf>) -> String {
    let html = get_html(dev_path);
    html.replacen(PAGE_ID_MARK, &wire::content_id(&html), 1)
}

/// The id of the page that [`phone_page`] gives now: of its content, so that a build which left it
/// alone reloads no open page.
fn phone_page_id(dev_path: &Option<PathBuf>) -> String {
    static BUILT_IN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    match dev_path {
        Some(_) => wire::content_id(&get_html(dev_path)),
        None => BUILT_IN.get_or_init(|| wire::content_id(WEB_HTML)).clone(),
    }
}

/// `/c/<full id>`, the path of a link to a conversation (`common/links.rs`).
fn is_link_path(path: &str) -> bool {
    path.strip_prefix("/c/")
        .is_some_and(crate::common::process::is_uuidish)
}

/// `get_html` for any embedded page: in dev mode `dev_path` names it on disk.
fn get_page(dev_path: &Option<PathBuf>, embedded: &str) -> String {
    if let Some(path) = dev_path {
        match std::fs::read_to_string(path) {
            Ok(contents) => return contents,
            Err(e) => {
                eprintln!(
                    "  warn: failed to read {}: {}, using embedded",
                    path.display(),
                    e
                );
            }
        }
    }
    embedded.to_string()
}

#[derive(Debug, Deserialize)]
struct SendRequest {
    session: String,
    text: String,
    /// Optional tmux pane id (e.g. "%1") to target a specific window's Claude.
    /// When omitted, falls back to the session's primary pane.
    #[serde(default)]
    window: Option<String>,
}

/// Run the HTTP web server on the given port.
/// When `dev` is true, serves web.html from disk (re-read per request) for live editing.
/// When `tts_host` is set, enables TTS proxy endpoints.
///
/// `bind` is the address to listen on: the `--bind` flag, else `[web] bind`, else
/// `0.0.0.0` — the phone, and another machine's remote view, reach it over the LAN.
pub fn run_web_server(
    port: u16,
    dev: bool,
    tts_host: Option<String>,
    bind: Option<String>,
) -> Result<()> {
    let config = HiveConfig::load();
    let host = bind
        .or(config.web.bind)
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "0.0.0.0".to_string());
    let lan = bind_is_exposed(&host);
    let export_closed_days = i64::from(config.web.export_closed_days);
    let attach_idle_limit = (config.web.attach_idle_minutes > 0)
        .then(|| Duration::from_secs(u64::from(config.web.attach_idle_minutes) * 60));
    let bind_addr = format!("{host}:{port}");
    let server = Server::http(&bind_addr)
        .map_err(|e| anyhow::anyhow!("Failed to bind {}: {}", bind_addr, e))?;
    // Not an address to open, and refused as one (`serve/guard.rs`).
    let shown = if host == "0.0.0.0" {
        "localhost"
    } else {
        &host
    };

    let dev_path = if dev {
        let path = std::env::current_dir()
            .unwrap_or_default()
            .join("src/serve/web.html");
        if path.exists() {
            eprintln!(
                "Hive web dashboard running at http://{}:{} (dev mode)",
                shown, port
            );
            eprintln!("  Serving HTML from: {}", path.display());
            Some(path)
        } else {
            eprintln!("Hive web dashboard running at http://{}:{}", shown, port);
            eprintln!(
                "  warn: --dev but {} not found, using embedded HTML",
                path.display()
            );
            None
        }
    } else {
        eprintln!("Hive web dashboard running at http://{}:{}", shown, port);
        None
    };

    // Print access URLs — only the ones that actually reach it.
    if lan {
        if let Some(hostname) = local_name() {
            eprintln!("  Local: http://{}:{}", hostname, port);
        }
        for (label, ip) in get_all_ips(port) {
            eprintln!("  {}: http://{}:{}", label, ip, port);
        }
    } else {
        eprintln!("  Bound to {host} only — not reachable from the network");
    }

    // Shared data between the data thread and request handlers. `shared_active` is
    // the Active view projected from the conversation model (/api/active — the list,
    // plus the backing store for detail/messages/send/session-info); `shared_conversations`
    // is the closed/frozen set (/api/conversations, drives the Resume view). Both are
    // projections of a single registry gathered once per cycle.
    let shared_active: Arc<Mutex<Vec<SessionView>>> = Arc::new(Mutex::new(Vec::new()));
    let active_for_thread = Arc::clone(&shared_active);
    let shared_conversations: Arc<Mutex<Vec<ConversationView>>> = Arc::new(Mutex::new(Vec::new()));
    let conversations_for_thread = Arc::clone(&shared_conversations);
    // Third projection of the same gather: registry aggregates for `GET /metrics`. `None`
    // until the first cycle completes, so the endpoint can omit those series rather than
    // publish a misleading zero.
    let shared_metrics: Arc<Mutex<Option<crate::serve::metrics::RegistrySnapshot>>> =
        Arc::new(Mutex::new(None));
    let metrics_for_thread = Arc::clone(&shared_metrics);
    // Fourth projection: this machine's OWN conversations as the registry's rows, for
    // another machine's `GET /api/registry` poll. Serialised once per cycle, so the
    // handler is a clone. `None` until the first gather: answering `[]` before then would
    // tell a machine that lists this one that every conversation here is gone.
    let shared_registry: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let registry_for_thread = Arc::clone(&shared_registry);

    let mut auto_sleep = crate::common::auto_sleep::Watch::default();
    let screens = auto_sleep.screens();
    let timers = crate::common::timers::Watch::default();
    let mut greeting = crate::cli::greeting::Watch::new(auto_sleep.screens());
    let mut finished = crate::common::finished::Watch::new(auto_sleep.screens());

    // Background data refresh thread (1s interval, same as TUI)
    std::thread::spawn(move || {
        let mut sys = System::new_all();
        sys.refresh_all();
        // How long each conversation has held its current status. Lives here, in the
        // one long-running observer, because nothing on disk records a status
        // transition — see `StateAges`.
        let mut ages = crate::serve::server::StateAges::default();
        // Which windows pinged and nobody has looked at yet. Same observer, same
        // reason: it needs to see transitions, and this is the thread that does.
        let mut pings = crate::serve::server::UnseenPings::default();
        // What the transcripts of children say about turns after their reports: of those in a
        // window, and of those whose Claude ended.
        let mut turns = crate::common::finished::Turns::default();
        let mut ended_turns = crate::common::finished::Turns::default();
        // Remote conversations that start waiting on a human ring HERE.
        let mut remote_notifier = crate::serve::server::RemoteNotifier::default();
        let mut attach_idle = crate::common::remote::AttachIdle::default();
        let mut last_relay_sweep = std::time::Instant::now();

        loop {
            // Gather the conversation registry ONCE, then project it into the Active view
            // (session-grouped), the Resume view (closed/frozen), and the metrics snapshot.
            // Local rows first, then other machines' rows are merged in below, tagged with
            // their host. Everything after that which acts locally either skips them or
            // cannot reach them (see `Conversation::is_remote`).
            let mut reg = crate::common::conversations::gather_conversations_stats(&mut sys);
            // What this machine reports to others is taken BEFORE their rows are merged
            // in: the map is keyed by id, so a peer's copy of a conversation that is merely
            // closed here replaces the local row, and an export filtered afterwards would
            // drop a conversation this machine still owns.
            let export = crate::serve::server::local_registry_json(
                &reg,
                export_closed_days,
                chrono::Utc::now(),
            );
            crate::common::federation::merge_into(&mut reg);
            let mut active = gather_active_views(&reg, &sys);
            // Rank for the sidebar's attention view. The git probe runs only for idle
            // windows and is memoized per working tree, so the common tick costs
            // nothing; a tree that just changed costs one ~0.045s probe.
            crate::serve::server::annotate_attention(
                &mut active,
                &mut ages,
                &mut |cwd| {
                    crate::common::worktree_health::health_for_cwd(cwd)
                        .is_some_and(|h| h.has_unreviewed_work())
                },
                std::time::Instant::now(),
            );
            crate::serve::server::annotate_marks(&mut active);
            // Where every person-driven client is right now: landing on a window is
            // what "looked at it" means, however you got there.
            let clients = crate::common::tmux::list_clients();
            // Attach windows nobody has looked at for a while, and ones whose connection
            // is gone for good, are closed here: this is the one process always running.
            let shown: std::collections::HashSet<String> = clients
                .iter()
                .filter(|c| c.session == crate::common::config::REMOTE_SESSION)
                .map(|c| c.window_index.clone())
                .collect();
            crate::common::remote::close_idle_windows(&mut attach_idle, &shown, attach_idle_limit);
            auto_sleep.tick(&reg, &clients);
            greeting.tick(&reg);
            finished.tick(&reg);
            timers.tick(&reg);
            let now = chrono::Local::now();
            let mut waiting = timers.waiting(&reg, &now);
            let mut kept = auto_sleep.kept_awake(&reg);
            let local = active.iter_mut().filter(|s| s.host.is_none());
            for w in local.flat_map(|s| s.windows.iter_mut()) {
                w.kept_awake = w.session_id.as_ref().and_then(|id| kept.remove(id));
                let timers = w.session_id.as_ref().and_then(|id| waiting.remove(id));
                w.timers = timers.unwrap_or_default();
            }
            crate::serve::server::rank_recent(&mut active, &now);
            // A relay that died with nobody to notice (a frozen, waiting manager runs
            // nothing) is restarted from here, the one process always running.
            if last_relay_sweep.elapsed() >= std::time::Duration::from_secs(60) {
                last_relay_sweep = std::time::Instant::now();
                crate::common::relay::sweep();
            }
            let focused: std::collections::HashSet<(String, String)> = clients
                .into_iter()
                .filter(|c| !c.control)
                .map(|c| {
                    // A client in an attach window is on the remote row it shows.
                    if c.session == crate::common::config::REMOTE_SESSION {
                        crate::common::remote::shown_position(
                            &c.session,
                            &c.window_index,
                            &crate::common::remote::attach_windows(),
                        )
                    } else {
                        (c.session, c.window_index)
                    }
                })
                .collect();
            crate::serve::server::annotate_handed_in(&mut active, &mut turns);
            crate::serve::server::mark_pings(&mut active, &mut pings, &focused);
            crate::serve::server::mark_hideable(&mut active);
            crate::serve::server::mark_finished(&mut active, &reg);
            crate::serve::server::mark_finished_sessions(&mut active, &reg, &mut ended_turns);
            for alert in remote_notifier.observe(&active) {
                crate::serve::server::deliver_remote_alert(&alert, &reg);
            }
            let conversations = build_conversation_views(&reg);
            // Taken from the FULL registry, not `conversations` — that view drops archived
            // entries, which the backlog counts must still see.
            let snapshot = crate::serve::metrics::RegistrySnapshot::from_registry(&reg);
            // Keep the recovery frame current. This thread is hive's most reliable observer
            // — it autostarts (`__hive_web`) and outlives every popup — so it is what makes
            // "what was open when the machine died" a complete answer rather than the subset
            // that happened to fire a hook.
            crate::common::conversations::sync_recovery_frame(&reg);
            crate::common::conversations::persist_parents(&reg);

            if let Ok(mut data) = active_for_thread.lock() {
                *data = active;
            }
            if let Ok(mut data) = conversations_for_thread.lock() {
                *data = conversations;
            }
            if let Ok(mut data) = metrics_for_thread.lock() {
                *data = Some(snapshot);
            }
            if let Ok(mut data) = registry_for_thread.lock() {
                *data = Some(export);
            }

            std::thread::sleep(Duration::from_secs(1));
        }
    });

    // Worktree dispatches from the sidebar's todo dialog — see `serve::dispatch`.
    let jobs: Arc<crate::serve::dispatch::Jobs> = Arc::default();
    let focus: Arc<FocusSignal> = Arc::default();

    let mut guard = Guard::new();

    // Handle HTTP requests (blocking)
    for mut request in server.incoming_requests() {
        // Before anything else, and for every path: another website gets nothing done here.
        if let Some(why) = guard.refusal(&request) {
            wire::refused(request, why);
            continue;
        }
        let url = request.url().to_string();
        let method = request.method().clone();
        // tiny_http hands us path+query as one string, and the page may be opened
        // with a query string — so the root arm matches on the path alone. Every
        // other arm keeps matching the full URL, because the API endpoints parse
        // their own query params.
        let path = url.split('?').next().unwrap_or("/");

        // The remote view: nothing is done HERE to a row that lives on another machine.
        // One gate, before any handler, so no endpoint — present or future — acts locally
        // on a session, pane or id that only exists there. The gate opens it
        // (`/api/switch`), forwards the request to that machine (`PROXIED_*`), or refuses. A POST's body is read here to
        // look for one; `prebody` hands it on to the handler.
        let mut prebody: Option<String> = None;
        if path.starts_with("/api/") && !REMOTE_SAFE_PATHS.contains(&path) {
            let named: Vec<String> = if method == Method::Post {
                let body = read_body(&mut request, &mut prebody);
                let names = body_targets(&body);
                prebody = Some(body);
                names
            } else {
                ["session", "id", "key"]
                    .iter()
                    .filter_map(|k| query_param(&url, k))
                    .collect()
            };
            // `by_session`: the SESSION named is the remote one. An endpoint keyed by a
            // session is forwarded only then — a request naming a local session and,
            // somewhere else in it, a remote id is refused, not sent anywhere.
            let (refused, by_session) = if named.is_empty() {
                (None, false)
            } else {
                let active = shared_active.lock().map(|d| d.clone()).unwrap_or_default();
                let convs = shared_conversations
                    .lock()
                    .map(|d| d.clone())
                    .unwrap_or_default();
                (
                    remote_refusal(&named, &active, &convs),
                    names_remote_session(&named, &active),
                )
            };
            if let Some((what, host)) = refused {
                let json = if path == "/api/switch" {
                    // "Switch to it" opens, or finds, the window attached to it over ssh
                    // and moves the client.
                    open_remote_json(prebody.as_deref().unwrap_or(""))
                } else if method == Method::Post
                    && PROXIED_POSTS.contains(&path)
                    && (by_session || !SESSION_KEYED.contains(&path))
                {
                    // Done by the machine that runs it, through its own API. The host is
                    // the row's own — never a field of the request.
                    let frozen_there = |id: &str| {
                        shared_conversations
                            .lock()
                            .map(|c| c.iter().any(|c| c.id == id && c.frozen))
                            .unwrap_or(false)
                    };
                    let (path, body) = for_the_remote(
                        path,
                        prebody.as_deref().unwrap_or(""),
                        &host,
                        &frozen_there,
                    );
                    // On its own thread: the request loop is serial, and a machine that
                    // accepts the connection and then answers slowly would hold every
                    // other request — the sidebar's polls and other machines' included.
                    let path = path.to_string();
                    std::thread::spawn(move || {
                        let json = match crate::common::federation::proxy_post(&host, &path, &body)
                        {
                            Ok(v) => v.to_string(),
                            Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() })
                                .to_string(),
                        };
                        wire::json(request, json);
                    });
                    continue;
                } else if method == Method::Get && PROXIED_GETS.contains(&path) && by_session {
                    let query = query_for_the_remote(&url, &host);
                    let messages = path == "/api/messages";
                    std::thread::spawn(move || {
                        let json = crate::common::federation::proxy_get(&host, &query)
                            .unwrap_or_else(|e| {
                                if messages {
                                    serde_json::json!([{
                                        "role": "assistant",
                                        "text": format!("Could not read it from **{host}**: {e}"),
                                    }])
                                    .to_string()
                                } else {
                                    serde_json::json!({ "error": e.to_string() }).to_string()
                                }
                            });
                        match messages.then(|| wire::Parts::from_list(&json)).flatten() {
                            Some(parts) => wire::chat(request, &parts, &[]),
                            None => wire::json(request, json),
                        }
                    });
                    continue;
                } else if path == "/api/messages" {
                    // The phone's chat view expects a list. Its transcript is on the
                    // other machine, so the one entry says so.
                    serde_json::json!([{
                        "role": "assistant",
                        "text": format!(
                            "{what} runs on **{host}**. It is listed here, and for now it \
                             is read and answered on that machine."
                        ),
                    }])
                    .to_string()
                } else {
                    serde_json::json!({
                        "ok": false,
                        "error": format!("{what} runs on {host}, not here"),
                        "host": host,
                    })
                    .to_string()
                };
                wire::json(request, json);
                continue;
            }
        }

        match (method, url.as_str()) {
            // A link to a conversation (docs/links.md) is the same page, which then shows it.
            // Nothing is looked up or opened here.
            (Method::Get, _) if path == "/" || is_link_path(path) => {
                wire::page(request, HTML, phone_page(&dev_path));
            }

            // The styles and script /board and /tasks/* share.
            (Method::Get, _) if path == "/board-common.css" || path == "/board-common.js" => {
                let (file, embedded, mime) = if path.ends_with(".css") {
                    (
                        "board-common.css",
                        BOARD_COMMON_CSS,
                        "text/css; charset=utf-8",
                    )
                } else {
                    (
                        "board-common.js",
                        BOARD_COMMON_JS,
                        "application/javascript; charset=utf-8",
                    )
                };
                let dev = dev_path.as_ref().map(|p| p.with_file_name(file));
                wire::page(request, mime, get_page(&dev, embedded));
            }

            (Method::Get, _) if path == "/board" => {
                let dev_board = dev_path.as_ref().map(|p| p.with_file_name("board.html"));
                wire::page(request, HTML, get_page(&dev_board, BOARD_HTML));
            }

            // The board's cards: the data thread's two projections joined with the
            // overlay, read here rather than in the thread so a move shows at once.
            (Method::Get, "/api/board") => {
                let active = shared_active.lock().map(|d| d.clone()).unwrap_or_default();
                let convs = shared_conversations
                    .lock()
                    .map(|d| d.clone())
                    .unwrap_or_default();
                let sidecar = crate::common::registry::ConversationSidecar::load();
                let cards = crate::serve::server::build_board(&convs, &active, &sidecar);
                wire::json_as(request, wire::board_tag(&cards), || {
                    serde_json::to_string(&cards).unwrap_or_else(|_| "[]".to_string())
                });
            }

            // ---- per-project task boards (Apple Reminders) — see `common::tasks` ----
            (Method::Get, _) if path == "/tasks" || path.starts_with("/tasks/") => {
                let dev_tasks = dev_path.as_ref().map(|p| p.with_file_name("tasks.html"));
                wire::page(request, HTML, get_page(&dev_tasks, TASKS_HTML));
            }

            // Which projects have a task board (no Reminders call — config only).
            (Method::Get, "/api/task-boards") => {
                let reg = crate::common::projects::ProjectRegistry::load();
                let boards: Vec<serde_json::Value> = crate::common::tasks::boards(&reg)
                    .into_iter()
                    .map(|(k, c)| {
                        let p = reg.projects.get(&k);
                        serde_json::json!({
                            "key": k,
                            "emoji": p.map(|p| p.emoji.clone()).unwrap_or_default(),
                            "name": p.and_then(|p| p.display_name.clone()).unwrap_or_else(|| k.clone()),
                            "list": c.list,
                        })
                    })
                    .collect();
                let json = serde_json::to_string(&boards).unwrap_or_else(|_| "[]".into());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Get, url) if path == "/api/tasks" => {
                let json = (|| -> serde_json::Value {
                    let key = query_param(url, "project").unwrap_or_default();
                    let reg = crate::common::projects::ProjectRegistry::load();
                    let Some(cfg) = reg
                        .projects
                        .get(crate::common::tasks::project_of(&key))
                        .and_then(|p| p.tasks.clone())
                    else {
                        return serde_json::json!({"error": "no task board for that project"});
                    };
                    match crate::common::tasks::fetch_cached(&cfg) {
                        Ok(tasks) => serde_json::json!({
                            "project": key,
                            "list": cfg.list,
                            "columns": cfg.columns(),
                            "group_by": cfg.group_by,
                            "stale_days": cfg.stale_days(),
                            // Warnings mean nothing until the board has rules to break.
                            "schema_on": cfg.strict
                                || !cfg.fields.is_empty()
                                || !cfg.required.is_empty()
                                || !cfg.renames.is_empty(),
                            // What the add dialog must ask for besides a title.
                            "required": crate::common::tasks::required_for_add(&cfg)
                                .into_iter()
                                .map(|(name, values)| serde_json::json!({"name": name, "values": values}))
                                .collect::<Vec<_>>(),
                            "tasks": tasks,
                        }),
                        Err(e) => serde_json::json!({"error": e.to_string()}),
                    }
                })();
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ =
                    request.respond(Response::from_string(json.to_string()).with_header(header));
            }

            // Move a task: `{"project","id","column"}` (the id is checked against the
            // project's own list before anything is written), or add one:
            // `{"project","title","column"?,"fields"?}` — the tasks page's per-column "+".
            // `fields` is only for what a strict board requires (`web_fields` guards it);
            // the board's `filter` is stamped by `add_task`, and anything else is set
            // afterwards (`hive task set`).
            (Method::Post, "/api/task-move") | (Method::Post, "/api/task-add") => {
                let adding = path == "/api/task-add";
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> serde_json::Value {
                    let Ok(req) = serde_json::from_str::<serde_json::Value>(&body) else {
                        return serde_json::json!({"error": "invalid request"});
                    };
                    let text = |k: &str| req.get(k).and_then(|v| v.as_str()).map(str::to_string);
                    let reg = crate::common::projects::ProjectRegistry::load();
                    let Some(cfg) = text("project")
                        .and_then(|k| {
                            reg.projects
                                .get(crate::common::tasks::project_of(&k))
                                .cloned()
                        })
                        .and_then(|p| p.tasks)
                    else {
                        return serde_json::json!({"error": "no task board for that project"});
                    };
                    let res = if adding {
                        let Some(title) = text("title").filter(|t| !t.trim().is_empty()) else {
                            return serde_json::json!({"error": "title required"});
                        };
                        let fields = match req.get("fields") {
                            None | Some(serde_json::Value::Null) => Ok(Vec::new()),
                            Some(serde_json::Value::Object(m)) => {
                                crate::common::tasks::web_fields(&cfg, m)
                            }
                            Some(_) => Err(anyhow::anyhow!("fields must be an object")),
                        };
                        let fields = match fields {
                            Ok(f) => f,
                            Err(e) => return serde_json::json!({"error": e.to_string()}),
                        };
                        crate::common::tasks::add_task(
                            &cfg,
                            crate::common::tasks::NewTask {
                                title: title.trim().to_string(),
                                column: text("column"),
                                fields,
                                body: None,
                                due: None,
                                priority: None,
                            },
                        )
                        .map(|_| ())
                    } else {
                        let (Some(id), Some(col)) = (text("id"), text("column")) else {
                            return serde_json::json!({"error": "id and column required"});
                        };
                        crate::common::tasks::move_task(
                            &cfg,
                            &id,
                            &col,
                            text("blocked_by").as_deref(),
                        )
                        .map(|_| ())
                    };
                    match res {
                        Ok(()) => serde_json::json!({"ok": true}),
                        Err(e) => serde_json::json!({"error": e.to_string()}),
                    }
                })();
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ =
                    request.respond(Response::from_string(json.to_string()).with_header(header));
            }

            // Label a card: `{"id", "stage": "now"|"waiting"|"later"|"done"|null, "note"?}`.
            // `null` clears it (reads as Now). The note is kept only for Waiting. Freezing
            // or closing the window is the page's next call, after this one lands.
            (Method::Post, "/api/stage") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    use crate::common::registry::{ConversationSidecar, Stage};
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let id = req.get("id")?.as_str()?.to_string();
                    let stage: Option<Stage> =
                        serde_json::from_value(req.get("stage")?.clone()).ok()?;
                    // Only for a conversation on the board — same reason as conv-notes:
                    // a LAN-reachable endpoint shouldn't mint records in the overlay.
                    let on_board = shared_conversations.lock().ok()?.iter().any(|c| c.id == id);
                    if !on_board {
                        return None;
                    }
                    let note = req
                        .get("note")
                        .and_then(|v| v.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let saved = ConversationSidecar::edit(&id, |o| {
                        o.stage = stage;
                        o.stage_at = stage.map(|_| chrono::Utc::now().to_rfc3339());
                        o.stage_note = note.filter(|_| stage == Some(Stage::Waiting));
                    });
                    Some(saved_json(saved))
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // Set a conversation's mode (`hive mode`): `{"id", "mode": "orchestrator" |
            // "coordinator" | "discuss" | "ship" | "task" | "off"}`. Like `/api/stage`, only for a conversation hive lists.
            // Its hook injects the protocol at the next prompt.
            (Method::Post, "/api/mode") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    use crate::common::modes::Mode;
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let id = req.get("id")?.as_str()?.to_string();
                    let mode = match req.get("mode")?.as_str()? {
                        "off" | "none" => None,
                        m => Some(Mode::parse(m)?),
                    };
                    let known = shared_conversations.lock().ok()?.iter().any(|c| c.id == id);
                    if !known {
                        return None;
                    }
                    Some(saved_json(crate::cli::msg::set_mode(&id, mode, false)))
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // Close a live conversation's tmux window (the board's "Close window"):
            // the TUI's `Del`. The window is looked up by id, never taken from the
            // client — it is the target of a `kill-window` — and looked at again right
            // before it. History stays on disk, so the conversation becomes Closed and
            // resumable.
            (Method::Post, "/api/close-window") => {
                let body = read_body(&mut request, &mut prebody);
                // On its own thread: it gathers again.
                let shared_conversations = Arc::clone(&shared_conversations);
                std::thread::spawn(move || {
                    let json = (|| -> Option<String> {
                        let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                        let id = req.get("id")?.as_str()?;
                        let listed = shared_conversations.lock().ok()?;
                        let c = listed.iter().find(|c| {
                            c.id == id && (c.lifecycle == "live" || c.asleep.is_some())
                        })?;
                        let placement = c.placement.clone();
                        drop(listed);
                        let Some(placement) = placement else {
                            // Asleep, and its view is gone: only that ends.
                            return Some(saved_json(crate::common::asleep::close_unseen(id)));
                        };
                        let pane = placement.pane_id.as_deref();
                        if let Err(e) = crate::common::conversations::close_window(id, pane) {
                            return Some(serde_json::json!({ "error": e.to_string() }).to_string());
                        }
                        crate::common::reports::note_ended(id, "window closed");
                        Some(r#"{"ok":true}"#.to_string())
                    })()
                    .unwrap_or_else(|| r#"{"error":"not a live conversation"}"#.to_string());
                    let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                    let _ = request.respond(Response::from_string(json).with_header(header));
                });
            }

            // This machine's own conversations, for a machine that lists them
            // (`common::federation`). 503 until the first gather: a poller reads anything
            // but a 200 as "no answer" and keeps what it had.
            (Method::Get, "/api/registry") => {
                let json = shared_registry.lock().ok().and_then(|d| d.clone());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = match json {
                    Some(json) => request.respond(Response::from_string(json).with_header(header)),
                    None => request.respond(
                        Response::from_string(r#"{"error":"starting"}"#)
                            .with_header(header)
                            .with_status_code(503),
                    ),
                };
            }

            (Method::Get, "/metrics") => {
                // Prometheus scrape target — hive's own view of the work (concurrency, active
                // time, worktree debt, conversation registry), collected alongside Claude
                // Code's native OTLP metrics. Registry aggregates come from the data thread's
                // snapshot, so a scrape never triggers a gather of its own. The snapshot is
                // copied out, so the data thread can publish the next one meanwhile, and the
                // rest runs on its own thread, because this loop serves one request at a time.
                let snapshot = shared_metrics.lock().ok().and_then(|s| s.clone());
                std::thread::spawn(move || {
                    let body = crate::serve::metrics::render(snapshot.as_ref());
                    let header = Header::from_bytes(
                        "Content-Type",
                        "text/plain; version=0.0.4; charset=utf-8",
                    )
                    .unwrap();
                    let _ = request.respond(Response::from_string(body).with_header(header));
                });
            }

            (Method::Get, "/api/active") => {
                // Active view projected from the conversation model (live convs grouped
                // by tmux session + bare/startable sessions). SessionView shape — each
                // window carries a stable conversation id and registry-resolved status.
                let sessions = shared_active.lock().map(|d| d.clone()).unwrap_or_default();
                let (tag, page) = (wire::sessions_tag(&sessions), phone_page_id(&dev_path));
                wire::json_beside_page(request, tag, page, || {
                    serde_json::to_string(&sessions).unwrap_or_else(|_| "[]".to_string())
                });
            }

            (Method::Get, "/api/conversations") => {
                // Conversation-first model (live + closed + frozen, UUID-keyed) —
                // drives the Resume view.
                let convs = shared_conversations
                    .lock()
                    .map(|d| d.clone())
                    .unwrap_or_default();
                wire::json_as(request, wire::conversations_tag(&convs), || {
                    serde_json::to_string(&convs).unwrap_or_else(|_| "[]".to_string())
                });
            }

            // One conversation by its id, for a link to one that the lists leave out: archived,
            // or old and in no project. Read-only, and not for polling: it gathers.
            (Method::Get, url) if path == "/api/conversation" => {
                let id = query_param(url, "id").unwrap_or_default();
                std::thread::spawn(move || {
                    let reg = crate::common::conversations::gather_conversations_since(
                        crate::common::conversations::ANY_AGE,
                    );
                    let view = crate::serve::server::conversation_view_of(&reg, &id);
                    let json = serde_json::to_string(&view).unwrap_or_else(|_| "null".into());
                    wire::json(request, json);
                });
            }

            (Method::Get, url) if url.starts_with("/api/messages?") => {
                // Parse ?session=...&window=<pane_id> from query string
                let session_name = query_param(url, "session");
                let window = query_param(url, "window");

                // Resolve the conversation source from cached data. When a window
                // (pane id) is given, use that instance's cwd + session_id so each
                // Claude in a multi-window session maps to its own transcript.
                let source: Option<(String, Option<String>)> = session_name.and_then(|name| {
                    let data = shared_active.lock().ok()?;
                    let s = data.iter().find(|s| s.name == name)?;
                    let win = match &window {
                        Some(pid) => s.windows.iter().find(|w| &w.pane_id == pid),
                        None => s.windows.first(),
                    };
                    match win {
                        Some(w) => Some((w.cwd.clone()?, w.session_id.clone())),
                        None => Some((s.cwd.clone()?, None)),
                    }
                });
                match source {
                    Some((cwd, session_id)) => {
                        std::thread::spawn(move || {
                            wire::local_chat(request, &cwd, session_id.as_deref())
                        });
                    }
                    None => wire::json(request, "[]".to_string()),
                }
            }

            (Method::Get, "/api/config") => {
                let json = format!(r#"{{"tts":{}}}"#, tts_host.is_some());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let response = Response::from_string(json).with_header(header);
                let _ = request.respond(response);
            }

            (Method::Get, url) if url == "/api/stats" || url.starts_with("/api/stats?") => {
                // Usage summary from the activity log (same aggregation as `hive stats`). On
                // its own thread: the first one after a start reads the whole log.
                let days = query_param(url, "days")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(7);
                std::thread::spawn(move || {
                    let summary = crate::common::activity::compute_stats_nowait(days);
                    let json = serde_json::to_string(&summary).unwrap_or_else(|_| "{}".to_string());
                    wire::json(request, json);
                });
            }

            (Method::Post, "/api/web-event") => {
                // Web dashboard viewing/focus telemetry — a stream separate from tmux focus.
                // Accepts normal fetch and `navigator.sendBeacon` (fired on tab-hide/close).
                let body = read_body(&mut request, &mut prebody);
                if let Ok(req) = serde_json::from_str::<serde_json::Value>(&body) {
                    match req.get("event").and_then(|v| v.as_str()) {
                        Some("web_view") => {
                            let session = req
                                .get("session")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty());
                            crate::common::activity::log_web_view(session);
                        }
                        Some("web_blur") => crate::common::activity::log_web_blur(),
                        _ => {}
                    }
                }
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ =
                    request.respond(Response::from_string(r#"{"ok":true}"#).with_header(header));
            }

            (Method::Post, "/api/tts-hls") => {
                if let Some(ref host) = tts_host {
                    let body = read_body(&mut request, &mut prebody);

                    let text_len = serde_json::from_str::<serde_json::Value>(&body)
                        .ok()
                        .and_then(|v| v.get("text")?.as_str().map(|s| s.len()))
                        .unwrap_or(0);

                    let speak_url = format!("{}/speak/hls", host);
                    eprintln!("  TTS HLS: requesting | {} chars input", text_len);
                    let start = std::time::Instant::now();

                    let output = crate::common::process::command("curl")
                        .args([
                            "-s",
                            "--max-time",
                            "30",
                            "-X",
                            "POST",
                            &speak_url,
                            "-H",
                            "Content-Type: application/json",
                            "-d",
                            &body,
                        ])
                        .output();

                    match output {
                        Ok(out) if out.status.success() => {
                            let result: serde_json::Value =
                                serde_json::from_slice(&out.stdout).unwrap_or_default();
                            eprintln!(
                                "  TTS HLS: session created in {}ms",
                                start.elapsed().as_millis()
                            );

                            // Wait for first segment before returning to browser
                            // Safari fails if playlist has no segments when first loaded
                            if let Some(playlist_path) =
                                result.get("playlist_url").and_then(|v| v.as_str())
                            {
                                let playlist_url = format!("{}{}", host, playlist_path);
                                for _ in 0..30 {
                                    std::thread::sleep(Duration::from_millis(500));
                                    if let Ok(check) = crate::common::process::command("curl")
                                        .args(["-s", "--max-time", "2", &playlist_url])
                                        .output()
                                    {
                                        let body = String::from_utf8_lossy(&check.stdout);
                                        if body.contains("EXTINF") {
                                            eprintln!(
                                                "  TTS HLS: first segment ready at {}ms",
                                                start.elapsed().as_millis()
                                            );
                                            break;
                                        }
                                    }
                                }
                            }
                            let header =
                                Header::from_bytes("Content-Type", "application/json").unwrap();
                            let _ = request.respond(
                                Response::from_string(result.to_string()).with_header(header),
                            );
                        }
                        Ok(out) => {
                            let err = String::from_utf8_lossy(&out.stderr);
                            let header =
                                Header::from_bytes("Content-Type", "application/json").unwrap();
                            let _ = request.respond(
                                Response::from_string(format!(
                                    r#"{{"error":"{}"}}"#,
                                    err.replace('"', "'")
                                ))
                                .with_header(header)
                                .with_status_code(502),
                            );
                        }
                        Err(e) => {
                            let header =
                                Header::from_bytes("Content-Type", "application/json").unwrap();
                            let _ = request.respond(
                                Response::from_string(format!(r#"{{"error":"{}"}}"#, e))
                                    .with_header(header)
                                    .with_status_code(500),
                            );
                        }
                    }
                } else {
                    let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                    let _ = request.respond(
                        Response::from_string(r#"{"error":"TTS not configured"}"#)
                            .with_header(header)
                            .with_status_code(404),
                    );
                }
            }

            (Method::Post, "/api/send") => {
                let body = read_body(&mut request, &mut prebody);

                let result: Result<(), String> = (|| {
                    let req: SendRequest =
                        serde_json::from_str(&body).map_err(|e| format!("Invalid JSON: {}", e))?;

                    // Resolve the target pane from cached data. A window (pane id) targets
                    // that specific Claude; otherwise fall back to the session's primary pane.
                    let (pane, id) = shared_active
                        .lock()
                        .ok()
                        .and_then(|data| {
                            let s = data.iter().find(|s| s.name == req.session)?;
                            // The session's own pane is that of its first window.
                            let (w, pane) = match &req.window {
                                Some(pid) => {
                                    let w = s.windows.iter().find(|w| &w.pane_id == pid)?;
                                    (Some(w), w.pane.clone())
                                }
                                None => (s.windows.first(), s.pane.clone()),
                            };
                            Some((pane?, w.and_then(|w| w.session_id.clone())))
                        })
                        .ok_or_else(|| "Session not found or has no Claude pane".to_string())?;
                    if let Some(why) = id.as_deref().and_then(foreman::where_held) {
                        return Err(why);
                    }
                    // Asked now: the list may be from before it went to sleep, or woke.
                    if id
                        .as_deref()
                        .is_some_and(crate::common::asleep::has_no_claude)
                    {
                        return Err(ASLEEP.to_string());
                    }

                    send_text_to_pane(&pane.0, &pane.1, &pane.2, &req.text);
                    Ok(())
                })();

                let (status, body) = match result {
                    Ok(()) => (200, r#"{"ok":true}"#.to_string()),
                    Err(msg) => (400, serde_json::json!({ "error": msg }).to_string()),
                };

                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let response = Response::from_string(body)
                    .with_header(header)
                    .with_status_code(status);
                let _ = request.respond(response);
            }

            (Method::Post, "/api/toggle-flag") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let session = req.get("session")?.as_str()?;
                    let flag = req.get("flag")?.as_str()?;
                    let value = match flag {
                        "favorite" => {
                            let mut set = load_favorite_sessions();
                            let v = if set.contains(session) {
                                set.remove(session);
                                false
                            } else {
                                set.insert(session.to_string());
                                true
                            };
                            save_favorite_sessions(&set);
                            v
                        }
                        "auto_approve" => {
                            let mut set = load_auto_approve_sessions();
                            let v = if set.contains(session) {
                                set.remove(session);
                                false
                            } else {
                                set.insert(session.to_string());
                                true
                            };
                            save_auto_approve_sessions(&set);
                            v
                        }
                        "skip" => {
                            let mut set = load_skipped_sessions();
                            let v = if set.contains(session) {
                                set.remove(session);
                                false
                            } else {
                                set.insert(session.to_string());
                                true
                            };
                            save_skipped_sessions(&set);
                            crate::common::activity::log_skip(session, v);
                            v
                        }
                        _ => return Some(r#"{"error":"unknown flag"}"#.to_string()),
                    };
                    Some(format!(r#"{{"ok":true,"value":{}}}"#, value))
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Get, "/api/projects") => {
                let registry = ProjectRegistry::load();
                let existing = get_current_tmux_session_names();
                let worktrees = crate::common::worktree::WorktreeState::load();
                let mut projects: Vec<serde_json::Value> = registry
                    .projects
                    .iter()
                    .map(|(key, config)| {
                        let session_name = ProjectRegistry::session_name(key, config);
                        serde_json::json!({
                            "key": key,
                            "emoji": config.emoji,
                            "display_name": config.display_name.as_deref().unwrap_or(key),
                            "session_name": session_name,
                            "exists": existing.contains(&session_name),
                            // Archived is a display preference, never a filter here: the
                            // endpoint reports it and each surface decides what to hide.
                            "archived": config.archived,
                            // The env: sorts group by it before the project name.
                            "auth_profile": config.auth_profile.as_deref().unwrap_or(""),
                            // Places a conversation can start in besides the checkout.
                            "worktrees": project_worktrees(&worktrees, key, &existing),
                        })
                    })
                    .collect();
                projects.sort_by(|a, b| {
                    let a_exists = a["exists"].as_bool().unwrap_or(false);
                    let b_exists = b["exists"].as_bool().unwrap_or(false);
                    b_exists
                        .cmp(&a_exists)
                        .then_with(|| a["key"].as_str().cmp(&b["key"].as_str()))
                });
                let json = serde_json::to_string(&projects).unwrap_or_else(|_| "[]".to_string());
                wire::json(request, json);
            }

            // Ambient state a remote surface polls: which window the attached client is
            // looking at (so it can mark "you are here"), and whether notifications are
            // globally muted. One ~4ms `list-clients` plus a file-existence check; no
            // registry gather.
            (Method::Get, "/api/ambient") => {
                let json = ambient_json(focus.current());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // Who was on a screen in the last ten minutes: automatic sleep leaves those alone,
            // and `hive sleep --dry-run` asks. `greetings`: this build opens those, which
            // `hive greeting --dry-run` wants to know.
            (Method::Get, "/api/auto-sleep") => {
                wire::json(
                    request,
                    serde_json::json!({ "shown": screens.ago(), "greetings": true }).to_string(),
                );
            }

            // The same payload, pushed: held open until the client moves past the
            // generation the page has seen (or `FOCUS_WAIT`). No `gen` answers at once,
            // which is how the page learns the current one. Its own thread, because
            // this loop serves every other request one at a time.
            (Method::Get, url) if path == "/api/ambient-wait" => {
                let seen = query_param(url, "gen").and_then(|g| g.parse::<u64>().ok());
                let focus = Arc::clone(&focus);
                std::thread::spawn(move || {
                    let gen = match seen {
                        Some(seen) => focus.wait_past(seen, FOCUS_WAIT),
                        None => focus.current(),
                    };
                    let json = ambient_json(gen);
                    let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                    let _ = request.respond(Response::from_string(json).with_header(header));
                });
            }

            // From the tmux focus hooks (`hive event focus`): the client moved, wake
            // every `/api/ambient-wait`.
            (Method::Post, "/api/focus-nudge") => {
                focus.bump();
                let _ = request.respond(Response::from_string("{}"));
            }

            // Token spend for ONE conversation — the one the sidebar's stats pane
            // is showing.
            //
            // Deliberately per-conversation and on demand rather than part of the
            // 1s gather: usage needs every assistant line of a transcript, and the
            // corpus here is ~446MB (largest single file 67MB). The conversation
            // you're actively using is exactly the one whose transcript would be
            // re-read every tick. `usage_for_transcript` folds in only the bytes
            // appended since it last looked, so the warm path is a stat plus an 8KB
            // fingerprint read.
            // The Notes pane: a free-form scratchpad per conversation, kept in the
            // same overlay (`conversations.json`) as pin / note / archive.
            (Method::Get, url) if path == "/api/conv-notes" => {
                let json = match query_param(url, "id") {
                    Some(id) => {
                        let notes = crate::common::registry::ConversationSidecar::load()
                            .conversations
                            .get(&id)
                            .map(|o| o.notes.clone())
                            .unwrap_or_default();
                        serde_json::json!({ "id": id, "notes": notes }).to_string()
                    }
                    None => r#"{"error":"missing id"}"#.to_string(),
                };
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Post, "/api/conv-notes") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let id = req.get("id")?.as_str()?;
                    let notes = req.get("notes")?.as_str()?;
                    // Only for a conversation that exists: the id is a key into a file
                    // every surface loads, and a LAN-reachable endpoint shouldn't be
                    // able to fill it with arbitrary records.
                    crate::common::jsonl::find_jsonl_by_session_id_anywhere(id)?;
                    let text = notes.trim_end().to_string();
                    Some(saved_json(
                        crate::common::registry::ConversationSidecar::edit(id, |o| o.notes = text),
                    ))
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Get, url) if path == "/api/conv-stats" => {
                let json = match query_param(url, "id") {
                    Some(id) => {
                        match crate::common::jsonl::find_jsonl_by_session_id_anywhere(&id) {
                            Some(transcript) => {
                                let usage =
                                    crate::common::usage::usage_for_transcript(&id, &transcript);
                                let cfg = crate::common::config::HiveConfig::load();
                                let (main_cost, side_cost, unpriced) = cfg.cost_breakdown(&usage);
                                let total: f64 = main_cost.values().chain(side_cost.values()).sum();
                                let priced = !main_cost.is_empty() || !side_cost.is_empty();

                                // Git state of the tree this conversation works in.
                                // Resolved server-side from the transcript's own cwd
                                // rather than taken from the client: this ends up as
                                // the directory `git` is run in, and that is not a
                                // value a query parameter should get to choose.
                                //
                                // The transcript's first cwd is the LAUNCH dir, which
                                // is the right one — the same rule `registry::home_cwd`
                                // follows, and it survives a conversation cd-ing around.
                                let health =
                                    crate::common::jsonl::read_conversation_meta(&transcript)
                                        .0
                                        .and_then(|cwd| {
                                            crate::common::worktree_health::health_for_cwd(&cwd)
                                        });

                                serde_json::json!({
                                    "id": id,
                                    "usage": usage,
                                    "totals": usage.totals(),
                                    "cost_main": main_cost,
                                    "cost_sidechain": side_cost,
                                    "cost_usd": priced.then_some(total),
                                    "unpriced_models": unpriced,
                                    "worktree": health,
                                })
                                .to_string()
                            }
                            None => {
                                r#"{"error":"no transcript for that conversation"}"#.to_string()
                            }
                        }
                    }
                    None => r#"{"error":"missing id"}"#.to_string(),
                };
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // What one conversation has going and has left behind: background tasks
            // still running (live conversations only — an unmatched launch in a dead
            // one would read as running forever), the Artifacts it published, and the
            // links written in its messages. A whole-transcript read, so on demand.
            (Method::Get, url) if path == "/api/conv-work" => {
                let json = match query_param(url, "id") {
                    Some(id) => {
                        match crate::common::jsonl::find_jsonl_by_session_id_anywhere(&id) {
                            Some(transcript) => {
                                let live_cwd = shared_active.lock().ok().and_then(|active| {
                                    active
                                        .iter()
                                        .flat_map(|s| &s.windows)
                                        .find(|w| w.session_id.as_deref() == Some(id.as_str()))
                                        .and_then(|w| w.cwd.clone())
                                });
                                let running: Vec<RunningTaskView> = live_cwd
                                    .map(|cwd| {
                                        crate::common::jsonl::get_running_tasks_for(&cwd, Some(&id))
                                            .into_iter()
                                            .map(Into::into)
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let work = crate::common::conv_work::for_transcript(&transcript);
                                serde_json::json!({
                                    "id": id,
                                    "running": running,
                                    "artifacts": work.artifacts,
                                    "links": work.links,
                                })
                                .to_string()
                            }
                            None => {
                                r#"{"error":"no transcript for that conversation"}"#.to_string()
                            }
                        }
                    }
                    None => r#"{"error":"missing id"}"#.to_string(),
                };
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // Every Artifact the conversations of one project published, grouped by
            // where they ran (the checkout, then each worktree). Answers from its own
            // thread: the first call reads every transcript of the project.
            (Method::Get, url) if path == "/api/project-artifacts" => {
                let project = query_param(url, "project").unwrap_or_default();
                let convs: Vec<ConversationView> = shared_conversations
                    .lock()
                    .map(|c| {
                        c.iter()
                            .filter(|c| c.project_key.as_deref() == Some(project.as_str()))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                std::thread::spawn(move || {
                    let json = project_artifacts_json(&project, &convs);
                    let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                    let _ = request.respond(Response::from_string(json).with_header(header));
                });
            }

            // Move the attached tmux client to a conversation's window.
            //
            // Resolves a concrete client rather than using a bare `switch-client`: this
            // server runs inside the detached `__hive_web` session, so "the current
            // client" is nobody. Focus is logged by the `after-select-window` hook, so
            // there is deliberately no `log_focus` call here — it would double-count.
            (Method::Post, "/api/switch") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let session = req.get("session")?.as_str()?;
                    let window = req.get("window_index").and_then(|w| {
                        w.as_str()
                            .map(|s| s.to_string())
                            .or_else(|| w.as_u64().map(|n| n.to_string()))
                    });
                    let clients = crate::common::tmux::list_clients();
                    let Some(client) = crate::common::tmux::pick_client(&clients) else {
                        return Some(
                            r#"{"ok":false,"error":"no attached tmux client"}"#.to_string(),
                        );
                    };
                    let tty = client.tty.clone();
                    let ok =
                        crate::common::tmux::switch_client_to(&tty, session, window.as_deref());
                    // Opening a skipped conversation is choosing to work in it.
                    if ok {
                        crate::common::persistence::unskip_session(session);
                    }
                    Some(format!(
                        r#"{{"ok":{},"client":{}}}"#,
                        ok,
                        serde_json::Value::from(tty)
                    ))
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // Toggle a PROJECT's mute — a remembered preference in `muted-projects.txt`,
            // keyed by project key, honoured by the hook notifier for future sessions of
            // that project. Same file the TUI's project-detail `m` writes.
            (Method::Post, "/api/toggle-project-mute") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let key = req.get("key")?.as_str()?.to_string();
                    let mut muted = crate::common::persistence::load_muted_projects();
                    let now = if muted.contains(&key) {
                        muted.remove(&key);
                        false
                    } else {
                        muted.insert(key);
                        true
                    };
                    crate::common::persistence::save_muted_projects(&muted);
                    Some(format!(r#"{{"ok":true,"muted":{}}}"#, now))
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // Toggle the global mute flag — the same `muted-global` file the TUI's `G`
            // writes and the hook notifier reads, so the two surfaces agree.
            (Method::Post, "/api/toggle-mute") => {
                let now = !crate::common::persistence::is_globally_muted();
                crate::common::persistence::set_global_mute(now);
                let json = format!(r#"{{"ok":true,"global_mute":{}}}"#, now);
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // Start a conversation in a project, one of its worktrees, or a worktree
            // created for it. Only registered keys are accepted, never a path: this is
            // reachable from the LAN.
            (Method::Post, "/api/new-conversation") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Result<String, String> {
                    let req: serde_json::Value =
                        serde_json::from_str(&body).map_err(|_| "invalid request")?;
                    let field = |k: &str| {
                        req.get(k)
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                    };
                    let project = field("project").ok_or("missing project")?;
                    let prompt = field("prompt");
                    if let Some(branch) = field("new_branch") {
                        if !ProjectRegistry::load().projects.contains_key(&project) {
                            return Err(format!("unknown project '{project}'"));
                        }
                        if !crate::serve::dispatch::valid_branch(&branch) {
                            return Err(format!("'{branch}' isn't a valid branch name"));
                        }
                        let id = crate::serve::dispatch::start_worktree_job(
                            &jobs,
                            project,
                            branch,
                            prompt.unwrap_or_default(),
                        );
                        return Ok(format!(r#"{{"ok":true,"job":{id}}}"#));
                    }
                    let started = crate::common::conversations::start_conversation(
                        &project,
                        field("branch").as_deref(),
                        prompt.as_deref(),
                        true,
                    )
                    .map_err(|e| format!("{e:#}"))?;
                    Ok(serde_json::json!({ "ok": true, "session": started.session }).to_string())
                })()
                .unwrap_or_else(|e| serde_json::json!({ "error": e }).to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // Fork a live conversation into a new window beside it. The session is
            // looked up server-side from the id, like `/api/close-window`.
            (Method::Post, "/api/fork") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Result<String, String> {
                    let req: serde_json::Value =
                        serde_json::from_str(&body).map_err(|_| "invalid request")?;
                    let id = req.get("id").and_then(|v| v.as_str()).ok_or("missing id")?;
                    let session = shared_conversations
                        .lock()
                        .ok()
                        .and_then(|cs| {
                            cs.iter()
                                .find(|c| c.id == id && c.lifecycle == "live")
                                .and_then(|c| c.placement.as_ref().map(|p| p.session_name.clone()))
                        })
                        .ok_or("not a live conversation")?;
                    let src = crate::common::fork::ForkSource::locate(id)
                        .map_err(|e| format!("{e:#}"))?;
                    let dst = crate::common::fork::ForkTarget::beside(&src, session);
                    let forked = crate::common::fork::fork(&src, &dst, None, false)
                        .map_err(|e| format!("{e:#}"))?;
                    Ok(serde_json::json!({ "ok": true, "session": forked.session }).to_string())
                })()
                .unwrap_or_else(|e| serde_json::json!({ "error": e }).to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Post, "/api/connect") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let session_name = req.get("session_name")?.as_str()?;
                    let ok = connect_project(session_name);
                    Some(format!(r#"{{"ok":{}}}"#, ok))
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Get, url) if url.starts_with("/api/session-info?") => {
                let session_name = url.split('?').nth(1).and_then(|qs| {
                    qs.split('&').find_map(|param| {
                        let (k, v) = param.split_once('=')?;
                        if k == "session" {
                            Some(urldecode(v))
                        } else {
                            None
                        }
                    })
                });

                let json = if let Some(name) = session_name {
                    let session_data = shared_active
                        .lock()
                        .ok()
                        .and_then(|data| data.iter().find(|s| s.name == name).cloned());

                    if let Some(s) = session_data {
                        let favorites = load_favorite_sessions();
                        let auto_approve = load_auto_approve_sessions();
                        let skipped = load_skipped_sessions();
                        let todos = load_session_todos();
                        let todos_done = load_completed_todos();

                        let active_todos: Vec<&str> = todos
                            .get(&name)
                            .map(|v| v.iter().map(|s| s.as_str()).collect())
                            .unwrap_or_default();
                        let done_todos: Vec<&str> = todos_done
                            .get(&name)
                            .map(|v| v.iter().map(|s| s.as_str()).collect())
                            .unwrap_or_default();

                        let processes: Vec<serde_json::Value> = s
                            .processes
                            .iter()
                            .map(|p| {
                                serde_json::json!({
                                    "name": p.name,
                                    "cpu_percent": p.cpu_percent,
                                    "memory_kb": p.memory_kb,
                                    "command": p.command,
                                })
                            })
                            .collect();

                        serde_json::json!({
                            "name": s.name,
                            "cwd": s.cwd,
                            "ports": s.ports,
                            "processes": processes,
                            "cpu": s.cpu,
                            "mem_kb": s.mem_kb,
                            "favorite": favorites.contains(&name),
                            "auto_approve": auto_approve.contains(&name),
                            "skipped": skipped.contains(&name),
                            "todos": active_todos,
                            "todos_done": done_todos,
                        })
                        .to_string()
                    } else {
                        r#"{"error":"session not found"}"#.to_string()
                    }
                } else {
                    r#"{"error":"missing session param"}"#.to_string()
                };

                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // ── Todo dispatch (the sidebar's "start" dialog) — see `serve::dispatch`.
            //
            // What the dialog needs to decide which options to offer: the project
            // the session belongs to (none ⇒ no worktree option).
            (Method::Get, url) if path == "/api/todo-target" => {
                let json = match query_param(url, "session") {
                    Some(session) => {
                        let t = crate::common::conversations::resolve_session_target(&session);
                        serde_json::json!({ "project": t.map(|t| t.project) }).to_string()
                    }
                    None => r#"{"error":"missing session"}"#.to_string(),
                };
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // A branch name for a todo. May call a model (~6s), so it answers from
            // its own thread — this loop serves every other request one at a time,
            // and the sidebar polls on a 1.5s cadence. A `POST`, because a `GET` from another
            // website can't always be told apart (`serve/guard.rs`).
            (Method::Post, "/api/todo-branch") => {
                let body = read_body(&mut request, &mut prebody);
                let req: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let field = |k: &str| req.get(k).and_then(|v| v.as_str()).map(str::to_string);
                let (session, text) = (field("session"), field("text"));
                std::thread::spawn(move || {
                    let json = match (session, text) {
                        (Some(session), Some(text)) => {
                            match crate::common::conversations::resolve_session_target(&session) {
                                Some(t) => {
                                    let (branch, source) =
                                        crate::serve::dispatch::suggest_branch(&t.project, &text);
                                    serde_json::json!({
                                        "project": t.project, "branch": branch, "source": source
                                    })
                                    .to_string()
                                }
                                None => r#"{"error":"not a registered project"}"#.to_string(),
                            }
                        }
                        _ => r#"{"error":"missing session or text"}"#.to_string(),
                    };
                    let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                    let _ = request.respond(Response::from_string(json).with_header(header));
                });
            }

            (Method::Get, url) if path == "/api/job" => {
                let job = query_param(url, "id")
                    .and_then(|id| id.parse::<u64>().ok())
                    .and_then(|id| jobs.get(id));
                let json = match job {
                    Some(j) => serde_json::to_string(&j).unwrap_or_default(),
                    None => r#"{"state":"error","message":"unknown job"}"#.to_string(),
                };
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // Turn a todo into work:
            //   send     — type it into the current conversation (`window` = pane id)
            //   new      — a new conversation in the same session, and go there
            //   worktree — a new worktree on `branch`, started on the todo (a job)
            // The todo stays active: starting work isn't finishing it.
            (Method::Post, "/api/todo-dispatch") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Result<String, String> {
                    let req: serde_json::Value =
                        serde_json::from_str(&body).map_err(|_| "invalid request")?;
                    let field = |k: &str| req.get(k).and_then(|v| v.as_str()).map(str::to_string);
                    let session = field("session").ok_or("missing session")?;
                    let text = field("text").ok_or("missing text")?;
                    let mode = field("mode").ok_or("missing mode")?;
                    match mode.as_str() {
                        "send" => {
                            let pane_id = field("window").ok_or("missing window")?;
                            let (pane, status, id) = shared_active
                                .lock()
                                .ok()
                                .and_then(|data| {
                                    let s = data.iter().find(|s| s.name == session)?;
                                    let w = s.windows.iter().find(|w| w.pane_id == pane_id)?;
                                    Some((w.pane.clone()?, w.status.clone(), w.session_id.clone()))
                                })
                                .ok_or("that conversation isn't running")?;
                            // Checked HERE, not trusted from the client: typing into
                            // a permission / plan / question prompt answers it — the
                            // Enter picks the default option.
                            if status.as_ref().is_some_and(|s| s.blocks_human()) {
                                return Err("it's waiting on a decision — answer that first".into());
                            }
                            if let Some(why) = id.as_deref().and_then(foreman::where_held) {
                                return Err(why);
                            }
                            if id
                                .as_deref()
                                .is_some_and(crate::common::asleep::has_no_claude)
                            {
                                return Err(ASLEEP.into());
                            }
                            send_text_to_pane(&pane.0, &pane.1, &pane.2, &text);
                            Ok(r#"{"ok":true}"#.into())
                        }
                        "new" => {
                            crate::common::conversations::start_task_in_session(&session, &text)
                                .map_err(|e| format!("{e:#}"))?;
                            // The new window is the session's current one, so a
                            // session-level switch lands on it. The phone passes
                            // `switch: false`: it has no tmux client, and moving the
                            // one on the desk from another room is a surprise.
                            if req.get("switch").and_then(|v| v.as_bool()) != Some(false) {
                                let clients = crate::common::tmux::list_clients();
                                if let Some(c) = crate::common::tmux::pick_client(&clients) {
                                    crate::common::tmux::switch_client_to(&c.tty, &session, None);
                                }
                            }
                            Ok(r#"{"ok":true}"#.into())
                        }
                        "worktree" => {
                            let branch = field("branch").unwrap_or_default();
                            let branch = branch.trim().to_string();
                            if !crate::serve::dispatch::valid_branch(&branch) {
                                return Err(format!("'{branch}' isn't a valid branch name"));
                            }
                            let project =
                                crate::common::conversations::resolve_session_target(&session)
                                    .ok_or("this session isn't a registered project")?
                                    .project;
                            let id = crate::serve::dispatch::start_worktree_job(
                                &jobs,
                                project,
                                branch,
                                text.clone(),
                            );
                            Ok(format!(r#"{{"ok":true,"job":{id}}}"#))
                        }
                        _ => Err("unknown mode".into()),
                    }
                })()
                .unwrap_or_else(|e| serde_json::json!({ "error": e }).to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            // Both lists for one session — the sidebar's Todos pane shows the done
            // tail too, which `/api/session-info` doesn't carry.
            (Method::Get, url) if path == "/api/todos" => {
                let json = match query_param(url, "session") {
                    Some(session) => {
                        let todos = load_session_todos().remove(&session).unwrap_or_default();
                        let done = load_completed_todos().remove(&session).unwrap_or_default();
                        serde_json::json!({ "session": session, "todos": todos, "done": done })
                            .to_string()
                    }
                    None => r#"{"error":"missing session"}"#.to_string(),
                };
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Post, "/api/todos") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let session = req.get("session")?.as_str()?.to_string();
                    let action = req.get("action")?.as_str()?;
                    let index = || Some(req.get("index")?.as_u64()? as usize);
                    // Take item `i` out of a list; an index past its end changes nothing.
                    let take = |list: &mut Todos, i: usize| {
                        let items = list.get_mut(&session).filter(|l| i < l.len())?;
                        Some(items.remove(i))
                    };
                    let saved = match action {
                        "add" => {
                            let text = req.get("text")?.as_str()?.to_string();
                            edit_active_todos(|todos| {
                                todos.entry(session.clone()).or_default().push(text);
                                Ok(())
                            })
                        }
                        "delete" => {
                            let i = index()?;
                            edit_active_todos(|todos| {
                                take(todos, i);
                                Ok(())
                            })
                        }
                        // `reopen` moves a DONE item back to the active list (index into done).
                        "done" | "reopen" => {
                            let i = index()?;
                            edit_todos(|todos, done| {
                                let (from, to) = match action {
                                    "done" => (todos, done),
                                    _ => (done, todos),
                                };
                                if let Some(item) = take(from, i) {
                                    to.entry(session.clone()).or_default().push(item);
                                }
                                Ok(())
                            })
                        }
                        _ => return Some(r#"{"error":"unknown action"}"#.to_string()),
                    };
                    if saved.is_err() {
                        return Some(saved_json(saved));
                    }
                    let todos = load_session_todos().remove(&session).unwrap_or_default();
                    let done = load_completed_todos().remove(&session).unwrap_or_default();
                    Some(serde_json::json!({"ok": true, "todos": todos, "done": done}).to_string())
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Post, "/api/tts-cancel") => {
                if let Some(ref host) = tts_host {
                    let body = read_body(&mut request, &mut prebody);
                    let json = (|| -> Option<String> {
                        let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                        let sid = req.get("session_id")?.as_str()?;
                        let url = format!("{}/hls/{}", host, sid);
                        eprintln!("  TTS cancel: {}", sid);
                        let _ = crate::common::process::command("curl")
                            .args(["-s", "-X", "DELETE", &url])
                            .output();
                        Some(r#"{"ok":true}"#.to_string())
                    })()
                    .unwrap_or_else(|| r#"{"ok":true}"#.to_string());
                    let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                    let _ = request.respond(Response::from_string(json).with_header(header));
                } else {
                    let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                    let _ = request
                        .respond(Response::from_string(r#"{"ok":true}"#).with_header(header));
                }
            }

            (Method::Post, "/api/kill-session") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let session = req.get("session")?.as_str()?;
                    let ok = kill_tmux_session(session);
                    Some(format!(r#"{{"ok":{}}}"#, ok))
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Get, "/api/frozen") => {
                // List frozen Claude windows, newest first.
                use crate::common::frozen::{relative_time, FrozenState};
                let state = FrozenState::load();
                let sidecar = crate::common::registry::ConversationSidecar::load();
                // What is set aside on OTHER machines (frozen or closed there) goes
                // below; the caches are for this machine's own rows.
                let (caches, elsewhere, in_foreman) = shared_conversations
                    .lock()
                    .map(|convs| {
                        // Not set aside: it runs there, and can't be thawed.
                        let in_foreman: std::collections::HashSet<String> = convs
                            .iter()
                            .filter(|c| c.foreman.is_some())
                            .map(|c| c.id.clone())
                            .collect();
                        let caches: std::collections::HashMap<String, _> = convs
                            .iter()
                            .filter_map(|c| Some((c.id.clone(), c.cache?)))
                            .collect();
                        let elsewhere = crate::serve::server::elsewhere_rows(&convs);
                        (caches, elsewhere, in_foreman)
                    })
                    .unwrap_or_default();
                let mut list: Vec<serde_json::Value> = state
                    .sorted()
                    .iter()
                    .filter(|e| !in_foreman.contains(&e.key()))
                    .map(|e| {
                        serde_json::json!({
                            "key": e.key(),
                            "session_name": e.session_name,
                            "window_label": e.window_label(),
                            "note": e.note,
                            "frozen_at": e.frozen_at,
                            "relative": relative_time(&e.frozen_at),
                            "cache": caches.get(&e.key()),
                            "marks": e.claude_session_id.as_deref().and_then(|id| {
                                crate::common::reports::conv_marks(id, &sidecar)
                            }),
                        })
                    })
                    .collect();
                list.extend(elsewhere);
                let json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".to_string());
                wire::json(request, json);
            }

            (Method::Post, "/api/freeze") => {
                // Freeze one Claude window. The frontend posts the window's identity (it has
                // it from /api/active); we kill that window and record it for resume. What is
                // recorded comes from our own list: pages, and other machines' hives, also
                // send a `cwd` and a `window_name`, which are not read.
                let body = read_body(&mut request, &mut prebody);
                // On its own thread: it gathers again.
                let shared_active = Arc::clone(&shared_active);
                std::thread::spawn(move || {
                    let json = (|| -> Option<String> {
                        use crate::common::frozen::freeze_window;
                        let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                        let session = req.get("session")?.as_str()?;
                        let window_index = req.get("window_index")?.as_str()?;
                        let id = req.get("session_id").and_then(|v| v.as_str());
                        let note = req.get("note").and_then(|v| v.as_str()).unwrap_or("");
                        // The caller's view of that window may be old (another machine's is
                        // a poll behind, a phone's page older): never kill a window that now
                        // holds a different conversation.
                        let active = shared_active.lock().map(|d| d.clone()).unwrap_or_default();
                        let done =
                            crate::serve::server::freeze_target(&active, session, window_index, id)
                                .and_then(|target| {
                                    freeze_window(&target, note).map_err(|e| e.to_string())
                                });
                        match done {
                            Ok(_) => Some(r#"{"ok":true}"#.to_string()),
                            Err(e) => Some(serde_json::json!({ "error": e }).to_string()),
                        }
                    })()
                    .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                    let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                    let _ = request.respond(Response::from_string(json).with_header(header));
                });
            }

            (Method::Post, "/api/resume") => {
                // Reopen a closed (resumable) conversation by id: resume it in its
                // project/worktree session under its auth profile, creating the session
                // if needed. Frozen conversations go through /api/thaw instead.
                // One that sleeps gets its Claude back in its window: a page has no use for the
                // view of it.
                let body = read_body(&mut request, &mut prebody);
                // On its own thread: it gathers, and a wake waits for Claude to be up.
                std::thread::spawn(move || {
                    let json = (|| -> Option<String> {
                        let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                        let id = req.get("id")?.as_str()?;
                        // Looked up from the source of truth (correct cwd/auth/parent), never
                        // trusting client-supplied fields.
                        let reg = crate::common::conversations::gather_conversations_since(
                            crate::common::conversations::ANY_AGE,
                        );
                        // One reopen after another: their commands could land in each other's
                        // pane. A wake has a pane of its own, and takes longer.
                        static ONE: Mutex<()> = Mutex::new(());
                        let asleep = reg.conversations.get(id)?.is_asleep();
                        let _one = (!asleep).then(|| ONE.lock());
                        let result = crate::common::conversations::bring_back(id, None)
                            .map(|p| p.session_name);
                        Some(
                            match result {
                                Ok(session) => serde_json::json!({"ok": true, "session": session}),
                                Err(e) => serde_json::json!({"error": e.to_string()}),
                            }
                            .to_string(),
                        )
                    })()
                    .unwrap_or_else(|| r#"{"error":"conversation not found"}"#.to_string());
                    let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                    let _ = request.respond(Response::from_string(json).with_header(header));
                });
            }

            (Method::Post, "/api/thaw") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let key = req.get("key")?.as_str()?;
                    match crate::common::frozen::thaw_window(key) {
                        Ok(session_name) => {
                            Some(format!(r#"{{"ok":true,"session":"{}"}}"#, session_name))
                        }
                        Err(e) => Some(saved_json(Err(e))),
                    }
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Post, "/api/discard-frozen") => {
                let body = read_body(&mut request, &mut prebody);
                let json = (|| -> Option<String> {
                    let req: serde_json::Value = serde_json::from_str(&body).ok()?;
                    let key = req.get("key")?.as_str()?;
                    match crate::common::frozen::discard_frozen(key) {
                        Ok(removed) => Some(format!(r#"{{"ok":{removed}}}"#)),
                        Err(e) => Some(saved_json(Err(e))),
                    }
                })()
                .unwrap_or_else(|| r#"{"error":"invalid request"}"#.to_string());
                let header = Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = request.respond(Response::from_string(json).with_header(header));
            }

            (Method::Get, url) if url.starts_with("/hls/") => {
                // Proxy HLS playlist and segments from TTS server (same-origin for iOS Safari)
                if let Some(ref host) = tts_host {
                    let tts_url = format!("{}{}", host, url);
                    eprintln!("  HLS proxy: {} -> {}", url, tts_url);
                    let content_type = if url.ends_with(".m3u8") {
                        "application/vnd.apple.mpegurl"
                    } else if url.ends_with(".m4s") || url.ends_with(".mp4") {
                        "audio/mp4"
                    } else {
                        "video/MP2T"
                    };

                    match crate::common::process::command("curl")
                        // `-g`: `[1-9999]` in the address is not a range to fetch.
                        .args(["-g", "-s", "--max-time", "10", &tts_url])
                        .output()
                    {
                        Ok(out) if out.status.success() => {
                            let body = &out.stdout;
                            let is_error = body.first() == Some(&b'{');
                            if is_error || body.is_empty() {
                                let preview = String::from_utf8_lossy(&body[..body.len().min(100)]);
                                eprintln!(
                                    "  HLS proxy: {} -> 404 ({}B: {})",
                                    url,
                                    body.len(),
                                    preview
                                );
                                let response =
                                    Response::from_string("Not Found").with_status_code(404);
                                let _ = request.respond(response);
                            } else {
                                eprintln!(
                                    "  HLS proxy: {} -> 200 ({} bytes, {})",
                                    url,
                                    body.len(),
                                    content_type
                                );
                                let header =
                                    Header::from_bytes("Content-Type", content_type).unwrap();
                                let response =
                                    Response::from_data(body.to_vec()).with_header(header);
                                let _ = request.respond(response);
                            }
                        }
                        _ => {
                            let response = Response::from_string("Not Found").with_status_code(404);
                            let _ = request.respond(response);
                        }
                    }
                } else {
                    let response = Response::from_string("Not Found").with_status_code(404);
                    let _ = request.respond(response);
                }
            }

            _ => {
                let response = Response::from_string("Not Found").with_status_code(404);
                let _ = request.respond(response);
            }
        }
    }

    Ok(())
}

/// Why nothing is typed into a sleeping conversation.
const ASLEEP: &str = "it is asleep, so nothing was sent: wake it first";

/// Percent-decoding for URL query parameters (handles multi-byte UTF-8).
/// Extract and URL-decode a query-string parameter from a request URL.
/// `/api/project-artifacts`: one row per Artifact (the newest publish wins when two
/// conversations published to the same one), grouped by the conversation's parent —
/// the project's own checkout first, then worktrees by name.
fn project_artifacts_json(project: &str, convs: &[ConversationView]) -> String {
    use std::collections::BTreeMap;
    let mut rows: Vec<(String, serde_json::Value, String)> = Vec::new();
    let mut conversations = 0;
    for c in convs {
        let Some(transcript) = crate::common::jsonl::find_jsonl_by_session_id_anywhere(&c.id)
        else {
            continue;
        };
        let work = crate::common::conv_work::for_transcript(&transcript);
        if !work.artifacts.is_empty() {
            conversations += 1;
        }
        let place = c
            .parent
            .as_deref()
            .and_then(|p| p.strip_prefix(project))
            .and_then(|p| p.strip_prefix('/'))
            .unwrap_or("")
            .to_string();
        for a in work.artifacts {
            let row = serde_json::json!({
                "url": a.url,
                "title": a.title,
                "version": a.version,
                "updated_at": a.updated_at,
                "conversation": c.title.clone().unwrap_or_else(|| c.short_id.clone()),
                "conversation_id": c.id,
            });
            match rows.iter_mut().find(|(url, _, _)| *url == a.url) {
                Some(existing) => {
                    if existing.1["updated_at"].as_str().unwrap_or("") < a.updated_at.as_str() {
                        *existing = (a.url, row, place.clone());
                    }
                }
                None => rows.push((a.url, row, place.clone())),
            }
        }
    }
    rows.sort_by(|a, b| {
        b.1["updated_at"]
            .as_str()
            .unwrap_or("")
            .cmp(a.1["updated_at"].as_str().unwrap_or(""))
    });
    let total = rows.len();
    // "" (the checkout) sorts first.
    let mut groups: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
    for (_, row, place) in rows {
        groups.entry(place).or_default().push(row);
    }
    let groups: Vec<serde_json::Value> = groups
        .into_iter()
        .map(|(branch, items)| serde_json::json!({ "branch": branch, "items": items }))
        .collect();
    serde_json::json!({
        "project": project,
        "total": total,
        "conversations": conversations,
        "groups": groups,
    })
    .to_string()
}

/// Read the request body once. The remote gate has usually read it already (to look for a
/// remote target), in which case the handler gets that copy.
fn read_body(request: &mut tiny_http::Request, prebody: &mut Option<String>) -> String {
    if let Some(b) = prebody.take() {
        return b;
    }
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);
    body
}

/// What a remote row CAN be asked for, done by its own machine through its own API.
/// Deliberately not here: `kill-session` and `close-window` (another machine's windows are
/// not ours to destroy), `fork`, `stage`, `connect`, `todo-dispatch` and the notes.
const PROXIED_POSTS: &[&str] = &[
    "/api/send",
    "/api/freeze",
    "/api/thaw",
    "/api/discard-frozen",
    "/api/resume",
    "/api/todos",
];

/// The proxied endpoints that say what they act on by SESSION name (the others, by
/// conversation id).
const SESSION_KEYED: &[&str] = &["/api/send", "/api/freeze", "/api/todos"];

/// Whether any of `named` is the listed name of a session on another machine.
fn names_remote_session(named: &[String], active: &[SessionView]) -> bool {
    active
        .iter()
        .any(|s| s.host.is_some() && named.contains(&s.name))
}

/// Reads that are answered by the machine the conversation is on.
const PROXIED_GETS: &[&str] = &["/api/messages", "/api/session-info", "/api/todos"];

/// The listed pane id of a remote window (`"%7@pc"`) as its own machine knows it (`"%7"`).
fn bare_pane<'a>(pane: &'a str, host: &str) -> &'a str {
    pane.strip_suffix(&format!("@{host}")).unwrap_or(pane)
}

/// A request body about a remote row, rewritten to name things as `host` does: the bare
/// session name, its own pane id. A `thaw` of a conversation that is merely closed there
/// (the lists show it beside the frozen ones) becomes a `resume`. A `host` field in the
/// request is dropped: the row decided where this goes, the request does not.
fn for_the_remote<'p>(
    path: &'p str,
    body: &str,
    host: &str,
    frozen_there: &dyn Fn(&str) -> bool,
) -> (&'p str, serde_json::Value) {
    let mut req: serde_json::Value =
        serde_json::from_str(body).unwrap_or_else(|_| serde_json::json!({}));
    let Some(o) = req.as_object_mut() else {
        return (path, serde_json::json!({}));
    };
    o.remove("host");
    for key in ["session", "session_name"] {
        if let Some(v) = o.get(key).and_then(|v| v.as_str()).map(str::to_string) {
            let bare = crate::common::registry::bare_session_name(&v, host).to_string();
            o.insert(key.to_string(), bare.into());
        }
    }
    if let Some(v) = o.get("window").and_then(|v| v.as_str()).map(str::to_string) {
        o.insert("window".to_string(), bare_pane(&v, host).into());
    }
    if path == "/api/thaw" {
        let key = o.get("key").and_then(|v| v.as_str()).map(str::to_string);
        if let Some(key) = key.filter(|k| !frozen_there(k)) {
            return ("/api/resume", serde_json::json!({ "id": key }));
        }
    }
    (path, req)
}

/// The same for a GET: the path and query, with `session` and `window` as `host` names them.
fn query_for_the_remote(url: &str, host: &str) -> String {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let enc = crate::common::federation::enc;
    let parts: Vec<String> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some(("session", v)) => format!(
                "session={}",
                enc(crate::common::registry::bare_session_name(
                    &urldecode(v),
                    host
                ))
            ),
            Some(("window", v)) => format!("window={}", enc(bare_pane(&urldecode(v), host))),
            _ => p.to_string(),
        })
        .collect();
    format!("{path}?{}", parts.join("&"))
}

/// `/api/switch` for a session on another machine: open (or find) its attach window, then
/// move the attached client there. The window is opened even when no client is attached —
/// the answer then says so, and the next switch finds it.
fn open_remote_json(body: &str) -> String {
    let answer = (|| -> anyhow::Result<serde_json::Value> {
        let req: serde_json::Value = serde_json::from_str(body)?;
        let listed = req
            .get("session")
            .and_then(|s| s.as_str())
            .ok_or_else(|| anyhow::anyhow!("no session named"))?;
        let host = listed
            .rsplit_once(" @")
            .map(|(_, h)| h)
            .ok_or_else(|| anyhow::anyhow!("'{listed}' is not a session on another machine"))?;
        let index = req
            .get("window_index")
            .and_then(|w| {
                w.as_str()
                    .map(str::to_string)
                    .or_else(|| w.as_u64().map(|n| n.to_string()))
            })
            .unwrap_or_else(|| "0".to_string());
        let (local, idx) = crate::common::remote::open_window(host, listed, &index)?;
        let clients = crate::common::tmux::list_clients();
        let Some(client) = crate::common::tmux::pick_client(&clients) else {
            return Ok(serde_json::json!({
                "ok": false, "opened": true, "error": "no attached tmux client",
            }));
        };
        let ok = crate::common::tmux::switch_client_to(&client.tty, &local, Some(&idx));
        Ok(serde_json::json!({ "ok": ok, "opened": true, "client": client.tty }))
    })();
    answer
        .unwrap_or_else(|e| serde_json::json!({ "ok": false, "error": e.to_string() }))
        .to_string()
}

/// Endpoints that may name a remote session and act only on this machine's own
/// preferences: skip / favorite are kept under the listed name (`"<session> @<host>"`),
/// and a dashboard view of one is this machine's telemetry.
const REMOTE_SAFE_PATHS: &[&str] = &["/api/toggle-flag", "/api/web-event"];

/// The values in a request body that can name what it acts on: a session by name, a
/// conversation by id, a frozen entry by key.
fn body_targets(body: &str) -> Vec<String> {
    let Ok(req) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    ["session", "session_name", "id", "key", "session_id"]
        .iter()
        .filter_map(|k| req.get(k)?.as_str().map(str::to_string))
        .filter(|v| !v.is_empty())
        .collect()
}

/// `(what, host)` when any of `named` is a row that lives on another machine: a listed
/// session name (`"<session> @<host>"`) or a conversation id.
fn remote_refusal(
    named: &[String],
    active: &[SessionView],
    convs: &[ConversationView],
) -> Option<(String, String)> {
    for n in named {
        if let Some(s) = active.iter().find(|s| &s.name == n) {
            if let Some(host) = &s.host {
                let bare = crate::common::registry::bare_session_name(n, host);
                return Some((format!("'{bare}'"), host.clone()));
            }
        }
        if let Some(c) = convs.iter().find(|c| &c.id == n) {
            if let Some(host) = &c.host {
                return Some((c.short_id.clone(), host.clone()));
            }
        }
    }
    None
}

/// Whether a bind address is reachable from other machines. Anything that is not a
/// loopback address counts: `0.0.0.0`, `::`, a LAN address, or a name we cannot parse.
fn bind_is_exposed(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<std::net::IpAddr>() {
        Ok(ip) => !ip.is_loopback(),
        Err(_) => bare != "localhost",
    }
}

/// The answer of an endpoint that only saves something.
fn saved_json(saved: Result<()>) -> String {
    match saved {
        Ok(()) => serde_json::json!({ "ok": true }),
        Err(e) => serde_json::json!({ "error": e.to_string() }),
    }
    .to_string()
}

fn query_param(url: &str, key: &str) -> Option<String> {
    url.split('?').nth(1).and_then(|qs| {
        qs.split('&').find_map(|param| {
            let (k, v) = param.split_once('=')?;
            if k == key {
                Some(urldecode(v))
            } else {
                None
            }
        })
    })
}

fn urldecode(s: &str) -> String {
    let mut bytes = Vec::with_capacity(s.len());
    let mut chars = s.bytes();
    while let Some(b) = chars.next() {
        if b == b'%' {
            let hi = chars.next().unwrap_or(b'0');
            let lo = chars.next().unwrap_or(b'0');
            let hex = [hi, lo];
            if let Ok(s) = std::str::from_utf8(&hex) {
                if let Ok(val) = u8::from_str_radix(s, 16) {
                    bytes.push(val);
                    continue;
                }
            }
            bytes.push(b'%');
            bytes.push(hi);
            bytes.push(lo);
        } else if b == b'+' {
            bytes.push(b' ');
        } else {
            bytes.push(b);
        }
    }
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).to_string())
}

/// Try to get the machine's local network IP address.
/// Get all non-loopback IPv4 addresses with interface labels.
fn get_all_ips(_port: u16) -> Vec<(String, String)> {
    let output = match std::process::Command::new("ifconfig").output() {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };

    let text = String::from_utf8_lossy(&output.stdout);
    let mut results = Vec::new();
    let mut current_iface = String::new();

    for line in text.lines() {
        if !line.starts_with('\t') && !line.starts_with(' ') && line.contains(':') {
            current_iface = line.split(':').next().unwrap_or("").to_string();
        }
        if let Some(rest) = line.trim().strip_prefix("inet ") {
            let ip = rest.split_whitespace().next().unwrap_or("").to_string();
            if ip == "127.0.0.1" || ip.is_empty() {
                continue;
            }
            let label = if current_iface.starts_with("en") {
                "LAN".to_string()
            } else if current_iface.starts_with("utun") || current_iface.starts_with("tun") {
                "VPN".to_string()
            } else {
                current_iface.clone()
            };
            results.push((label, ip));
        }
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn the_phone_page_carries_the_id_of_its_own_content() {
        let id = phone_page_id(&None);
        assert_eq!(WEB_HTML.matches(PAGE_ID_MARK).count(), 1);
        let sent = phone_page(&None);
        assert!(sent.contains(&format!("const PAGE_ID = '{id}';")), "{id}");
        // The page takes nothing else for an id (`PAGE_ID` in its script).
        assert!(id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()));

        let dir = std::env::temp_dir().join(format!("hive-page-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("web.html");
        let dev = Some(file.clone());
        std::fs::write(&file, WEB_HTML).unwrap();
        assert_eq!(phone_page_id(&dev), id, "the same page from another place");
        std::fs::write(&file, format!("{WEB_HTML}<!-- -->")).unwrap();
        let other = phone_page_id(&dev);
        assert_ne!(other, id);
        assert!(phone_page(&dev).contains(&other));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The iPhone app (`ios/`, docs/ios-app.md) and the phone page talk over two names.
    /// Neither side fails loudly when they differ: the mic button just never shows.
    #[test]
    fn the_phone_page_and_the_ios_app_use_the_same_bridge_names() {
        let swift = include_str!("../../ios/App/HivePage.swift");
        let name = |constant: &str| {
            let start = format!("static let {constant} = \"");
            let rest = swift.split(&start).nth(1).expect("the constant in Bridge");
            rest.split('"').next().unwrap().to_string()
        };
        let handler = name("handler");
        let page = name("page");
        assert!(
            WEB_HTML.contains(&format!("window.webkit.messageHandlers.{handler})")),
            "web.html looks for the app under another handler name than {handler}"
        );
        assert!(
            WEB_HTML.contains(&format!("window.{page} = {{")),
            "web.html defines another object than {page} for the app to call"
        );
        // What the page posts, and what the app calls on it.
        for word in ["start", "stop", "cancel", "settings"] {
            assert!(
                WEB_HTML.contains(&format!("micPost('{word}')")),
                "page never posts {word}"
            );
            assert!(
                swift.contains(&format!("case \"{word}\"")),
                "app ignores {word}"
            );
        }
        for function in ["state", "text", "error"] {
            assert!(
                swift.contains(&format!("tell(\"{function}\"")),
                "app never calls {function}"
            );
            assert!(
                WEB_HTML.contains(&format!("\n  {function}(")),
                "page has no {function}"
            );
        }
    }

    /// The app only fills the box. Dictated text must never reach `/api/send` by itself:
    /// that types into a Claude and can answer an open permission prompt.
    #[test]
    fn dictation_in_the_phone_page_never_sends() {
        let start = WEB_HTML.find("window.hiveDictation = {").unwrap();
        let end = start + WEB_HTML[start..].find("\n};").unwrap();
        let block = &WEB_HTML[start..end];
        for forbidden in [
            "sendMessage",
            "sendQuick",
            "postSend",
            "retrySend",
            "/api/send",
            "fetch(",
            "dispatchEvent",
            ".click(",
            "submit",
        ] {
            assert!(!block.contains(forbidden), "hiveDictation uses {forbidden}");
        }
        // The app's own code has no way to send either.
        for swift in [
            include_str!("../../ios/App/HivePage.swift"),
            include_str!("../../ios/App/HiveApp.swift"),
            include_str!("../../ios/App/Hive.swift"),
            include_str!("../../ios/App/Dictation.swift"),
        ] {
            for forbidden in ["api/send", "sendMessage", "sendQuick", "postSend"] {
                assert!(!swift.contains(forbidden), "the app names {forbidden}");
            }
        }
    }

    /// Everything that ends a recording without the mic button: sending (also the quick
    /// answers), entering or leaving a conversation, and the page being hidden.
    #[test]
    fn the_phone_page_cancels_dictation_wherever_it_must() {
        let body = |start: &str| {
            let from = WEB_HTML.find(start).unwrap_or_else(|| panic!("no {start}"));
            let len = WEB_HTML[from..].find("\n}").unwrap();
            &WEB_HTML[from..from + len]
        };
        for function in [
            "async function sendQuick(",
            "async function sendMessage(",
            "function enterConversation(",
            "function showList(",
        ] {
            assert!(body(function).contains("micCancel()"), "{function}");
        }
        for event in ["'visibilitychange'", "'pagehide'"] {
            let from = WEB_HTML.find(&format!("addEventListener({event}")).unwrap();
            let handler = &WEB_HTML[from..from + 220];
            assert!(handler.contains("micCancel()"), "{event}");
        }
    }

    /// The body of a top-level function of the phone page.
    fn page_fn(start: &str) -> &'static str {
        let from = WEB_HTML.find(start).unwrap_or_else(|| panic!("no {start}"));
        let len = WEB_HTML[from..].find("\n}").unwrap();
        &WEB_HTML[from..from + len]
    }

    /// A tap on send must show at once: the bubble is drawn before the request is awaited.
    /// What the page then does with it is run for real in `tests/phone_page.rs`.
    #[test]
    fn the_phone_page_draws_a_message_before_it_is_sent() {
        let body = page_fn("async function sendQuick(");
        let sent = body.find("await postSend(").expect("sendQuick sends");
        for first in ["outboxAdd(", "renderMessages()"] {
            assert!(body.find(first).is_some_and(|at| at < sent), "{first}");
        }
        assert_eq!(WEB_HTML.matches("fetch('/api/send'").count(), 1);
        assert!(page_fn("async function postSend(").contains("fetch('/api/send'"));
        assert!(page_fn("async function sendMessage(").contains("sendTyped("));
        assert!(page_fn("async function sendTyped(").contains("sendQuick("));
        // Leaving a conversation takes its failed text out of the shared box, and entering
        // one drops what it was never going to show.
        for function in ["function enterConversation(", "function showList("] {
            assert!(
                page_fn(function).contains("takeBackFailedText()"),
                "{function}"
            );
        }
        assert!(page_fn("function enterConversation(").contains("outboxDropUnseen("));
    }

    /// The box grows with its text. Text the page writes fires no `input` event, so every
    /// such write, dictation included, goes through `setBox`, which resizes it.
    #[test]
    fn the_phone_pages_message_box_is_resized_on_every_write() {
        assert!(WEB_HTML.contains("<textarea id=\"msgInput\""));
        assert!(page_fn("function setBox(").contains("fitBox()"));
        assert!(WEB_HTML.contains("msgBox.addEventListener('input', fitBox)"));
        assert_eq!(WEB_HTML.matches("msgBox.value = ").count(), 1);
        assert!(!WEB_HTML.contains("getElementById('msgInput').value = "));
        let dictation = WEB_HTML.find("window.hiveDictation = {").unwrap();
        let end = dictation + WEB_HTML[dictation..].find("\n};").unwrap();
        assert!(WEB_HTML[dictation..end].contains("setBox(micBefore + t)"));
        assert!(!WEB_HTML[dictation..end].contains(".value = "));
    }

    /// Reading aloud with the iPhone's voice has its own pair of names, and fails as
    /// quietly as the microphone's when they differ: the bar just never shows.
    #[test]
    fn the_phone_page_and_the_ios_app_use_the_same_voice_names() {
        let swift = include_str!("../../ios/App/HivePage.swift");
        let name = |constant: &str| {
            let start = format!("static let {constant} = \"");
            let rest = swift.split(&start).nth(1).expect("the constant in Bridge");
            rest.split('"').next().unwrap().to_string()
        };
        let handler = name("voice");
        let page = name("speech");
        assert!(
            WEB_HTML.contains(&format!("window.webkit.messageHandlers.{handler})")),
            "web.html looks for the voice under another handler name than {handler}"
        );
        assert!(
            WEB_HTML.contains(&format!("window.{page} = {{")),
            "web.html defines another object than {page} for the app to call"
        );
        for word in ["ready", "speak", "hush"] {
            assert!(
                WEB_HTML.contains(&format!("voicePost('{word}'")),
                "page never posts {word}"
            );
            assert!(
                swift.contains(&format!("case \"{word}\"")),
                "app ignores {word}"
            );
        }
        let block = block_of("window.hiveSpeech = {");
        for (function, call) in [
            ("mode", "call(Bridge.speech, \"mode\""),
            ("state", "say(\"state\""),
            ("error", "say(\"error\""),
        ] {
            assert!(swift.contains(call), "app never calls {function}");
            assert!(
                block.contains(&format!("\n  {function}(")),
                "page has no {function}"
            );
        }
    }

    /// From `start` to the `\n};` that closes it.
    fn block_of(start: &str) -> &'static str {
        let from = WEB_HTML.find(start).unwrap_or_else(|| panic!("no {start}"));
        let len = WEB_HTML[from..].find("\n};").unwrap();
        &WEB_HTML[from..from + len]
    }

    /// The voice only plays. Neither the page's side nor the app's may send a message or
    /// switch the microphone on.
    #[test]
    fn reading_aloud_never_sends_and_never_starts_dictation() {
        let block = block_of("window.hiveSpeech = {");
        for forbidden in [
            "sendMessage",
            "sendQuick",
            "/api/send",
            "fetch(",
            "dispatchEvent",
            ".click(",
            "submit",
            "micToggle",
            "micPost",
        ] {
            assert!(!block.contains(forbidden), "hiveSpeech uses {forbidden}");
        }
        for swift in [
            include_str!("../../ios/App/Speaker.swift"),
            include_str!("../../ios/App/SpeechText.swift"),
            include_str!("../../ios/App/VoiceChoice.swift"),
            include_str!("../../ios/App/VoiceSection.swift"),
        ] {
            for forbidden in [
                "api/send",
                "sendMessage",
                "sendQuick",
                "Dictation(",
                "dictation.",
                "AVAudioEngine",
                ".record",
            ] {
                assert!(!swift.contains(forbidden), "the voice names {forbidden}");
            }
        }
        // In the app, the only thing a voice request does to a recording is refuse.
        let page = include_str!("../../ios/App/HivePage.swift");
        let from = page.find("fileprivate func voiceAsked(").unwrap();
        let asked = &page[from..from + page[from..].find("\n    }\n").unwrap()];
        for forbidden in ["dictation", "enqueue", "start(", "run = "] {
            assert!(!asked.contains(forbidden), "voiceAsked uses {forbidden}");
        }
    }

    /// Safari and the desktop have no bridge, so nothing may switch the phone's voice on
    /// but the app's own call. Leaving a conversation stops the voice like the server's.
    #[test]
    fn the_phone_voice_is_only_on_inside_the_app_and_stops_with_the_conversation() {
        let sets: Vec<_> = WEB_HTML.match_indices("phoneVoice = ").collect();
        assert_eq!(sets.len(), 2, "the declaration and hiveSpeech.mode");
        assert!(WEB_HTML.contains("let phoneVoice = false;"));
        assert!(block_of("window.hiveSpeech = {").contains("phoneVoice = phone === true;"));
        // Without the bridge nothing is posted, also not by a stop.
        assert!(WEB_HTML.contains("if (voiceBridge) voicePost('ready');"));
        assert!(WEB_HTML.contains("if (!voiceBridge || !voiceSpeaking) return;"));

        let body = |start: &str| {
            let from = WEB_HTML.find(start).unwrap_or_else(|| panic!("no {start}"));
            let len = WEB_HTML[from..].find("\n}").unwrap();
            &WEB_HTML[from..from + len]
        };
        assert!(body("function stopTts(").contains("phoneHush()"));
        for function in ["function enterConversation(", "function showList("] {
            assert!(body(function).contains("stopTts()"), "{function}");
        }
        // A second tap stops before anything else is looked at.
        let speak = body("function speakLastMessage(");
        let stops = speak
            .find("if (voiceSpeaking) { stopTts(); return; }")
            .expect("the second-tap guard");
        let speaks = speak.find("phoneSpeak(").expect("phoneSpeak");
        assert!(stops < speaks);
        // TLDR is the server's: it never goes to the phone's voice.
        assert!(!body("function speakTldr(").contains("phoneSpeak"));
        assert!(body("async function playTtsHls(").contains("!ttsServer"));
    }

    #[test]
    fn focus_wait_returns_at_once_when_already_past() {
        let f = FocusSignal::default();
        f.bump();
        let t = Instant::now();
        assert_eq!(f.wait_past(0, Duration::from_secs(5)), 1);
        assert!(t.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn focus_wait_times_out_without_a_bump() {
        let f = FocusSignal::default();
        assert_eq!(f.wait_past(0, Duration::from_millis(30)), 0);
    }

    #[test]
    fn focus_wait_wakes_on_bump() {
        let f = Arc::new(FocusSignal::default());
        let waiter = {
            let f = Arc::clone(&f);
            std::thread::spawn(move || f.wait_past(0, Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(20));
        let t = Instant::now();
        f.bump();
        assert_eq!(waiter.join().unwrap(), 1);
        assert!(t.elapsed() < Duration::from_millis(500));
    }

    // ── The remote view: the gate and --bind ──

    fn remote_fixtures() -> (Vec<SessionView>, Vec<ConversationView>) {
        let active: Vec<SessionView> = serde_json::from_value(serde_json::json!([
            {"name": "🐝 hive", "cpu": 0.0, "mem_kb": 0, "attached": false, "ports": [],
             "processes": []},
            {"name": "🐝 hive @mini", "host": "mini", "cpu": 0.0, "mem_kb": 0,
             "attached": false, "ports": [], "processes": []},
        ]))
        .unwrap();
        let convs: Vec<ConversationView> = serde_json::from_value(serde_json::json!([
            {"id": "local-id", "short_id": "local-id", "lifecycle": "closed"},
            {"id": "remote-id", "short_id": "remote-i", "lifecycle": "closed", "host": "mini"},
        ]))
        .unwrap();
        (active, convs)
    }

    #[test]
    fn a_request_naming_a_remote_session_or_id_is_refused_whatever_the_field() {
        let (active, convs) = remote_fixtures();
        let refused = |body: &str| remote_refusal(&body_targets(body), &active, &convs);
        // By listed session name: send, kill-session, switch, freeze, todos, connect.
        assert_eq!(
            refused(r#"{"session":"🐝 hive @mini","text":"hi"}"#),
            Some(("'🐝 hive'".into(), "mini".into()))
        );
        assert!(refused(r#"{"session_name":"🐝 hive @mini"}"#).is_some());
        // By conversation id: stage, close-window, fork, resume, conv-notes …
        assert_eq!(
            refused(r#"{"id":"remote-id","stage":"done"}"#),
            Some(("remote-i".into(), "mini".into()))
        );
        // Setting a mode names the conversation by id.
        assert!(refused(r#"{"id":"remote-id","mode":"ship"}"#).is_some());
        // … thaw / discard-frozen (`key`), freeze (`session_id`).
        assert!(refused(r#"{"key":"remote-id"}"#).is_some());
        assert!(refused(r#"{"session":"🐝 hive","session_id":"remote-id"}"#).is_some());
    }

    #[test]
    fn local_requests_pass_the_gate() {
        let (active, convs) = remote_fixtures();
        let refused = |body: &str| remote_refusal(&body_targets(body), &active, &convs);
        assert_eq!(refused(r#"{"session":"🐝 hive","text":"hi"}"#), None);
        assert_eq!(refused(r#"{"id":"local-id"}"#), None);
        assert_eq!(refused(r#"{"key":"unknown"}"#), None);
        assert_eq!(refused("not json"), None);
        assert_eq!(refused(r#"{"session":""}"#), None);
        // A `host` field routes nothing and excuses nothing.
        assert_eq!(refused(r#"{"session":"🐝 hive","host":"mini"}"#), None);
    }

    #[test]
    fn a_proxied_request_names_things_as_the_other_machine_does() {
        let frozen = |id: &str| id == "frozen-id";
        let (path, body) = for_the_remote(
            "/api/send",
            r#"{"session":"🐝 hive @mini","text":"hi","window":"%7@mini","host":"elsewhere"}"#,
            "mini",
            &frozen,
        );
        assert_eq!(path, "/api/send");
        assert_eq!(
            body,
            serde_json::json!({"session": "🐝 hive", "text": "hi", "window": "%7"})
        );
        // Thaw of a frozen one stays a thaw; of a merely closed one it is a resume.
        let (path, body) = for_the_remote("/api/thaw", r#"{"key":"frozen-id"}"#, "mini", &frozen);
        assert_eq!(
            (path, body),
            ("/api/thaw", serde_json::json!({"key": "frozen-id"}))
        );
        let (path, body) = for_the_remote("/api/thaw", r#"{"key":"closed-id"}"#, "mini", &frozen);
        assert_eq!(
            (path, body),
            ("/api/resume", serde_json::json!({"id": "closed-id"}))
        );
        assert_eq!(
            query_for_the_remote(
                "/api/messages?session=%F0%9F%90%9D%20hive%20%40mini&window=%257%40mini",
                "mini"
            ),
            "/api/messages?session=%F0%9F%90%9D%20hive&window=%257"
        );
    }

    #[test]
    fn a_session_keyed_action_is_forwarded_only_when_the_session_is_the_remote_one() {
        let (active, _) = remote_fixtures();
        let named = |body: &str| body_targets(body);
        assert!(names_remote_session(
            &named(r#"{"session":"🐝 hive @mini","text":"hi"}"#),
            &active
        ));
        // A local session with a remote id beside it: refused by the gate, never sent on.
        assert!(!names_remote_session(
            &named(r#"{"session":"🐝 hive","session_id":"remote-id"}"#),
            &active
        ));
        for p in SESSION_KEYED {
            assert!(PROXIED_POSTS.contains(p), "{p}");
        }
    }

    #[test]
    fn destroying_another_machines_windows_is_never_forwarded() {
        for path in [
            "/api/kill-session",
            "/api/close-window",
            "/api/fork",
            "/api/stage",
            // An overlay write: another machine's mode is set there, not from here.
            "/api/mode",
        ] {
            assert!(!PROXIED_POSTS.contains(&path), "{path}");
        }
    }

    #[test]
    fn only_local_preferences_may_name_a_remote_session() {
        assert_eq!(REMOTE_SAFE_PATHS, &["/api/toggle-flag", "/api/web-event"]);
    }

    #[test]
    fn only_a_loopback_bind_is_off_the_network() {
        for h in ["127.0.0.1", "::1", "[::1]", "localhost"] {
            assert!(!bind_is_exposed(h), "{h}");
        }
        for h in ["0.0.0.0", "::", "[::]", "10.0.0.5", "mini.local", "0"] {
            assert!(bind_is_exposed(h), "{h}");
        }
    }
}
