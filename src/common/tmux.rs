//! tmux command helpers.

use crate::common::config::is_hidden_session;
use crate::common::types::{TmuxPane, TmuxSession, TmuxWindow};
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Exact-match tmux target for a session name.
///
/// tmux resolves `-t <name>` in three steps: exact match, then fnmatch pattern, then
/// **prefix**. So `-t "📊 Avateen"` silently resolves to `📊 Avateen Hub` whenever the
/// former isn't running — new windows land in the wrong session, `switch-client` jumps
/// to it, and `kill-session` kills it. A leading `=` forces a literal exact match; it
/// also stops the `[project]` in a worktree session name being read as an fnmatch
/// character class.
///
/// Every session-NAME target must go through this. Pane (`%12`) and window (`@34`) ids
/// are already unambiguous — never wrap those.
pub fn exact(session: &str) -> String {
    format!("={session}")
}

/// Exact-match target for a window within a session (`=session:window`).
pub fn exact_window(session: &str, window: &str) -> String {
    format!("={session}:{window}")
}

/// Exact-match target for a pane within a session (`=session:window.pane`).
pub fn exact_pane(session: &str, window: &str, pane: &str) -> String {
    format!("={session}:{window}.{pane}")
}

/// Exact-match target for the ACTIVE PANE of a session's current window
/// (`=session:` — empty window means "current", empty pane means "active").
///
/// [`exact`] is a session target and is **not** a valid pane target: `send-keys -t
/// "=name"` fails outright with `can't find pane: =name`, so the command is never
/// typed. That silently broke every "open a window and type a command into it" path
/// (resume a conversation, thaw, new conversation, startup commands) — the window
/// appeared, running a bare shell.
///
/// The trailing `:` is what makes it a pane target while keeping the `=` exactness:
/// `=foo:` still refuses to match a live `foo bar` (verified in an isolated server).
/// Use this for every `send-keys` whose target is a session NAME.
pub fn exact_active_pane(session: &str) -> String {
    format!("={session}:")
}

/// A `tmux` command. Every tmux call in hive goes through here, for two reasons:
///
/// - It is spawned by absolute path, so that it costs one process, not one per PATH entry
///   (see [`crate::common::process::command`]).
/// - It never reaches a server it was not pointed at. Which one it talks to is the
///   environment's to say (`TMUX`, `TMUX_TMPDIR`), but tmux falls back to the one in `/tmp`
///   **without a word** when `TMUX_TMPDIR` names a directory that is gone. A hive that
///   outlived a private server would then act on the user's own; with the socket named
///   here ([`private_socket`]) it fails instead, whenever the directory went.
///
/// In unit tests it reaches no server at all.
pub fn command() -> Command {
    let mut c = Command::new(resolve_tmux_path());
    if cfg!(test) {
        c.args(["-S", "/nonexistent/hive-unit-tests"]);
    } else if let Some(socket) = private_socket(
        std::env::var_os("TMUX").as_deref(),
        std::env::var_os("TMUX_TMPDIR").as_deref(),
    ) {
        c.arg("-S").arg(socket);
    }
    c
}

/// The socket tmux means by `TMUX_TMPDIR`, for `-S`, which has no fallback. `None` = none
/// is given, or `$TMUX` names one by path (one that is empty or starts with a comma names
/// none, to tmux too).
///
/// With `-S` tmux neither makes the socket's directory nor checks that it is private, so
/// both are done here. One that is not private is left to tmux, which refuses it and says so.
fn private_socket(tmux: Option<&OsStr>, tmpdir: Option<&OsStr>) -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if tmux.is_some_and(|t| !matches!(t.as_encoded_bytes().first(), None | Some(b','))) {
        return None;
    }
    let dir = Path::new(tmpdir.filter(|d| !d.is_empty())?);
    // SAFETY: no arguments, cannot fail.
    let uid = unsafe { libc::getuid() };
    // Resolved, as tmux does: the panes get this path in `$TMUX`.
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let dir = dir.join(format!("tmux-{uid}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let private = std::fs::symlink_metadata(&dir).map_or(true, |m| {
        m.is_dir() && m.uid() == uid && m.mode() & 0o007 == 0
    });
    private.then(|| dir.join("default"))
}

/// The fields that [`parse_sessions`] reads.
const PANES: &str = "#{session_name}\t#{window_index}\t#{window_name}\t#{pane_index}\t#{pane_id}\t#{pane_pid}\t#{pane_current_path}";

/// Get all tmux sessions with their windows and panes, in one `list-panes -a`.
///
/// One call whatever the number of windows: this runs on every refresh, and a call per
/// session and per window made `hive web` spawn hundreds of processes a second.
pub fn get_tmux_sessions() -> Result<Vec<TmuxSession>> {
    let output = command()
        .args(["list-panes", "-a", "-F", PANES])
        .output()
        .context("Failed to list tmux panes")?;
    Ok(parse_sessions(&String::from_utf8_lossy(&output.stdout)))
}

/// [`get_tmux_sessions`] for a decision to delete something: a tmux that can't be asked is an
/// error, not an empty list. No tmux at all, or no server, is an empty one.
pub fn get_tmux_sessions_checked() -> Result<Vec<TmuxSession>> {
    let output = match command().args(["list-panes", "-a", "-F", PANES]).output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        o => o.context("Failed to list tmux panes")?,
    };
    let why = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && !says_no_server(&why) {
        anyhow::bail!("tmux list-panes failed: {}", why.trim());
    }
    Ok(parse_sessions(&String::from_utf8_lossy(&output.stdout)))
}

/// What tmux prints when nothing listens on its socket, when there is no socket, and when its
/// server has no session (`exit-empty off`).
fn says_no_server(stderr: &str) -> bool {
    [
        "no server running",
        "(No such file or directory)",
        "no current target",
    ]
    .iter()
    .any(|s| stderr.contains(s))
}

/// Group a `list-panes -a` listing, which tmux prints session by session and window by
/// window, keeping its order. The directory is the last field because it is the one that
/// can hold a tab: tmux takes none in a session or window name.
///
/// A session with `:` in its name is listed without its windows. No target names them:
/// `=a:1` is window 1 of session `a`, and an action on it would hit that one.
fn parse_sessions(listing: &str) -> Vec<TmuxSession> {
    let mut sessions: Vec<TmuxSession> = Vec::new();
    for line in listing.lines() {
        let parts: Vec<&str> = line.splitn(7, '\t').collect();
        let [session, window, window_name, index, id, pid, cwd] = parts[..] else {
            continue;
        };
        // hive's own sessions (`config::is_hidden_session`: the autostarted web server,
        // the attach windows, a view session another machine made) are infrastructure,
        // never a work target, so they are hidden from every session listing.
        if session.is_empty() || is_hidden_session(session) {
            continue;
        }
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if sessions.last().is_none_or(|s| s.name != session) {
            sessions.push(TmuxSession {
                name: session.to_string(),
                windows: Vec::new(),
            });
        }
        let Some(current) = sessions.last_mut().filter(|_| !session.contains(':')) else {
            continue;
        };
        if current.windows.last().is_none_or(|w| w.index != window) {
            current.windows.push(TmuxWindow {
                index: window.to_string(),
                name: window_name.to_string(),
                panes: Vec::new(),
            });
        }
        if let Some(w) = current.windows.last_mut() {
            w.panes.push(TmuxPane {
                index: index.to_string(),
                id: id.to_string(),
                pid,
                cwd: cwd.to_string(),
            });
        }
    }
    sessions
}

/// Switch to a tmux session
pub fn switch_to_session(session_name: &str) {
    // Focus is logged by the tmux `client-session-changed` hook, which fires for this
    // `switch-client` and for native switches (`prefix s`, click, `switch-client` elsewhere)
    // alike — so no explicit focus log here.
    let _ = command()
        .args(["switch-client", "-t", &exact(session_name)])
        .output();
}

/// Select a window within a session (does not switch the attached client).
pub fn select_window(session: &str, window_index: &str) {
    let target = exact_window(session, window_index);
    let _ = command().args(["select-window", "-t", &target]).output();
}

/// Where a pane is right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanePlace {
    pub session: String,
    pub window_index: String,
    pub window_id: String,
}

/// Every pane by its id, also those of hive's attach windows. Sessions in a group list the same
/// panes each: the views that other machines open of a session here
/// ([`crate::common::remote`]) are left out, so a pane is in the session it belongs to.
pub fn pane_places() -> std::collections::HashMap<String, PanePlace> {
    let out = command()
        .args([
            "list-panes",
            "-a",
            "-F",
            "#{pane_id}\t#{window_id}\t#{window_index}\t#{session_name}",
        ])
        .output();
    out.map(|o| parse_places(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

fn parse_places(listing: &str) -> std::collections::HashMap<String, PanePlace> {
    let place = |line: &str| {
        let mut f = line.splitn(4, '\t').map(str::to_string);
        let pane = f.next()?;
        let (window_id, window_index, session) = (f.next()?, f.next()?, f.next()?);
        let place = PanePlace {
            session,
            window_index,
            window_id,
        };
        Some((pane, place))
    };
    listing
        .lines()
        .filter_map(place)
        .filter(|(_, p)| {
            !p.session
                .starts_with(crate::common::config::VIEW_SESSION_PREFIX)
        })
        .collect()
}

/// Move the client to `target`: a session ([`exact`]), a window by its id
/// (`exact_window(session, "@34")`) or a pane by its id.
pub fn switch_to(target: &str) {
    let _ = command().args(["switch-client", "-t", target]).output();
}

/// Get list of currently running tmux session names
pub fn get_current_tmux_session_names() -> Vec<String> {
    command()
        .args(["list-sessions", "-F", "#{session_name}"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .filter(|l| !l.is_empty() && !is_hidden_session(l))
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Every tmux window across all sessions, keyed by session name → list of
/// `(window_index, window_name)`. One `list-windows -a` call. Session and window
/// names may contain spaces (emoji names), so fields are tab-separated.
pub fn get_all_windows() -> std::collections::HashMap<String, Vec<(String, String)>> {
    let mut map: std::collections::HashMap<String, Vec<(String, String)>> =
        std::collections::HashMap::new();
    let output = command()
        .args([
            "list-windows",
            "-a",
            "-F",
            "#{session_name}\t#{window_index}\t#{window_name}",
        ])
        .output();
    if let Ok(o) = output {
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let mut parts = line.splitn(3, '\t');
            if let (Some(session), Some(idx)) = (parts.next(), parts.next()) {
                // Hide hive's own sessions (see `config::is_hidden_session`).
                if is_hidden_session(session) {
                    continue;
                }
                let name = parts.next().unwrap_or("");
                map.entry(session.to_string())
                    .or_default()
                    .push((idx.to_string(), name.to_string()));
            }
        }
    }
    map
}

/// Get the current active tmux session name
pub fn get_current_tmux_session() -> Option<String> {
    command()
        .args(["display-message", "-p", "#{session_name}"])
        .output()
        .ok()
        .and_then(|o| {
            let name = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        })
}

/// The id of the current pane, for a command run by hand. A key binding passes its own.
pub fn get_current_tmux_pane() -> Option<String> {
    let out = command()
        .args(["display-message", "-p", "#{pane_id}"])
        .output()
        .ok()?;
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!id.is_empty()).then_some(id)
}

/// Get the current active tmux pane's working directory. Read from tmux rather
/// than `current_dir()` because the caller may be a popup, whose own cwd says
/// nothing about the window the user pressed the key from.
pub fn get_current_tmux_pane_path() -> Option<String> {
    command()
        .args(["display-message", "-p", "#{pane_current_path}"])
        .output()
        .ok()
        .and_then(|o| {
            let path = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if path.is_empty() {
                None
            } else {
                Some(path)
            }
        })
}

/// Get the current active tmux window index (matches `WindowView.window_index`).
pub fn get_current_tmux_window() -> Option<String> {
    command()
        .args(["display-message", "-p", "#{window_index}"])
        .output()
        .ok()
        .and_then(|o| {
            let idx = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if idx.is_empty() {
                None
            } else {
                Some(idx)
            }
        })
}

/// Resolve a format string against a specific pane (e.g. the pane that triggered
/// a key binding, passed in as `#{pane_id}`). The unscoped `display-message`
/// helpers above are unreliable from a `run-shell` child — the child has no
/// `TMUX_PANE`, so tmux falls back to a server-global "current" that may not be
/// the pane the user is actually on. Pass the pane explicitly to avoid that.
pub fn display_message_for_pane(pane_id: &str, format: &str) -> Option<String> {
    command()
        .args(["display-message", "-t", pane_id, "-p", format])
        .output()
        .ok()
        .and_then(|o| {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        })
}

/// One attached tmux client.
///
/// `session`/`window_index` are where that client is looking *right now* — the
/// "you are here" the sidebar marks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub tty: String,
    pub session: String,
    pub window_index: String,
    pub activity: i64,
    pub control: bool,
    /// The active pane of that window.
    pub pane_id: String,
}

/// Parse `list-clients` output. Split out from the command for unit testing.
pub(crate) fn parse_clients(output: &str) -> Vec<ClientInfo> {
    output
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|line| {
            let mut f = line.split('\t');
            let tty = f.next()?.trim().to_string();
            let session = f.next()?.trim().to_string();
            let window_index = f.next()?.trim().to_string();
            let activity = f.next().unwrap_or("0").trim().parse().unwrap_or(0);
            let control = f.next().unwrap_or("0").trim() == "1";
            let pane_id = f.next().unwrap_or_default().trim().to_string();
            if tty.is_empty() {
                return None;
            }
            Some(ClientInfo {
                tty,
                session,
                window_index,
                activity,
                control,
                pane_id,
            })
        })
        .collect()
}

/// A prompt longer than this goes through a file ([`prompt_arg`]) instead of being typed.
const INLINE_PROMPT_MAX: usize = 256;

/// The longest command hive will knowingly type. Typed input is cut at about 1,024
/// bytes; past this margin a command is refused or rerouted rather than sent to be cut.
pub const TYPED_COMMAND_MAX: usize = 900;

/// Where prompts that are read back by a typed command are parked:
/// `~/.hive/cache/prompts/`.
pub fn prompt_dir() -> Option<std::path::PathBuf> {
    crate::common::persistence::cache_dir().map(|d| d.join("prompts"))
}

/// The shell word that reads a prompt back from `path`: `"$(/bin/cat '<path>')"`.
/// Double quotes keep the file's text one argument, and the shell does not re-expand
/// what a substitution produced — so the text needs no quoting of its own. `/bin/cat`
/// by path: the word is typed into an interactive shell, where a bare `cat` may be an
/// alias (`bat`) that decorates its output. Command substitution drops trailing
/// newlines; harmless for a prompt, but the round-trip is not byte-exact.
pub fn cat_arg(path: &std::path::Path) -> String {
    format!("\"$(/bin/cat {})\"", sh_quote(&path.to_string_lossy()))
}

/// Write `prompt` to `path` — private to the user (dir 0700, file 0600), since a
/// directive can carry anything — after sweeping prompt files older than a day from
/// beside it. Each is read once, when the typed command runs; nothing can remove it
/// at that moment, so the next write does.
pub fn write_prompt_file(path: &std::path::Path, prompt: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    sweep_prompt_files(dir, std::time::Duration::from_secs(86_400));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(prompt.as_bytes())
}

/// Remove files in `dir` not modified for `max_age`.
fn sweep_prompt_files(dir: &std::path::Path, max_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > max_age);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// A prompt as ONE shell word for a command that will be typed by `send-keys`.
///
/// Typed input is cut at about 1,024 bytes: keys sent to a window whose shell is not
/// reading yet sit in the tty's canonical-mode buffer (macOS `MAX_CANON`). Measured in an
/// isolated tmux server: a 3,000-byte quoted argument typed into a fresh window never
/// ran, while `"$(cat file)"` delivered all 3,000 bytes. So a short single-line prompt
/// is quoted inline; a long or multi-line one is parked in a file the command reads back.
/// So is one with a control character: quoted or not, a typed tab is the shell's completion.
/// If the file can't be written the prompt is typed after all (the old behaviour), and
/// the reason goes to the debug log.
///
/// This keeps the text from the shell, not from claude's own argument parser: see
/// `conversations::claude_with`. (`hive wt new --prompt` does not go through that yet.)
pub fn prompt_arg(prompt: &str) -> String {
    prompt_arg_in(prompt_dir().as_deref(), prompt)
}

/// [`prompt_arg`] with the directory given, so the file-backed branch is testable.
fn prompt_arg_in(dir: Option<&std::path::Path>, prompt: &str) -> String {
    if prompt.len() <= INLINE_PROMPT_MAX && !prompt.contains(char::is_control) {
        return sh_quote(prompt);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let Some(path) = dir.map(|d| d.join(format!("{}-{nanos}.txt", std::process::id()))) else {
        crate::common::debug::debug_log("prompt_arg: no cache dir, typing a long prompt inline");
        return sh_quote(prompt);
    };
    match write_prompt_file(&path, prompt) {
        Ok(()) => cat_arg(&path),
        Err(e) => {
            crate::common::debug::debug_log(&format!(
                "prompt_arg: couldn't write {} ({e}), typing a long prompt inline",
                path.display()
            ));
            sh_quote(prompt)
        }
    }
}

/// POSIX single-quote a string so it survives being typed onto a shell command line
/// (via `send-keys`, or as a session's startup command): wrap in `'…'` and rewrite
/// each embedded `'` as `'\''`. Todos and prompts are free text — `$(…)`, backticks
/// and quotes included — so anything interpolated into a command goes through this.
pub fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Every attached tmux client, with the window each one is currently on.
///
/// **This is the only honest source for a client's position.** `display-message
/// -c <tty>` does *not* scope format evaluation to that client — `-c` only picks
/// where the message is shown, so `#{session_name}` there resolves against the
/// CALLER's `$TMUX` (or the server's guess) and silently reports the wrong
/// window. `list-clients` evaluates each format in its own client's context.
pub fn list_clients() -> Vec<ClientInfo> {
    list_clients_checked().unwrap_or_default()
}

/// [`list_clients`] for what acts on nobody looking: a list that failed is not an empty one.
pub fn list_clients_checked() -> Result<Vec<ClientInfo>> {
    let out = command()
        .args([
            "list-clients",
            "-F",
            "#{client_tty}\t#{client_session}\t#{window_index}\t#{client_activity}\t#{client_control_mode}\t#{pane_id}",
        ])
        .output()
        .context("tmux can't be asked who is looking")?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("tmux list-clients failed: {}", why.trim());
    }
    Ok(parse_clients(&String::from_utf8_lossy(&out.stdout)))
}

/// The client a remote surface (sidebar, web dashboard) should drive.
///
/// Control-mode clients are tools, never people, so they are never a switch
/// target; among the rest the most recently active one wins, which is the right
/// answer both for the single-client case and after `hive spread`.
pub fn pick_client(clients: &[ClientInfo]) -> Option<&ClientInfo> {
    clients
        .iter()
        .filter(|c| !c.control)
        .max_by_key(|c| c.activity)
}

/// Move one specific client to a session + window.
///
/// Needed because a bare `switch-client` acts on "the current client", which is
/// derived from the caller's `$TMUX` — and the web server runs inside the
/// detached `__hive_web` session, where that resolves to nothing.
/// `window_index: None` switches to the session's current window.
pub fn switch_client_to(client_tty: &str, session: &str, window_index: Option<&str>) -> bool {
    let target = match window_index {
        Some(w) => exact_window(session, w),
        None => exact(session),
    };
    command()
        .args(["switch-client", "-c", client_tty, "-t", &target])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Move one specific client to a pane, by its id: its session, window and pane become the
/// ones the client shows, whichever are current by now.
pub fn switch_client_to_pane(client_tty: &str, pane: &str) -> bool {
    command()
        .args(["switch-client", "-c", client_tty, "-t", pane])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// tmux expands `#(…)`, which runs a command, and `%` as a time: both doubled are text.
pub fn as_tmux_text(msg: &str) -> String {
    msg.replace('#', "##").replace('%', "%%").replace('\n', " ")
}

/// Show `msg` for a few seconds on the status line of the client at `client_tty`.
pub fn tell_client(client_tty: &str, msg: &str) {
    let _ = command()
        .args(["display-message", "-c", client_tty, "-d", "5000"])
        .arg(as_tmux_text(msg))
        .output();
}

/// Get session names attached to tmux clients other than the caller's.
pub fn get_other_client_sessions() -> HashSet<String> {
    let my_tty = command()
        .args(["display-message", "-p", "#{client_tty}"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();

    let clients_output = command()
        .args(["list-clients", "-F", "#{client_tty} #{client_session}"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();

    let mut other_sessions = HashSet::new();
    for line in clients_output.lines() {
        if let Some((tty, session)) = line.split_once(' ') {
            if !my_tty.is_empty() && tty != my_tty {
                other_sessions.insert(session.to_string());
            }
        }
    }
    other_sessions
}

/// Make this process's environment (inherited by every child) one tmux works
/// in: tmux's directory on PATH, and a UTF-8 locale.
///
/// A terminal launching hive directly — Ghostty's `initial-command`, a new
/// split's command — hands it the bare launchd PATH (`/usr/bin:/bin:…`, no
/// Homebrew). [`command`] looks in the usual places too, but what hive starts by name
/// (`git`, `claude`) and a tmux server started from here only have this PATH.
///
/// The locale matters just as much: with no UTF-8 in `LC_ALL` / `LC_CTYPE` /
/// `LANG`, tmux prints every non-ASCII character as `_` — `⛅ AWS Hub` comes
/// back `__ AWS Hub` — so no session name matches anything hive knows.
///
/// hive's own directory goes on PATH too. A tmux server started from here
/// (`hive start` with no server running) inherits this environment as its global
/// one, and every `run-shell "hive …"` binding in `~/.tmux.conf` resolves `hive`
/// against it: without `~/.local/bin`, `C-n` failed with `returned 127`.
pub fn ensure_tmux_env() {
    let utf8 = ["LC_ALL", "LC_CTYPE", "LANG"].iter().any(|k| {
        std::env::var(k).is_ok_and(|v| {
            let v = v.to_ascii_uppercase();
            v.contains("UTF-8") || v.contains("UTF8")
        })
    });
    if !utf8 {
        std::env::set_var("LC_CTYPE", "UTF-8");
    }
    let tmux = std::path::PathBuf::from(resolve_tmux_path());
    let hive = std::env::current_exe().ok();
    let path = std::env::var("PATH").unwrap_or_default();
    let mut dirs: Vec<String> = Vec::new();
    for bin in std::iter::once(&tmux).chain(hive.as_ref()) {
        let Some(dir) = bin.parent().filter(|d| !d.as_os_str().is_empty()) else {
            continue;
        };
        let dir = dir.display().to_string();
        let on_path = path.split(':').any(|p| p == dir);
        if !on_path && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    if dirs.is_empty() {
        return;
    }
    if !path.is_empty() {
        dirs.push(path);
    }
    std::env::set_var("PATH", dirs.join(":"));
}

/// Resolve the absolute path to tmux by searching PATH, then the usual places.
/// Needed for exec() and terminal split panes which may have minimal PATH, and by
/// [`command`].
pub fn resolve_tmux_path() -> String {
    if let Some(path) = crate::common::process::find_on_path("tmux") {
        return path.to_string_lossy().into_owned();
    }
    for p in [
        "/opt/homebrew/bin/tmux",
        "/usr/local/bin/tmux",
        "/usr/bin/tmux",
    ] {
        if std::path::Path::new(p).exists() {
            return p.to_string();
        }
    }
    "tmux".to_string()
}

/// Rearrange panes in every tmux session's windows for spread/collapse.
///
/// `mode` is either "spread" or "collapse":
/// - **spread**: stack panes vertically (top-bottom), pane 0 gets 70% height
/// - **collapse**: arrange panes horizontally (side-by-side), pane 0 gets 70% width
///
/// Only handles windows with 2 or 3 panes. Windows with 1 or 4+ panes are left untouched.
/// For 3 panes: pane 0 is the main pane (70%), panes 1-2 split the remaining 30%.
pub fn set_all_sessions_layout(mode: &str) {
    let sessions = get_current_tmux_session_names();

    for session in &sessions {
        if let Ok(output) = command()
            .args([
                "list-windows",
                "-t",
                &exact(session),
                "-F",
                "#{window_index}:#{window_panes}",
            ])
            .output()
        {
            let window_list = String::from_utf8_lossy(&output.stdout);
            for line in window_list.lines() {
                if let Some((idx, count_str)) = line.split_once(':') {
                    let pane_count: usize = count_str.parse().unwrap_or(0);
                    let target = exact_window(session, idx);
                    match pane_count {
                        2 => layout_2_panes(&target, mode),
                        3 => layout_3_panes(&target, mode),
                        _ => {} // 0-1 or 4+: leave untouched
                    }
                }
            }
        }
    }
}

/// 2 panes: main pane (70%) + secondary pane (30%).
/// spread: top/bottom, collapse: left/right.
fn layout_2_panes(target: &str, mode: &str) {
    let (layout, flag) = if mode == "spread" {
        ("even-vertical", "-y")
    } else {
        ("even-horizontal", "-x")
    };
    let _ = command()
        .args(["select-layout", "-t", target, layout])
        .output();
    let pane0 = format!("{}.0", target);
    let _ = command()
        .args(["resize-pane", "-t", &pane0, flag, "70%"])
        .output();
}

/// 3 panes: main pane 0 (70%) + panes 1-2 split in the remaining 30%.
/// spread: pane 0 on top (70% height), panes 1-2 side-by-side below.
/// collapse: pane 0 on left (70% width), panes 1-2 stacked on right.
fn layout_3_panes(target: &str, mode: &str) {
    let layout = if mode == "spread" {
        "main-horizontal"
    } else {
        "main-vertical"
    };
    let _ = command()
        .args(["select-layout", "-t", target, layout])
        .output();
    // main-horizontal/main-vertical use pane 0 as the main pane by default.
    // Resize it to 70%.
    let pane0 = format!("{}.0", target);
    let flag = if mode == "spread" { "-y" } else { "-x" };
    let _ = command()
        .args(["resize-pane", "-t", &pane0, flag, "70%"])
        .output();
}

/// Send literal text to a tmux pane followed by Enter
pub fn send_text_to_pane(session: &str, window: &str, pane: &str, text: &str) {
    // A global pane id ("%12") is a complete, rename-proof tmux target on its own;
    // otherwise address the pane positionally as session:window.paneindex.
    let target = if pane.starts_with('%') {
        pane.to_string()
    } else {
        exact_pane(session, window, pane)
    };
    // Send the text literally (-l flag prevents interpretation of special keys)
    let _ = command()
        .args(["send-keys", "-t", &target, "-l", text])
        .output();
    // Then send Enter
    let _ = command()
        .args(["send-keys", "-t", &target, "Enter"])
        .output();
}

/// Capture the visible text of a pane (`tmux capture-pane -p`). None on failure.
pub fn capture_pane(session: &str, window: &str, pane: &str) -> Option<String> {
    let target = exact_pane(session, window, pane);
    let out = command()
        .args(["capture-pane", "-p", "-t", &target])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Kill a tmux session
pub fn kill_tmux_session(name: &str) -> bool {
    let killed = command()
        .args(["kill-session", "-t", &exact(name)])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if killed {
        // The session is gone for good — drop its windows from the recovery snapshot and
        // log the kill.
        crate::common::activity::remove_windows_for_session(name);
        crate::common::activity::log_session_kill(name);
        crate::common::asleep::forget_session(name);
    }
    killed
}

/// Mirror a Claude pane's title into its tmux window name.
///
/// Claude Code writes the conversation title (set by `/rename` or auto-generated) to the
/// pane title, but tmux's `automatic-rename` keeps naming the *window* after the running
/// process (the version-named `claude` binary), so window lists show useless `2.1.x`.
/// This takes the pane title, strips Claude's leading status glyph, and renames the window
/// to match — turning off `automatic-rename` so the name sticks.
///
/// Called from the hook handler, which runs inside the Claude pane (so `pane` is its
/// `$TMUX_PANE`). Event-driven: every hook fire keeps the window name current, no polling.
/// Cheap when nothing changed — a single `display-message` query and an early return if the
/// cleaned title already equals the current window name.
pub fn sync_window_name_for_pane(pane: &str) {
    // One query: the pane's title plus the window it lives in and that window's current name.
    let output = match command()
        .args([
            "display-message",
            "-p",
            "-t",
            pane,
            "-F",
            "#{pane_title}\t#{window_id}\t#{window_name}",
        ])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return,
    };

    let line = String::from_utf8_lossy(&output.stdout);
    let line = line.trim_end_matches('\n');
    let mut parts = line.splitn(3, '\t');
    let (Some(title), Some(window_id), Some(current_name)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return;
    };

    let clean = clean_claude_title(title);
    // Nothing usable, or already correct — leave tmux alone (no churn from the spinner glyph,
    // which animates every frame but cleans to the same stable text).
    if clean == current_name {
        return;
    }
    let Some(name) = window_name_arg(&clean) else {
        return;
    };

    // Take ownership of the window name so tmux's automatic-rename doesn't revert it.
    let _ = command()
        .args([
            "set-window-option",
            "-t",
            window_id,
            "automatic-rename",
            "off",
        ])
        .output();
    let _ = command()
        .args(["rename-window", "-t", window_id, "--", &name])
        .output();
}

/// Longest window name we'll set, in characters (keeps the tmux status line tidy).
const WINDOW_NAME_MAX: usize = 60;

/// A conversation's title as the name of its window: the argument of `new-window -n`,
/// `new-session -n` or `rename-window`. `None` when there is nothing to name it with.
///
/// tmux reads that argument as a format (`#S` becomes the session's name), so `#` is
/// doubled, except before a `[`: tmux keeps `#[` for styles and leaves every `#` there as
/// written. A window named this way keeps the name: tmux turns `automatic-rename` off.
pub fn window_name_arg(title: &str) -> Option<String> {
    let name = cap_window_name(title);
    let mut arg = String::with_capacity(name.len());
    let mut rest = name.as_str();
    while let Some(at) = rest.find('#') {
        let (before, from) = rest.split_at(at);
        let after = from.trim_start_matches('#');
        let run = &from[..from.len() - after.len()];
        arg.push_str(before);
        arg.push_str(run);
        if !after.starts_with('[') {
            arg.push_str(run);
        }
        rest = after;
    }
    arg.push_str(rest);
    (!arg.is_empty()).then_some(arg)
}

/// `title` within [`WINDOW_NAME_MAX`], with no space left at the cut: the hook compares
/// this with the name the window has, and a difference would rename it on every event.
fn cap_window_name(title: &str) -> String {
    let cut: String = title.trim().chars().take(WINDOW_NAME_MAX).collect();
    cut.trim_end().to_string()
}

/// Whether tmux made up this window name from the program in it (`automatic-rename`): the
/// shell, `claude`, or the version number Claude's binary is called by (`2.1.319`). Such a
/// name says nothing about the conversation, so it is not one to give back to a window.
pub fn is_automatic_window_name(name: &str) -> bool {
    matches!(name, "claude" | "zsh" | "bash" | "sh" | "fish")
        || (name.contains('.') && name.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// Strip Claude's leading status glyph from a pane title and cap its length, producing a
/// clean tmux window name. Returns empty when there's nothing usable.
///
/// Claude prefixes the title with a status glyph (`✳`, `✻`, or an animating braille spinner
/// frame like `⠂`) followed by a space. The glyph is only stripped when the first character
/// isn't part of a normal word, so a plainly-titled pane is left intact.
pub fn clean_claude_title(title: &str) -> String {
    let trimmed = title.trim();
    let first = match trimmed.chars().next() {
        Some(c) => c,
        None => return String::new(),
    };

    let stripped = if first.is_alphanumeric() {
        trimmed
    } else {
        // Drop the leading glyph token (up to the first whitespace) and the spaces after it.
        // A lone glyph with nothing after it cleans to empty (so we skip the rename).
        trimmed
            .split_once(char::is_whitespace)
            .map(|(_, rest)| rest.trim_start())
            .unwrap_or("")
    };

    cap_window_name(stripped)
}

#[cfg(test)]
mod tests {
    use super::{
        cat_arg, clean_claude_title, exact, exact_active_pane, exact_pane, exact_window,
        is_automatic_window_name, parse_clients, parse_places, parse_sessions, pick_client,
        private_socket, prompt_arg_in, sh_quote, window_name_arg, write_prompt_file,
        INLINE_PROMPT_MAX,
    };

    #[test]
    fn a_pane_is_in_its_own_session_and_not_in_a_view_of_it() {
        let listing = "%1\t@1\t0\tWork [x] a b\n%9\t@9\t3\t__hive_remote\n\
                       %1\t@1\t0\t__hive_view_0_77\nnonsense\n";
        let places = parse_places(listing);
        let place = |p: &str| (places[p].session.as_str(), places[p].window_id.as_str());
        assert_eq!(place("%1"), ("Work [x] a b", "@1"));
        assert_eq!(place("%9"), ("__hive_remote", "@9"));
        assert_eq!(places.len(), 2);
    }

    #[test]
    fn a_private_server_is_named_by_its_socket_also_once_it_is_gone() {
        use std::os::unix::fs::PermissionsExt;
        let os = |s: &'static str| Some(std::ffi::OsStr::new(s));
        let root = std::env::temp_dir().join(format!("hive-socket-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let of = |tmux| private_socket(tmux, Some(root.as_os_str()));

        // The directory of a first start is made, for its owner only.
        let socket = of(None).unwrap();
        let dir = socket.parent().unwrap();
        assert!(socket.starts_with(root.canonicalize().unwrap()) && socket.ends_with("default"));
        let mode = |m| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(m)).unwrap();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        for names_none in ["", ",1,0"] {
            let got = of(os(names_none));
            assert_eq!(got.as_ref(), Some(&socket), "TMUX={names_none:?}");
        }
        // One that others can enter is tmux's to refuse.
        mode(0o707);
        assert_eq!(of(None), None);
        mode(0o700);
        // tmux's own choice stands: `$TMUX` names a socket, or no directory is given.
        assert_eq!(of(os("/s,1,0")), None);
        assert_eq!(private_socket(None, None), None);
        assert_eq!(private_socket(None, os("")), None);

        std::fs::remove_dir_all(&root).unwrap();
        let gone = of(None).unwrap();
        assert!(gone.starts_with(&root) && gone.ends_with("default"));
        assert!(!root.exists());
    }

    #[test]
    fn unit_tests_reach_no_server() {
        let c = super::command();
        let args: Vec<_> = c.get_args().collect();
        assert_eq!(args, ["-S", "/nonexistent/hive-unit-tests"]);
    }

    /// A tmux started any other way than through [`super::command`] can fall back to the
    /// user's server.
    #[test]
    fn nothing_in_src_starts_tmux_by_its_name() {
        fn scan(dir: &std::path::Path, found: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    scan(&p, found);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let text = std::fs::read_to_string(&p).unwrap();
                    let bare = |l: &str| {
                        l.contains(concat!("Command::new(\"", "tmux\")"))
                            || l.contains(concat!("process::command(\"", "tmux\")"))
                    };
                    let lines = text.lines().enumerate().filter(|(_, l)| bare(l));
                    found.extend(lines.map(|(i, _)| format!("{}:{}", p.display(), i + 1)));
                }
            }
        }
        let mut found = Vec::new();
        scan(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut found,
        );
        assert!(found.is_empty(), "use tmux::command(): {found:?}");
    }

    #[test]
    fn one_listing_gives_every_session_window_and_pane_in_order() {
        let got = parse_sessions(
            "📊 Avateen\t1\tmain: a\t0\t%1\t10\t/a b\n\
             📊 Avateen\t1\tmain: a\t1\t%2\t11\t/a\n\
             📊 Avateen\t3\tlogs\t0\t%3\t12\t/c\n\
             __hive_web\t0\thive\t0\t%4\t13\t/\n\
             📊 Avateen Hub\t1\tmain\t0\t%5\t14\t/d\n",
        );
        let shape: Vec<(&str, Vec<(&str, usize)>)> = got
            .iter()
            .map(|s| {
                let w = s.windows.iter().map(|w| (w.index.as_str(), w.panes.len()));
                (s.name.as_str(), w.collect())
            })
            .collect();
        assert_eq!(
            shape,
            [
                ("📊 Avateen", vec![("1", 2), ("3", 1)]),
                ("📊 Avateen Hub", vec![("1", 1)])
            ]
        );
        assert_eq!(got[0].windows[0].name, "main: a");
        assert_eq!(got[0].windows[0].panes[0].cwd, "/a b");
        assert!(parse_sessions("").is_empty());
    }

    #[test]
    fn a_listing_keeps_odd_names_and_directories_and_drops_a_broken_line() {
        // A linked window is listed under both sessions; a directory may hold a tab.
        let got = parse_sessions(
            "🌿 [hive] fix/a b\t0\t\t0\t%1\t10\t/a\tb\n\
             not a pane line\n\
             🌿 [hive] fix/a b\t1\tw\t0\t%2\tnot-a-pid\t/c\n\
             grouped\t0\t\t0\t%1\t10\t/a\tb\n",
        );
        let names: Vec<&str> = got.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["🌿 [hive] fix/a b", "grouped"]);
        for s in &got {
            assert_eq!(s.windows.len(), 1);
            assert_eq!(s.windows[0].name, "");
            let p = &s.windows[0].panes[0];
            assert_eq!(
                (p.index.as_str(), p.id.as_str(), p.pid, p.cwd.as_str()),
                ("0", "%1", 10, "/a\tb")
            );
        }
    }

    #[test]
    fn a_session_no_target_can_name_is_listed_without_windows() {
        let got = parse_sessions("a:1\t0\tw\t0\t%1\t10\t/a\nb\t0\tw\t0\t%2\t11\t/b\n");
        let shape: Vec<(&str, usize)> = got
            .iter()
            .map(|s| (s.name.as_str(), s.windows.len()))
            .collect();
        assert_eq!(shape, [("a:1", 0), ("b", 1)]);
    }

    #[test]
    fn parse_clients_reads_tab_separated_fields() {
        let out = "/dev/ttys000\t📁 00-main\t2\t1789908696\t0\t%7\n";
        let c = parse_clients(out);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].pane_id, "%7");
        assert_eq!(parse_clients("/dev/ttys1\ta\t1\t5\t0\n")[0].pane_id, "");
        assert_eq!(c[0].tty, "/dev/ttys000");
        assert_eq!(c[0].session, "📁 00-main");
        assert_eq!(c[0].window_index, "2");
        assert_eq!(c[0].activity, 1789908696);
        assert!(!c[0].control);
    }

    // A session name can contain spaces and `[project]` tags, so the fields are
    // tab-separated and must not be split on whitespace.
    #[test]
    fn parse_clients_keeps_spaces_in_session_names() {
        let c = parse_clients("/dev/ttys1\t📊 [avateen] live-avatar\t3\t5\t0\n");
        assert_eq!(c[0].session, "📊 [avateen] live-avatar");
        assert_eq!(c[0].window_index, "3");
    }

    #[test]
    fn parse_clients_skips_blank_and_malformed_lines() {
        let c = parse_clients("\n\t\t\t\t\ngarbage\n/dev/ttys2\ts\t1\t9\t1\n");
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].tty, "/dev/ttys2");
        assert!(c[0].control);
    }

    // A control-mode client is a tool (our own `tmux -C`, an editor integration),
    // never a person — switching it would move nobody's screen.
    #[test]
    fn pick_client_never_picks_a_control_client() {
        let c = parse_clients("/dev/ttys1\ta\t1\t900\t1\n/dev/ttys2\tb\t1\t100\t0\n");
        assert_eq!(pick_client(&c).unwrap().tty, "/dev/ttys2");
    }

    #[test]
    fn pick_client_prefers_most_recently_active() {
        let c = parse_clients("/dev/ttys1\ta\t1\t100\t0\n/dev/ttys2\tb\t1\t900\t0\n");
        assert_eq!(pick_client(&c).unwrap().tty, "/dev/ttys2");
    }

    #[test]
    fn sh_quote_survives_the_shell() {
        assert_eq!(sh_quote("task: fix scrolling"), "'task: fix scrolling'");
        // An apostrophe is broken out and backslash-escaped so the shell rejoins it.
        assert_eq!(sh_quote("it's a $test"), "'it'\\''s a $test'");
        assert_eq!(sh_quote(""), "''");
        // What a shell actually makes of it: `$(…)` and backticks stay literal.
        let nasty = "it's `id` and $(whoami) \"quoted\"";
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s {}", sh_quote(nasty))])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), nasty);
    }

    #[test]
    fn pick_client_is_none_when_only_control_clients_or_empty() {
        assert!(pick_client(&parse_clients("/dev/ttys1\ta\t1\t1\t1\n")).is_none());
        assert!(pick_client(&[]).is_none());
    }

    // tmux resolves a bare `-t` target by exact match, THEN fnmatch, THEN prefix — so
    // "📊 Avateen" silently resolves to a running "📊 Avateen Hub". Every session-name
    // target carries the `=` that forces a literal exact match.
    #[test]
    fn exact_prefixes_session_name() {
        assert_eq!(exact("📊 Avateen"), "=📊 Avateen");
    }

    #[test]
    fn exact_window_and_pane_targets() {
        assert_eq!(exact_window("📊 Avateen", "2"), "=📊 Avateen:2");
        assert_eq!(exact_pane("📊 Avateen", "2", "0"), "=📊 Avateen:2.0");
    }

    // send-keys takes a PANE target, and `=name` is not one — tmux answers "can't find
    // pane: =name" and the command is never typed, which left every resume / thaw /
    // new-conversation / startup-command window sitting at a bare shell. The trailing
    // `:` makes it the current window's active pane while keeping `=` exactness.
    #[test]
    fn exact_active_pane_is_a_pane_target() {
        assert_eq!(exact_active_pane("📊 Avateen"), "=📊 Avateen:");
        assert!(exact_active_pane("🐝 hive").starts_with('='));
        assert!(
            exact_active_pane("🐝 hive").ends_with(':'),
            "without the trailing colon this is a session target, which send-keys rejects"
        );
        assert_ne!(exact_active_pane("🐝 hive"), exact("🐝 hive"));
    }

    // Worktree session names embed `[project]`, which is an fnmatch character class in a
    // bare target. `=` makes it literal.
    #[test]
    fn exact_makes_worktree_brackets_literal() {
        assert_eq!(
            exact("🌳 [clear-session] CSD-2527"),
            "=🌳 [clear-session] CSD-2527"
        );
    }

    // The prefix goes on exactly once, at the front — a name that already looks like a
    // target is still just a name.
    #[test]
    fn exact_does_not_double_prefix_or_reorder() {
        assert!(exact("a").starts_with('='));
        assert_eq!(exact("=a"), "==a");
        assert_eq!(exact(""), "=");
    }

    #[test]
    fn strips_leading_glyph() {
        assert_eq!(clean_claude_title("✳ Session preview"), "Session preview");
        assert_eq!(clean_claude_title("⠂ Rename tmux"), "Rename tmux");
        assert_eq!(
            clean_claude_title("✻ Cycle to next active"),
            "Cycle to next active"
        );
    }

    #[test]
    fn leaves_plain_titles_intact() {
        assert_eq!(
            clean_claude_title("Refactor session handling"),
            "Refactor session handling"
        );
        assert_eq!(clean_claude_title("  padded title  "), "padded title");
    }

    #[test]
    fn empty_or_glyph_only() {
        assert_eq!(clean_claude_title(""), "");
        assert_eq!(clean_claude_title("   "), "");
        // A lone glyph with no following text strips to empty.
        assert_eq!(clean_claude_title("✳ "), "");
    }

    #[test]
    fn a_title_becomes_a_window_name_tmux_will_not_expand() {
        assert_eq!(window_name_arg("Summary").as_deref(), Some("Summary"));
        assert_eq!(
            window_name_arg(" Review #S and #(id) ").as_deref(),
            Some("Review ##S and ##(id)")
        );
        // `#[` is a style: tmux does not halve what stands before the bracket.
        for style in ["Fix #[derive]", "Fix ##[derive]"] {
            assert_eq!(window_name_arg(style).as_deref(), Some(style));
        }
        assert_eq!(window_name_arg("a# b##").as_deref(), Some("a## b####"));
        // The cap counts the characters shown, not the doubled ones.
        let name = window_name_arg(&"#".repeat(100)).unwrap();
        assert_eq!(name.len(), 120);
        assert_eq!(window_name_arg("  "), None);
    }

    /// The mirror compares the cleaned title with the window's name: a space at the cut
    /// that only one of them dropped would rename the window on every hook.
    #[test]
    fn a_title_cut_at_a_space_is_the_name_the_window_gets() {
        let clean = clean_claude_title(&format!("✳ {} tail", "a".repeat(59)));
        assert_eq!(clean, "a".repeat(59));
        assert_eq!(window_name_arg(&clean), Some(clean));
    }

    #[test]
    fn a_name_tmux_made_up_is_told_from_a_title() {
        for made_up in ["claude", "zsh", "2.1.319"] {
            assert!(is_automatic_window_name(made_up), "{made_up}");
        }
        for title in ["Summary", "claude hooks", "v2.1", "2026", ""] {
            assert!(!is_automatic_window_name(title), "{title}");
        }
    }

    #[test]
    fn caps_length() {
        let long = format!("✳ {}", "a".repeat(100));
        assert_eq!(clean_claude_title(&long).chars().count(), 60);
    }
    fn temp_prompt_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("hive-prompt-{tag}-{}", std::process::id()))
    }

    /// What a shell hands a command for `word`, as one argument.
    fn through_sh(word: &str) -> String {
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("printf '<%s>' {word}")])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn a_short_prompt_is_typed_inline_and_a_long_or_multiline_one_is_read_from_a_file() {
        let dir = temp_prompt_dir("arg");
        assert_eq!(prompt_arg_in(Some(&dir), "fix the bug"), "'fix the bug'");
        let edge = "x".repeat(INLINE_PROMPT_MAX);
        assert_eq!(prompt_arg_in(Some(&dir), &edge), sh_quote(&edge));

        let long = "y".repeat(INLINE_PROMPT_MAX + 1);
        let word = prompt_arg_in(Some(&dir), &long);
        assert!(
            word.starts_with("\"$(/bin/cat '") && word.len() < 300,
            "{word}"
        );
        assert_eq!(through_sh(&word), format!("<{long}>"));

        let lines = "one\ntwo";
        let word = prompt_arg_in(Some(&dir), lines);
        assert!(word.starts_with("\"$(/bin/cat '"), "{word}");
        assert_eq!(through_sh(&word), format!("<{lines}>"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_long_prompt_is_typed_after_all_when_there_is_nowhere_to_park_it() {
        let long = "y".repeat(INLINE_PROMPT_MAX + 1);
        assert_eq!(prompt_arg_in(None, &long), sh_quote(&long));
        // A directory that can't be created: its parent is a file.
        let dir = temp_prompt_dir("blocked");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("file"), "").unwrap();
        assert_eq!(
            prompt_arg_in(Some(&dir.join("file").join("prompts")), &long),
            sh_quote(&long)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cat_arg_delivers_the_file_as_one_unexpanded_word() {
        let dir = temp_prompt_dir("cat");
        let path = dir.join("it's here.txt");
        let nasty = "don't run $(echo pwned) or `x`\n\"two\" lines  $HOME";
        write_prompt_file(&path, nasty).unwrap();
        assert_eq!(through_sh(&cat_arg(&path)), format!("<{nasty}>"));
        // Trailing newlines are the one thing a substitution does not give back.
        write_prompt_file(&path, "text\n\n").unwrap();
        assert_eq!(through_sh(&cat_arg(&path)), "<text>");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_files_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_prompt_dir("mode").join("prompts");
        let path = dir.join("p.txt");
        write_prompt_file(&path, "secret").unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir), 0o700);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn the_sweep_removes_day_old_prompts_and_keeps_a_fresh_one() {
        let dir = temp_prompt_dir("sweep");
        let (old, fresh) = (dir.join("old.txt"), dir.join("fresh.txt"));
        write_prompt_file(&old, "old").unwrap();
        write_prompt_file(&fresh, "another fork's, not read yet").unwrap();
        let two_days_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(172_800);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(two_days_ago)
            .unwrap();
        write_prompt_file(&dir.join("new.txt"), "new").unwrap();
        assert!(!old.exists());
        assert!(fresh.exists() && dir.join("new.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_missing_server_counts_as_no_windows() {
        assert!(super::says_no_server(
            "no server running on /tmp/tmux-501/default"
        ));
        let connect = "error connecting to /tmp/tmux-501/default";
        assert!(super::says_no_server(&format!(
            "{connect} (No such file or directory)"
        )));
        assert!(!super::says_no_server(&format!(
            "{connect} (Operation not permitted)"
        )));
        assert!(!super::says_no_server("lost server"));
    }
}
