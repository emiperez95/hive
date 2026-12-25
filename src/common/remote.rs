//! The remote view's attach window: a local tmux window attached to a conversation that
//! runs on another machine.
//!
//! The window runs, in a loop that reconnects ([`window_command`]),
//! `ssh -t <target> "<PATH prefix>; tmux new-session -t '=<session>' -s __hive_view_… \;
//! select-window -t ':<index>'"` — a view session grouped with the real one, see
//! [`attach_script`] — in the hidden session [`REMOTE_SESSION`] (`__hive_remote`), and is named
//! `"<session> @<host>:<index>"`. That one name is how a second open finds the window that is
//! already there, and how a client sitting in it is mapped back to the row it shows
//! ([`attached_target`]).
//!
//! `HIVE_SSH` overrides the ssh program: the tests stand a second `$HOME` in for a second
//! machine with it, without an sshd.
//!
//! Everything that reaches a shell here came from another machine or from a config file:
//! the session name is quoted twice (once for the remote shell, once for the local one), the
//! window index must be digits, and the host must be a configured remote.

use anyhow::{anyhow, bail, Result};

use crate::common::config::{HiveConfig, RemoteConfig, REMOTE_SESSION};
use crate::common::registry::{bare_session_name, remote_session_name, Conversation};
use crate::common::tmux::{exact, sh_quote};

pub fn ssh_program() -> String {
    std::env::var("HIVE_SSH").unwrap_or_else(|_| "ssh".to_string())
}

pub fn find_remote(name: &str) -> Result<RemoteConfig> {
    HiveConfig::load()
        .remote(name)
        .cloned()
        .ok_or_else(|| anyhow!("no remote named '{name}' (see `hive remote list`)"))
}

/// Where a macOS remote keeps the tools hive needs. A command sent over ssh runs in a
/// non-login, non-interactive shell whose PATH lacks Homebrew (`tmux`) and `~/.local/bin`
/// (`hive`, `claude`): `ssh -t host tmux attach` answers "command not found" on a machine
/// where `tmux` works at its own prompt. `$PATH` and `$HOME` are expanded by the REMOTE
/// shell, so the string must reach it unexpanded.
pub const REMOTE_PATH: &str =
    "PATH=/opt/homebrew/bin:/usr/local/bin:$HOME/.local/bin:$HOME/.cargo/bin:$PATH";

/// The local window's name for a remote conversation's window: `🛰 Argus @mini:2` — the
/// session as every listing names it, plus the window's index there (unique and stable,
/// which its name is not).
pub fn attach_window_name(listed_session: &str, window_index: &str) -> String {
    format!("{listed_session}:{window_index}")
}

/// The inverse of [`attach_window_name`]: `"🛰 Argus @mini:2"` → (`"🛰 Argus @mini"`, `"2"`).
/// `None` for a window that is not an attach window.
pub fn attached_target(window_name: &str) -> Option<(String, String)> {
    let (session, index) = window_name.rsplit_once(':')?;
    (session.contains(" @") && is_index(index)).then(|| (session.to_string(), index.to_string()))
}

fn is_index(s: &str) -> bool {
    !s.is_empty() && s.len() <= 6 && s.chars().all(|c| c.is_ascii_digit())
}

/// The attach windows open on this machine: (local window index, listed session name,
/// remote window index). No network — it is what `__hive_remote` holds right now.
pub fn attach_windows() -> Vec<(String, String, String)> {
    let out = crate::common::tmux::command()
        .args([
            "list-windows",
            "-t",
            &exact(REMOTE_SESSION),
            "-F",
            "#{window_index}\t#{window_name}",
        ])
        .output();
    let Ok(out) = out else { return Vec::new() };
    parse_attach_windows(&String::from_utf8_lossy(&out.stdout))
}

fn parse_attach_windows(listing: &str) -> Vec<(String, String, String)> {
    listing
        .lines()
        .filter_map(|l| {
            let (idx, name) = l.split_once('\t')?;
            let (session, remote_idx) = attached_target(name)?;
            Some((idx.to_string(), session, remote_idx))
        })
        .collect()
}

/// Where a tmux client really is, for everything that marks "you are here": a client in an
/// attach window is ON that remote conversation, so it is reported as the row the lists
/// draw (`"<session> @<host>"`, the window's index there), not as the hidden session that
/// holds the ssh window. Any other position is returned as it is.
pub fn shown_position(
    session: &str,
    window_index: &str,
    attach_windows: &[(String, String, String)],
) -> (String, String) {
    if session == REMOTE_SESSION {
        if let Some((_, listed, remote_idx)) = attach_windows
            .iter()
            .find(|(idx, _, _)| idx == window_index)
        {
            return (listed.clone(), remote_idx.clone());
        }
    }
    (session.to_string(), window_index.to_string())
}

/// The tmux default for `set-clipboard`: tmux sets the terminal's clipboard for its own
/// copies but drops a clipboard escape written by a program inside a pane.
const CLIPBOARD_DEFAULT: &str = "external";

/// Whether hive should switch `set-clipboard` to `on`. Only from the default: an explicit
/// `off` is someone's decision and stays.
fn should_allow_clipboard(current: &str) -> bool {
    current.trim() == CLIPBOARD_DEFAULT
}

/// Let text copied in a remote conversation reach this machine's clipboard.
///
/// The copy runs on the remote: Claude there writes its own tmux's buffer, that tmux sends
/// the terminal clipboard escape (OSC 52) to its client, and its client is the ssh pane in
/// THIS tmux. With the default `external` this tmux drops it, and the text stays on the
/// other machine's clipboard. `get-clipboard off` (tmux ≥ 3.6, ignored where unknown) keeps
/// it one way: a program in a pane may set the clipboard, never read it.
fn allow_remote_clipboard() {
    let tmux = |args: &[&str]| crate::common::tmux::command().args(args).output();
    let current = tmux(&["show", "-sv", "set-clipboard"])
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    if should_allow_clipboard(&current) {
        let _ = tmux(&["set", "-s", "get-clipboard", "off"]);
        let _ = tmux(&["set", "-s", "set-clipboard", "on"]);
    }
}

/// What the REMOTE shell runs: tmux, found via [`REMOTE_PATH`], attached to the exact
/// window (`=`, so a longer session name is never prefix-matched). First it makes the same
/// `set-clipboard` change there as [`allow_remote_clipboard`] makes here — the copy has to
/// cross both servers, and a reboot of the remote resets its half.
fn attach_shell(session: &str, window_index: &str) -> String {
    format!("{REMOTE_PATH}; {}", attach_script(session, window_index))
}

/// Find the tmux binary the RUNNING server was started from, into `$t` (default `tmux`).
///
/// A tmux client must match its server. Homebrew upgraded tmux on the home server under a
/// server that had been up for days: `tmux -V` said 3.8, the server was 3.5a, and every
/// attach — a brand new session included — answered `open terminal failed: not a
/// terminal`, while `list-windows` and `display-message` went on working, so nothing else
/// noticed. The old binary was still in the Cellar. So ask the server for its pid (that
/// much works across versions) and use the executable that process is running, when it is
/// still on disk: `/proc` on Linux, `lsof` on macOS (`ps` only shows the PATH symlink,
/// which now points at the new version).
const FIND_SERVER_TMUX: &str = "t=tmux; p=$(tmux display-message -p '#{pid}' 2>/dev/null); \
     if [ -n \"$p\" ]; then b=$(readlink \"/proc/$p/exe\" 2>/dev/null); \
     [ -n \"$b\" ] || b=$(lsof -a -p \"$p\" -d txt -Fn 2>/dev/null | sed -n 's/^n//p' | head -1); \
     [ -x \"$b\" ] && t=$b; fi";

/// [`attach_shell`] without the PATH prefix (apart so a test can run it against a fake
/// `tmux`: the prefix puts Homebrew's first).
///
/// **Each attach gets its own view of the session**: a new session GROUPED with it
/// (`new-session -t`), which shares its windows and has a current window of its own. A
/// plain `attach-session -t session:window` does not do that: every client attached to one
/// session shows that session's current window, so two conversations of one session opened
/// side by side both showed whichever was selected last.
///
/// The view session is named `__hive_view_<index>_<pid>` (hidden from hive's listings on
/// that machine, see `config::VIEW_SESSION_PREFIX`), is destroyed when its client goes
/// (`destroy-unattached`), and has no status line of its own: this machine's status line
/// already names the conversation, and the other one's would name the view.
fn attach_script(session: &str, window_index: &str) -> String {
    format!(
        "{FIND_SERVER_TMUX}; \
         [ \"$(\"$t\" show -sv set-clipboard 2>/dev/null)\" = {CLIPBOARD_DEFAULT} ] \
         && \"$t\" set -s set-clipboard on; \
         exec \"$t\" new-session -t {group} -s \"{prefix}{window_index}_$$\" \\; \
         set-option destroy-unattached on \\; set-option status off \\; \
         select-window -t {window}",
        group = sh_quote(&format!("={session}")),
        prefix = crate::common::config::VIEW_SESSION_PREFIX,
        window = sh_quote(&format!(":{window_index}")),
    )
}

/// The ssh invocation, as words for the local shell:
/// `ssh -t -o … <target> '<what the remote shell runs>'`.
///
/// - `BatchMode=yes`: it fails, never prompts. A prompt inside a window nobody is looking
///   at is a hang.
/// - Keepalives: a connection that died silently (sleep, a network change) otherwise
///   leaves the window frozen forever, since nothing is sent and so nothing fails. With
///   them ssh exits after about 45 s of silence.
pub fn attach_command(r: &RemoteConfig, session: &str, window_index: &str) -> String {
    let mut parts = vec![sh_quote(&ssh_program()), "-t".to_string()];
    for opt in [
        "BatchMode=yes",
        "ConnectTimeout=8",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
    ] {
        parts.push("-o".to_string());
        parts.push(opt.to_string());
    }
    parts.push(sh_quote(&r.ssh));
    parts.push(sh_quote(&attach_shell(session, window_index)));
    parts.join(" ")
}

/// The window option the attach window sets on itself (to `1`) once it has given up: it
/// then shows a message and no conversation. [`open_window`] replaces such a window
/// instead of reusing it, and [`idle_windows`] closes it once nobody is looking at it.
pub const DOWN_OPTION: &str = "@hive_down";

/// How many times in a row a lost connection is retried before the window gives up.
const RECONNECT_TRIES: u32 = 5;

/// A connection that lasted this long was a working one: the retry count starts over.
const STABLE_SECS: u32 = 20;

/// Switch off what the remote tmux switched on in this pane. A connection that drops takes
/// the remote tmux away without its exit sequence, so mouse reporting, focus events,
/// bracketed paste and the alternate screen all stay on: the pane then fills with
/// `^[[<35;…M` on every pointer move.
const RESET_TERMINAL: &str = "printf '\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\
     \\033[?1004l\\033[?2004l\\033[?1049l\\033[?25h'; stty sane 2>/dev/null";

/// What the local WINDOW runs: the attach, in a loop.
///
/// - A clean exit (the remote window closed, a detach) closes the window.
/// - **A lost connection (ssh's own exit status, 255) is reconnected**, up to
///   [`RECONNECT_TRIES`] times in a row with a growing wait: a sleeping laptop, a network
///   change or a VPN that reconnects all end every open connection at once, and each
///   window used to stay on a failure message until someone pressed Enter in it.
/// - Anything else is the remote side saying no (no such window, a tmux that cannot
///   attach): not retried.
/// - When it gives up it marks itself ([`DOWN_OPTION`]) and holds the reason on screen
///   until a key. A window that just vanished would look like a click that did nothing.
fn window_command(r: &RemoteConfig, session: &str, window_index: &str) -> String {
    let refused = sh_quote(&format!(
        "hive: could not attach to '{session}' window {window_index} on {}. Is that window \
         still open there? (\"not a terminal\" above means tmux was upgraded there under a \
         running server whose old version is gone: restart tmux there.)",
        r.name
    ));
    let lost = sh_quote(&format!(
        "hive: the connection to {} was lost and did not come back. Is it reachable (network, \
         VPN)? Open the conversation again to reconnect.",
        r.name
    ));
    let reconnecting = sh_quote(&format!(
        "hive: connection to {} lost, reconnecting…",
        r.name
    ));
    format!(
        "n=0; while :; do s=$(date +%s); {attach}; rc=$?; [ $rc -eq 0 ] && exit 0; \
         {RESET_TERMINAL}; \
         [ $rc -eq 255 ] || {{ m={refused}; break; }}; \
         [ $(($(date +%s) - s)) -ge {STABLE_SECS} ] && n=0; n=$((n + 1)); \
         [ $n -gt {RECONNECT_TRIES} ] && {{ m={lost}; break; }}; \
         echo; echo {reconnecting}; sleep $((n * ${{HIVE_RETRY_WAIT:-2}})); done; \
         tmux set-option -w -t \"$TMUX_PANE\" {DOWN_OPTION} 1 2>/dev/null; \
         echo; echo \"$m\"; echo 'Press Enter to close this window.'; read -r _",
        attach = attach_command(r, session, window_index),
    )
}

/// One window of the hidden attach session, as [`idle_windows`] needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct AttachWindow {
    /// tmux's own id for the window (`@12`): what a kill must name, since an index can be
    /// taken by another window between the listing and the kill.
    pub id: String,
    pub index: String,
    pub name: String,
    /// It gave up ([`DOWN_OPTION`]): it shows a message, not a conversation.
    pub down: bool,
}

/// Every attach window open on this machine, with whether it has given up.
pub fn attach_window_states() -> Vec<AttachWindow> {
    let out = crate::common::tmux::command()
        .args([
            "list-windows",
            "-t",
            &exact(REMOTE_SESSION),
            "-F",
            &format!("#{{window_id}}\t#{{window_index}}\t#{{{DOWN_OPTION}}}\t#{{window_name}}"),
        ])
        .output();
    let Ok(out) = out else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut f = l.splitn(4, '\t');
            let (id, index, down, name) = (f.next()?, f.next()?, f.next()?, f.next()?);
            attached_target(name)?;
            Some(AttachWindow {
                id: id.to_string(),
                index: index.to_string(),
                name: name.to_string(),
                down: down == "1",
            })
        })
        .collect()
}

/// When each attach window was last on a client's screen, as seen by one long-running
/// observer (the web data thread). In memory: a restart starts every clock again, which
/// only delays a close.
#[derive(Default)]
pub struct AttachIdle {
    last_shown: std::collections::HashMap<(String, String), std::time::Instant>,
    gone_since: std::collections::HashMap<(String, String), std::time::Instant>,
}

/// How long a window's conversation must be missing from its machine's list before the
/// window is closed: a conversation resumed a moment ago is opened before the next poll
/// lists it.
const GONE_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether the conversation an attach window shows is no longer running: its machine is
/// answering and does not list that window. A silent machine says nothing either way.
pub fn target_gone(
    window_name: &str,
    answering: &std::collections::HashSet<String>,
    running: &std::collections::HashSet<(String, String)>,
) -> bool {
    let Some((listed, index)) = attached_target(window_name) else {
        return false;
    };
    let host_answers = answering
        .iter()
        .any(|h| listed.ends_with(&format!(" @{h}")));
    host_answers && !running.contains(&(listed, index))
}

impl AttachIdle {
    /// The windows to close now (their local indexes).
    ///
    /// - A window some client is showing is never closed for being idle or down, whatever
    ///   its age (the last rule below is the one exception).
    /// - A window that gave up is closed as soon as nobody shows it: it holds no
    ///   connection, and the next open makes a fresh one.
    /// - A working one is closed after `limit` without being shown; `None` = never.
    ///   "Not used" is "not looked at", never "no output": a long job prints all the time.
    /// - One whose conversation is `gone` (closed or frozen on its machine) for
    ///   [`GONE_GRACE`] is closed **even while shown**: its view session there shares the
    ///   real session's windows, so once its own window goes it shows a DIFFERENT
    ///   conversation under the old one's name.
    ///
    /// Only the local window goes. The conversation keeps running on its machine.
    pub fn observe(
        &mut self,
        windows: &[AttachWindow],
        shown: &std::collections::HashSet<String>,
        gone: &dyn Fn(&str) -> bool,
        limit: Option<std::time::Duration>,
        now: std::time::Instant,
    ) -> Vec<String> {
        let open = |index: &String, name: &String| {
            windows.iter().any(|w| w.index == *index && w.name == *name)
        };
        self.last_shown.retain(|(index, name), _| open(index, name));
        self.gone_since.retain(|(index, name), _| open(index, name));
        let mut close = Vec::new();
        for w in windows {
            let key = (w.index.clone(), w.name.clone());
            if gone(&w.name) {
                let since = *self.gone_since.entry(key.clone()).or_insert(now);
                if now.duration_since(since) >= GONE_GRACE {
                    close.push(w.index.clone());
                    continue;
                }
            } else {
                self.gone_since.remove(&key);
            }
            if shown.contains(&w.index) {
                self.last_shown.insert(key, now);
                continue;
            }
            let since = *self.last_shown.entry(key).or_insert(now);
            if w.down || limit.is_some_and(|l| now.duration_since(since) >= l) {
                close.push(w.index.clone());
            }
        }
        close
    }
}

/// Run by the web data thread every tick: close the attach windows [`AttachIdle::observe`]
/// names. `shown` = the local indexes of the attach windows a client is in.
pub fn close_idle_windows(
    idle: &mut AttachIdle,
    shown: &std::collections::HashSet<String>,
    limit: Option<std::time::Duration>,
) {
    let windows = attach_window_states();
    if windows.is_empty() {
        return;
    }
    let (answering, running) = crate::common::federation::answering_windows();
    let gone = |name: &str| target_gone(name, &answering, &running);
    for index in idle.observe(&windows, shown, &gone, limit, std::time::Instant::now()) {
        // By window id, from the same listing the decision was made on: a reopen in
        // between can put a NEW window at that index.
        let Some(w) = windows.iter().find(|w| w.index == index) else {
            continue;
        };
        let _ = crate::common::tmux::command()
            .args(["kill-window", "-t", &w.id])
            .status();
    }
}

/// Open — or find — the local window attached to a running remote conversation.
/// Returns `(local session, local window index)` to switch a client to.
pub fn open_conversation(c: &Conversation) -> Result<(String, String)> {
    let host = c
        .host
        .as_deref()
        .ok_or_else(|| anyhow!("not a remote conversation"))?;
    let p = c
        .placement
        .as_ref()
        .filter(|_| c.lifecycle.is_actionable_here())
        .ok_or_else(|| anyhow!("it is not running on {host}: there is no window to attach to"))?;
    open_window(host, &p.session_name, &p.window_index)
}

/// [`open_conversation`] for a caller that holds only names (the sidebar and the dashboard
/// see rows, not the registry). `listed_session` is the name every listing uses,
/// `"<session> @<host>"`; a second call finds the same window.
pub fn open_window(
    host: &str,
    listed_session: &str,
    window_index: &str,
) -> Result<(String, String)> {
    let r = find_remote(host)?;
    if r.ssh.trim().is_empty() {
        bail!(
            "remote '{host}' has no ssh target — add one: \
             hive remote remove {host} && hive remote add {host} --ssh user@host --api …"
        );
    }
    // The target is one word handed to the connection program: one that starts with `-`
    // would be read as an option (`-oProxyCommand=…` runs a command).
    if r.ssh.trim_start().starts_with('-') || r.ssh.contains(char::is_whitespace) {
        bail!("remote '{host}' has an unusable target '{}'", r.ssh);
    }
    if !is_index(window_index) {
        bail!("'{window_index}' is not a window index");
    }
    // What the row is listed as must be what this machine would name that host's session.
    let session = bare_session_name(listed_session, host);
    let listed = remote_session_name(session, host);
    if session.is_empty() || listed != listed_session {
        bail!("'{listed_session}' is not a session on {host}");
    }
    let name = attach_window_name(&listed, window_index);
    let cmd = window_command(&r, session, window_index);
    // Every time: either tmux server may have restarted since the last open.
    allow_remote_clipboard();

    let tmux = |args: &[&str]| crate::common::tmux::command().args(args).output();
    let session_alive = tmux(&["has-session", "-t", &exact(REMOTE_SESSION)])
        .map(|o| o.status.success())
        .unwrap_or(false);

    // A window to replace is removed only AFTER its replacement exists: killing the last
    // window of the hidden session destroys the session, and the new window then has
    // nowhere to go.
    let mut stale: Option<String> = None;
    let created = if session_alive {
        // Every time, not only at creation: a session made by an older build has no
        // override yet, and a theme change is picked up on the next open.
        name_status_after_window(REMOTE_SESSION);
        if let Some((idx, _, _)) = attach_windows()
            .into_iter()
            .find(|(_, s, i)| *s == listed && i == window_index)
        {
            // Reuse it only if it was opened the way this build opens one. A window left
            // by an earlier build is attached to the session itself, and two of those show
            // the same conversation: replace it. Only the local window goes.
            let target = crate::common::tmux::exact_window(REMOTE_SESSION, &idx);
            let started = tmux(&[
                "display-message",
                "-p",
                "-t",
                &target,
                &format!("#{{{DOWN_OPTION}}}\t#{{pane_start_command}}"),
            ])
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
            // A window that gave up shows a message, not the conversation: replace it too.
            let (down, started) = started.split_once('\t').unwrap_or(("", &started));
            if down != "1" && is_current_attach(started) {
                return Ok((REMOTE_SESSION.to_string(), idx));
            }
            // By window id: an index can be taken by the window made below.
            stale = tmux(&["display-message", "-p", "-t", &target, "#{window_id}"])
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|id| id.starts_with('@'));
        }
        tmux(&[
            "new-window",
            "-d",
            "-P",
            "-F",
            "#{window_index}",
            "-t",
            &format!("{}:", exact(REMOTE_SESSION)),
            "-n",
            &name,
            &cmd,
        ])?
    } else {
        let out = tmux(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{window_index}",
            "-s",
            REMOTE_SESSION,
            "-n",
            &name,
            &cmd,
        ])?;
        name_status_after_window(REMOTE_SESSION);
        out
    };
    if !created.status.success() {
        bail!(
            "could not open a window for it: {}",
            String::from_utf8_lossy(&created.stderr).trim()
        );
    }
    let idx = String::from_utf8_lossy(&created.stdout).trim().to_string();
    // The last attach window closing ends this session (a conversation that ended, an
    // idle close). With tmux's default the client sitting in it would be DETACHED — thrown
    // out of tmux; with this it lands in the most recently used other session.
    let _ = tmux(&[
        "set-option",
        "-t",
        &exact(REMOTE_SESSION),
        "detach-on-destroy",
        "off",
    ]);
    if let Some(id) = stale {
        let _ = tmux(&["kill-window", "-t", &id]);
    }
    // tmux would otherwise rename the window after the running program (`ssh`), and the
    // name is the only record of what the window shows.
    let target = crate::common::tmux::exact_window(REMOTE_SESSION, &idx);
    let _ = tmux(&["set-option", "-w", "-t", &target, "automatic-rename", "off"]);
    let _ = tmux(&["set-option", "-w", "-t", &target, "allow-rename", "off"]);
    Ok((REMOTE_SESSION.to_string(), idx))
}

/// Whether a window's start command is an attach as this build makes one: through a view
/// session of its own (see `attach_script`), in the loop that reconnects and marks itself
/// when it gives up (see `window_command`).
fn is_current_attach(start_command: &str) -> bool {
    start_command.contains(crate::common::config::VIEW_SESSION_PREFIX)
        && start_command.contains(DOWN_OPTION)
}

/// Close the local attach window for a remote conversation, if one is open: the way out of
/// a hung connection. Only the window on THIS machine goes; the conversation and its tmux
/// window on the other machine are untouched. Returns whether there was one.
pub fn close_window(listed_session: &str, window_index: &str) -> bool {
    let mut closed = false;
    for (idx, session, remote_idx) in attach_windows() {
        if session == listed_session && remote_idx == window_index {
            let target = crate::common::tmux::exact_window(REMOTE_SESSION, &idx);
            closed |= crate::common::tmux::command()
                .args(["kill-window", "-t", &target])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        }
    }
    closed
}

/// `#S` → `#W`, and the long form. `None` when the value names no session.
fn session_name_to_window_name(value: &str) -> Option<String> {
    let out = value
        .replace("#{session_name}", "#{window_name}")
        .replace("#S", "#W");
    (out != value).then_some(out)
}

/// Make the status line of the hidden attach session show the WINDOW's name wherever the
/// user's theme shows the session's: the session is `__hive_remote`, an implementation
/// detail, while each window is named after the conversation it is attached to.
///
/// Themes reach `#S` through their own options (catppuccin: `@catppuccin_session_text`),
/// so every scalar global option naming the session gets a session-level override — the
/// user's config is read, never written. Best effort: a failure leaves the plain name.
fn name_status_after_window(session: &str) {
    let tmux = |args: &[&str]| {
        crate::common::tmux::command()
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let Some(listing) = tmux(&["show-options", "-g"]) else {
        return;
    };
    for line in listing.lines() {
        let Some((name, rest)) = line.split_once(' ') else {
            continue;
        };
        // Arrays (`status-format[2]`) iterate sessions themselves; the terminal title is
        // not the status line.
        let wanted = name == "status-left" || name == "status-right" || name.starts_with('@');
        if !wanted || !(rest.contains("#S") || rest.contains("#{session_name}")) {
            continue;
        }
        // `-v` gives the value unquoted; the listing above escapes it.
        let Some(value) = tmux(&["show-options", "-gv", name]) else {
            continue;
        };
        if let Some(new) = session_name_to_window_name(value.trim_end_matches('\n')) {
            // `=name:` — set-option takes a window-form target and rejects a bare `=name`.
            let target = format!("{}:", exact(session));
            let _ = tmux(&["set-option", "-t", &target, name, &new]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// The view session's name ends in the remote shell's pid: `…_2_4711 ;` → `…_2_PID ;`.
    fn without_pid(calls: &str) -> String {
        let mut out = String::new();
        let mut rest = calls;
        while let Some(i) = rest.find("__hive_view_") {
            let (head, tail) = rest.split_at(i + "__hive_view_".len());
            out.push_str(head);
            // "<index>_<pid>": keep the index, replace the pid.
            let idx_end = tail.find('_').map(|j| j + 1).unwrap_or(0);
            out.push_str(&tail[..idx_end]);
            let pid_len = tail[idx_end..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .count();
            out.push_str("PID");
            rest = &tail[idx_end + pid_len..];
        }
        out.push_str(rest);
        out
    }

    /// What a fake `tmux` is handed for window 2 of `🛰 Argus`, the shell's pid replaced.
    const VIEW: &str = "new-session -t =🛰 Argus -s __hive_view_2_PID ; \
        set-option destroy-unattached on ; set-option status off ; select-window -t :2";

    fn remote() -> RemoteConfig {
        RemoteConfig {
            name: "mini".into(),
            ssh: "me@mini.local".into(),
            api: None,
            hive_path: None,
        }
    }

    #[test]
    fn a_status_format_naming_the_session_names_the_window_instead() {
        assert_eq!(session_name_to_window_name(" #S").as_deref(), Some(" #W"));
        assert_eq!(
            session_name_to_window_name("[#{session_name}]").as_deref(),
            Some("[#{window_name}]")
        );
        assert_eq!(session_name_to_window_name("%H:%M #W"), None);
    }

    #[test]
    fn the_attach_command_never_prompts_keeps_alive_and_targets_the_exact_window() {
        let c = attach_command(&remote(), "📊 Avateen", "3");
        assert!(c.contains("'me@mini.local'"));
        assert!(
            c.contains(
                "-o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=15 \
                 -o ServerAliveCountMax=3"
            ),
            "{c}"
        );
        // `=` keeps tmux from prefix-matching a longer session name on the remote.
        assert!(
            c.contains("new-session -t") && c.contains("=📊 Avateen"),
            "{c}"
        );
        assert!(c.contains("__hive_view_3_$$"), "{c}");
        assert!(!c.contains("-L"), "no port forwards in this version");
    }

    #[test]
    fn the_attach_command_survives_a_hostile_session_name() {
        let c = attach_command(&remote(), "it's $(touch /tmp/x) `id`; rm", "1");
        // Through a real shell: the whole thing must come back as inert words.
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "set -- {}; echo $#; printf '%s' \"${{12}}\"",
                c.replace("'ssh'", "'echo'")
            ))
            .output()
            .unwrap();
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        let (count, last) = text.split_once('\n').unwrap();
        // ssh, -t, four `-o <option>` pairs, the target, the remote command.
        assert_eq!(count, "12");
        // And the remote command, run by the REMOTE shell, still holds the name as one
        // inert word: its tmux target, not something to execute.
        let seen = std::process::Command::new("sh")
            .arg("-c")
            // Keep only the last command, with `printf` in place of the attach.
            .arg(format!(
                "printf '%s' {}",
                last.rsplit_once("new-session -t ")
                    .unwrap()
                    .1
                    .split_once(" -s ")
                    .unwrap()
                    .0
            ))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&seen.stdout),
            "=it's $(touch /tmp/x) `id`; rm"
        );
    }

    #[test]
    fn an_attach_window_name_reads_back_as_the_listed_session_and_window() {
        let name = attach_window_name("🌳 [cs] CSD-1 @mini", "3");
        assert_eq!(name, "🌳 [cs] CSD-1 @mini:3");
        assert_eq!(
            attached_target(&name),
            Some(("🌳 [cs] CSD-1 @mini".to_string(), "3".to_string()))
        );
        // A window someone else put there is not an attach window.
        assert_eq!(attached_target("zsh"), None);
        assert_eq!(attached_target("notes:1"), None);
        assert_eq!(attached_target("x @mini:abc"), None);
        assert_eq!(attached_target("x @mini:"), None);
    }

    #[test]
    fn a_client_in_an_attach_window_is_on_the_remote_row() {
        let open = parse_attach_windows("0\t🛰 Argus @mini:2\n1\tzsh\n2\t🗂️ Secretary @mini:0\n");
        assert_eq!(open.len(), 2, "a stray window is not an attach window");
        assert_eq!(
            shown_position(REMOTE_SESSION, "2", &open),
            ("🗂️ Secretary @mini".to_string(), "0".to_string())
        );
        // A stray window of the hidden session, and any other session, are as they are.
        assert_eq!(
            shown_position(REMOTE_SESSION, "1", &open),
            (REMOTE_SESSION.to_string(), "1".to_string())
        );
        assert_eq!(
            shown_position("🐝 hive", "2", &open),
            ("🐝 hive".to_string(), "2".to_string())
        );
    }

    /// The reason for `REMOTE_PATH`: on a macOS remote `tmux` lives in Homebrew, which a
    /// non-interactive ssh shell does not have on PATH. Run the prefix the way the remote
    /// shell receives it, from a bare PATH, and ask where a tool resolves.
    #[test]
    fn the_remote_path_prefix_reaches_tools_a_bare_path_misses() {
        let home = std::env::temp_dir().join(format!("hive-remote-path-{}", std::process::id()));
        let bin = home.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("only-in-local-bin"), "#!/bin/sh\n").unwrap();
        std::process::Command::new("chmod")
            .arg("+x")
            .arg(bin.join("only-in-local-bin"))
            .output()
            .unwrap();
        let resolve = |prefix: &str| {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(format!("{prefix} command -v only-in-local-bin"))
                .env("HOME", &home)
                .env("PATH", "/usr/bin:/bin")
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(resolve(""), "", "a bare ssh PATH cannot see ~/.local/bin");
        assert_eq!(
            resolve(&format!("{REMOTE_PATH};")),
            bin.join("only-in-local-bin").to_string_lossy()
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn what_the_remote_receives_is_path_prefixed_and_exact() {
        let c = attach_shell("🛰 Argus", "2");
        assert!(c.starts_with("PATH="), "{c}");
        assert!(
            c.contains("exec \"$t\" new-session -t '=🛰 Argus' -s \"__hive_view_2_$$\"")
                && c.ends_with("select-window -t ':2'"),
            "{c}"
        );
    }

    #[test]
    fn a_failed_attach_stays_on_screen_and_a_clean_exit_does_not() {
        let c = window_command(&remote(), "🛰 Argus", "2");
        let run = |ssh: &str| {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(c.replace("'ssh'", ssh))
                .env("HIVE_RETRY_WAIT", "0")
                // The script marks its window with a tmux option: no server is there.
                .env("TMUX", "/nonexistent/socket,1,0")
                .env_remove("TMUX_PANE")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        // The remote side said no: shown at once, not retried.
        let failed = run("false");
        assert!(
            failed.contains("could not attach to '🛰 Argus' window 2 on mini"),
            "{failed}"
        );
        assert!(!failed.contains("reconnecting"), "{failed}");
        assert_eq!(run("true"), "");
    }

    #[test]
    fn a_lost_connection_is_retried_then_given_up_on() {
        let dir = std::env::temp_dir().join(format!("hive-attach-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let count = dir.join("count");
        // Stands in for ssh: exits 255 (a connection error) until its Nth run, then 0.
        let fake = |ok_on: u32| {
            let _ = std::fs::remove_file(&count);
            format!(
                "sh -c 'echo x >> {c}; [ $(wc -l < {c}) -ge {ok_on} ] && exit 0; exit 255' --",
                c = count.display()
            )
        };
        let c = window_command(&remote(), "s", "0");
        let run = |ssh: String| {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(c.replace("'ssh'", &ssh))
                .env("HIVE_RETRY_WAIT", "0")
                // The script marks its window with a tmux option: no server is there.
                .env("TMUX", "/nonexistent/socket,1,0")
                .env_remove("TMUX_PANE")
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).to_string()
        };
        let runs = || std::fs::read_to_string(&count).unwrap().lines().count();
        // Back on the third try: the window carries on, with no failure message.
        let back = run(fake(3));
        assert_eq!(runs(), 3);
        assert!(back.contains("reconnecting") && !back.contains("did not come back"));
        // Never back: one first run plus the retries, then the reason.
        let gone = run(fake(99));
        assert_eq!(runs(), 1 + RECONNECT_TRIES as usize);
        assert!(gone.contains("was lost and did not come back"), "{gone}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_attach_window_is_closed_when_down_or_long_unseen_never_while_shown() {
        use std::collections::HashSet;
        use std::time::{Duration, Instant};
        let w = |index: &str, down: bool| AttachWindow {
            id: format!("@{index}"),
            index: index.to_string(),
            name: format!("s @mini:{index}"),
            down,
        };
        let shown = |i: &[&str]| i.iter().map(|s| s.to_string()).collect::<HashSet<_>>();
        let limit = Some(Duration::from_secs(1800));
        let t0 = Instant::now();
        let mut idle = AttachIdle::default();
        let all = [w("1", false), w("2", false), w("3", true), w("4", true)];
        // First sight starts the clock; a down one goes unless someone is reading it.
        assert_eq!(
            idle.observe(&all, &shown(&["1", "4"]), &|_| false, limit, t0),
            ["3"]
        );
        let all = [w("1", false), w("2", false), w("4", true)];
        // Window 1 is looked at again late on; window 2 never is.
        let t1 = t0 + Duration::from_secs(1700);
        assert!(idle
            .observe(&all, &shown(&["1", "4"]), &|_| false, limit, t1)
            .is_empty());
        let t2 = t0 + Duration::from_secs(1801);
        assert_eq!(
            idle.observe(&all, &shown(&["4"]), &|_| false, limit, t2),
            ["2"]
        );
        // Shown is never closed, however old; the down one goes once nobody shows it.
        let t3 = t0 + Duration::from_secs(99_999);
        assert!(idle
            .observe(&[w("1", false)], &shown(&["1"]), &|_| false, limit, t3)
            .is_empty());
        assert_eq!(
            idle.observe(&[w("4", true)], &shown(&[]), &|_| false, limit, t3),
            ["4"]
        );
        // Off: a working window is kept for ever, a down one still goes.
        let mut off = AttachIdle::default();
        let both = [w("1", false), w("3", true)];
        assert!(off
            .observe(&[w("1", false)], &shown(&[]), &|_| false, None, t0)
            .is_empty());
        assert_eq!(off.observe(&both, &shown(&[]), &|_| false, None, t3), ["3"]);
    }

    /// The attach uses the binary the running server was started from, not whatever `tmux`
    /// on PATH has become since (a `brew upgrade` under a long-lived server).
    #[test]
    fn the_attach_runs_the_servers_own_tmux_when_path_has_moved_on() {
        let dir = std::env::temp_dir().join(format!("hive-attach-ver-{}", std::process::id()));
        let (new, old) = (dir.join("new"), dir.join("old"));
        std::fs::create_dir_all(&new).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        // A pid above any system's limit: on Linux the script reads `/proc/<pid>/exe`, and a
        // plain number was once a real process of the CI machine.
        let script = |who: &str| {
            format!(
                "#!/bin/sh\ncase \"$1\" in display-message) echo 999999999;; show) ;; \
                 *) echo \"{who}: $*\" >> '{}';; esac\n",
                dir.join("calls").display()
            )
        };
        use std::os::unix::fs::PermissionsExt;
        for (d, who) in [(&new, "new"), (&old, "old")] {
            std::fs::write(d.join("tmux"), script(who)).unwrap();
            std::fs::set_permissions(d.join("tmux"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        // `lsof` stands in for "the server process runs the OLD binary" (or nothing).
        let run = |server_binary: &str| {
            let _ = std::fs::remove_file(dir.join("calls"));
            std::fs::write(
                new.join("lsof"),
                format!("#!/bin/sh\necho p999999999\necho n{server_binary}\n"),
            )
            .unwrap();
            std::fs::set_permissions(new.join("lsof"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            let ok = Command::new("sh")
                .arg("-c")
                .arg(attach_script("s", "0"))
                .env("PATH", format!("{}:/usr/bin:/bin", new.display()))
                .env("TMUX", "/nonexistent/socket,1,0")
                .status()
                .unwrap()
                .success();
            assert!(ok);
            without_pid(&std::fs::read_to_string(dir.join("calls")).unwrap_or_default())
        };
        assert_eq!(
            run(old.join("tmux").to_str().unwrap()),
            "old: new-session -t =s -s __hive_view_0_PID ; set-option destroy-unattached on ; set-option status off ; select-window -t :0\n"
        );
        // The old binary is gone (or unknown): fall back to the one on PATH.
        assert_eq!(run("/nonexistent/tmux"), "new: new-session -t =s -s __hive_view_0_PID ; set-option destroy-unattached on ; set-option status off ; select-window -t :0\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_window_left_by_an_earlier_build_is_not_reused() {
        assert!(is_current_attach(&window_command(&remote(), "s", "0")));
        // What the previous build ran: attached to the session itself.
        assert!(!is_current_attach("exec tmux attach-session -t =s:0"));
        assert!(!is_current_attach(""));
    }

    #[test]
    fn clipboard_is_opened_only_from_the_tmux_default() {
        assert!(should_allow_clipboard("external\n"));
        assert!(!should_allow_clipboard("on"));
        // An explicit `off` is a decision; an unreadable value is not a reason to write.
        assert!(!should_allow_clipboard("off"));
        assert!(!should_allow_clipboard(""));
    }

    /// The remote half runs through a real shell with a fake `tmux` on PATH: the option is
    /// switched only from the default, and the attach still runs either way.
    #[test]
    fn the_remote_attach_sets_the_clipboard_option_only_from_the_default() {
        let dir = std::env::temp_dir().join(format!("hive-attach-clip-{}", std::process::id()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("tmux");
        std::fs::write(
            &fake,
            "#!/bin/sh\ncase \"$1\" in show) echo \"$CLIP\";; display-message) ;; \
             *) echo \"$*\" >> \"$HOME/calls\";; esac\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let run = |clip: &str| {
            let _ = std::fs::remove_file(dir.join("calls"));
            let ok = Command::new("sh")
                .arg("-c")
                .arg(attach_script("🛰 Argus", "2"))
                .env("HOME", &dir)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .env("TMUX", "/nonexistent/socket,1,0")
                .env("CLIP", clip)
                .status()
                .unwrap()
                .success();
            assert!(ok);
            without_pid(&std::fs::read_to_string(dir.join("calls")).unwrap_or_default())
        };
        assert_eq!(
            run("external"),
            format!("set -s set-clipboard on\n{VIEW}\n")
        );
        assert_eq!(run("off"), format!("{VIEW}\n"));
        assert_eq!(run("on"), format!("{VIEW}\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_is_opened_must_be_a_session_of_that_host_and_a_numeric_window() {
        // No config is read for these: they fail on the names alone, or on the remote not
        // being configured — never by building a command.
        assert!(open_window("no-such-remote-xyz", "s @no-such-remote-xyz", "0").is_err());
        assert!(!is_index("0; rm -rf ~") && !is_index("") && is_index("12"));
    }
    #[test]
    fn a_window_whose_conversation_ended_is_closed_even_while_shown() {
        use std::collections::HashSet;
        use std::time::{Duration, Instant};
        let answering: HashSet<String> = ["mini".to_string()].into();
        let running: HashSet<(String, String)> = [("s @mini".to_string(), "0".to_string())].into();
        assert!(!target_gone("s @mini:0", &answering, &running));
        assert!(target_gone("s @mini:2", &answering, &running));
        // A silent machine (or one not polled yet) says nothing: the window stays.
        assert!(!target_gone("s @mini:2", &HashSet::new(), &running));
        assert!(!target_gone("s @other:2", &answering, &running));
        assert!(!target_gone("not an attach window", &answering, &running));

        let w = |index: &str| AttachWindow {
            id: format!("@{index}"),
            index: index.to_string(),
            name: format!("s @mini:{index}"),
            down: false,
        };
        let gone = |name: &str| target_gone(name, &answering, &running);
        let shown: HashSet<String> = ["2".to_string()].into();
        let all = [w("0"), w("2")];
        let t0 = Instant::now();
        let mut idle = AttachIdle::default();
        // Not at once: a conversation resumed a moment ago is not listed yet.
        assert!(idle.observe(&all, &shown, &gone, None, t0).is_empty());
        let soon = t0 + Duration::from_secs(5);
        assert!(idle.observe(&all, &shown, &gone, None, soon).is_empty());
        // Listed again in between: the clock starts over.
        assert!(idle
            .observe(&all, &shown, &|_| false, None, soon)
            .is_empty());
        let later = t0 + Duration::from_secs(12);
        assert!(idle.observe(&all, &shown, &gone, None, later).is_empty());
        let done = later + GONE_GRACE;
        assert_eq!(idle.observe(&all, &shown, &gone, None, done), ["2"]);
    }
}
