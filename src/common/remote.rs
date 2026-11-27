//! Talking to another machine running hive: ssh for commands, rsync for boxes.
//!
//! `HIVE_SSH` overrides the ssh program (default `ssh`). It is used for both direct ssh
//! calls and `rsync -e`, which is how the tests stand a second `$HOME` in for a second
//! machine without needing a passwordless sshd.

use anyhow::{anyhow, bail, Result};
use std::process::{Command, Output};

use crate::common::config::{HiveConfig, RemoteConfig};
use crate::common::tmux::sh_quote;

pub fn ssh_program() -> String {
    std::env::var("HIVE_SSH").unwrap_or_else(|_| "ssh".to_string())
}

pub fn find_remote(name: &str) -> Result<RemoteConfig> {
    HiveConfig::load()
        .remote(name)
        .cloned()
        .ok_or_else(|| anyhow!("no remote named '{name}' (see `hive remote list`)"))
}

/// `hive` as the remote's non-interactive shell should call it.
pub fn remote_hive(r: &RemoteConfig) -> String {
    r.hive_path.clone().unwrap_or_else(|| "hive".to_string())
}

/// Run `cmd` (a shell string) on the remote. Never prompts: a password prompt would hang
/// the TUI, so a remote that needs one fails fast instead.
pub fn ssh_output(r: &RemoteConfig, cmd: &str) -> Result<Output> {
    Command::new(ssh_program())
        .args(["-o", "BatchMode=yes", &r.ssh, cmd])
        .output()
        .map_err(|e| anyhow!("failed to run ssh: {e}"))
}

/// Where a POSIX remote keeps the tools hive needs. A command sent over ssh runs in a
/// non-login, non-interactive shell, whose PATH on macOS lacks Homebrew (`tmux`, `node`) and
/// `~/.local/bin` (`hive`, `claude`): `ssh -t host tmux attach` answers "command not found"
/// on a machine where `tmux` works fine at its own prompt. Prefixed to every command hive
/// runs there; `$PATH` and `$HOME` are expanded by the REMOTE shell, so the string must reach
/// it unexpanded. (Windows' cmd.exe has neither syntax — not a supported remote.)
pub const REMOTE_PATH: &str =
    "PATH=/opt/homebrew/bin:/usr/local/bin:$HOME/.local/bin:$HOME/.cargo/bin:$PATH";

/// Run a `hive …` subcommand on the remote; errors carry its stderr.
pub fn remote_hive_run(r: &RemoteConfig, args: &[&str]) -> Result<String> {
    let cmd = std::iter::once(REMOTE_PATH.to_string())
        .chain(std::iter::once(sh_quote(&remote_hive(r))))
        .chain(args.iter().map(|a| sh_quote(a)))
        .collect::<Vec<_>>()
        .join(" ");
    let out = ssh_output(r, &cmd)?;
    if !out.status.success() {
        bail!(
            "`hive {}` failed on {}: {}",
            args.join(" "),
            r.name,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// [`remote_hive_run`] with `input` on the remote command's stdin.
pub fn remote_hive_run_stdin(r: &RemoteConfig, args: &[&str], input: &str) -> Result<String> {
    use std::io::Write;
    let cmd = std::iter::once(REMOTE_PATH.to_string())
        .chain(std::iter::once(sh_quote(&remote_hive(r))))
        .chain(args.iter().map(|a| sh_quote(a)))
        .collect::<Vec<_>>()
        .join(" ");
    let mut child = Command::new(ssh_program())
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            &r.ssh,
            &cmd,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow!("failed to run ssh: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A remote that exits early closes the pipe; its status is what gets reported.
        let _ = stdin.write_all(input.as_bytes());
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "`hive {}` failed on {}: {}",
            args.join(" "),
            r.name,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn rsync_rsh() -> String {
    format!("{} -o BatchMode=yes", ssh_program())
}

/// Copy the local directory `src` to `~/<remote_rel>` on the remote (mirror: `--delete`).
pub fn rsync_dir_to(r: &RemoteConfig, src: &std::path::Path, remote_rel: &str) -> Result<()> {
    run_rsync(&[
        "-a",
        "--delete",
        "-e",
        &rsync_rsh(),
        &format!("{}/", src.display()),
        &format!("{}:{}/", r.ssh, remote_rel),
    ])
}

/// Copy `~/<remote_rel>` on the remote to the local directory `dst` (mirror).
pub fn rsync_dir_from(r: &RemoteConfig, remote_rel: &str, dst: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    run_rsync(&[
        "-a",
        "--delete",
        "-e",
        &rsync_rsh(),
        &format!("{}:{}/", r.ssh, remote_rel),
        &format!("{}/", dst.display()),
    ])
}

fn run_rsync(args: &[&str]) -> Result<()> {
    let out = Command::new("rsync").args(args).output()?;
    if !out.status.success() {
        bail!(
            "rsync failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// What this machine calls itself in `location`.
pub fn local_name() -> String {
    crate::common::boxes::hostname()
}

// ─── Attaching to a remote conversation ──────────────────────────────────────

/// The local window's name for a remote conversation's window: `🛰 Argus @mini:2` — the
/// remote session as every listing names it, plus the window's index there (unique and
/// stable, which its name is not).
pub fn attach_window_name(host: &str, remote_session: &str, window_index: &str) -> String {
    format!("{remote_session} @{host}:{window_index}")
}

/// The inverse of [`attach_window_name`]: `"🛰 Argus @mini:2"` → (`"🛰 Argus @mini"` — the
/// name every listing gives that session — and `"2"`, its window there).
pub fn attached_target(window_name: &str) -> Option<(String, String)> {
    let (session, index) = window_name.rsplit_once(':')?;
    (session.contains(" @") && !index.is_empty()).then(|| (session.to_string(), index.to_string()))
}

/// The attach windows open on this machine: (local window index, listed session name,
/// remote window index). No network — it is what `__hive_remote` holds right now.
pub fn attach_windows() -> Vec<(String, String, String)> {
    let out = Command::new("tmux")
        .args([
            "list-windows",
            "-t",
            &crate::common::tmux::exact(crate::common::config::REMOTE_SESSION),
            "-F",
            "#{window_index}\t#{window_name}",
        ])
        .output();
    let Ok(out) = out else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (idx, name) = l.split_once('\t')?;
            let (session, remote_idx) = attached_target(name)?;
            Some((idx.to_string(), session, remote_idx))
        })
        .collect()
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
/// other machine's clipboard. Measured with two private servers: the copy arrives with `on`
/// and not without. `get-clipboard off` (tmux ≥ 3.6, ignored where unknown) keeps it one
/// way: a program in a pane may set the clipboard, never read it.
fn allow_remote_clipboard() {
    let tmux = |args: &[&str]| Command::new("tmux").args(args).output();
    let current = tmux(&["show", "-sv", "set-clipboard"])
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default();
    if should_allow_clipboard(&current) {
        let _ = tmux(&["set", "-s", "get-clipboard", "off"]);
        let _ = tmux(&["set", "-s", "set-clipboard", "on"]);
    }
}

/// What the REMOTE shell runs to attach: tmux, found via [`REMOTE_PATH`], on the exact window
/// (`=` so a longer session name can't be prefix-matched). First it makes the same
/// `set-clipboard` change there as [`allow_remote_clipboard`] makes here — the copy has to
/// cross both servers, and a reboot of the remote resets its half.
fn attach_shell(session: &str, window_index: &str) -> String {
    format!("{REMOTE_PATH}; {}", attach_script(session, window_index))
}

/// [`attach_shell`] without the PATH prefix (apart so a test can run it against a fake
/// `tmux`: the prefix puts Homebrew's first).
fn attach_script(session: &str, window_index: &str) -> String {
    format!(
        "[ \"$(tmux show -sv set-clipboard 2>/dev/null)\" = {CLIPBOARD_DEFAULT} ] \
         && tmux set -s set-clipboard on; exec tmux attach-session -t {}",
        sh_quote(&format!("={session}:{window_index}"))
    )
}

/// The shell command a local window runs to land in the remote conversation's window:
/// `ssh -t [-L p:localhost:p …] <target> tmux attach -t '=<session>:<window>'`.
///
/// The `-L` forwards are the conversation's listening ports, so the detail view's port
/// list, Chrome matching and Enter-on-port keep working against `localhost` as before.
pub fn attach_command(
    r: &RemoteConfig,
    session: &str,
    window_index: &str,
    ports: &[u16],
) -> String {
    let mut parts = vec![sh_quote(&ssh_program()), "-t".to_string()];
    // A connection that died silently (sleep, a network change) otherwise leaves the
    // window frozen forever: nothing is sent, so nothing fails. With keepalives ssh exits
    // after ~45s of silence, the window closes, and the next click opens a fresh one.
    for opt in ["ServerAliveInterval=15", "ServerAliveCountMax=3"] {
        parts.push("-o".to_string());
        parts.push(opt.to_string());
    }
    for p in ports {
        parts.push("-L".to_string());
        parts.push(sh_quote(&format!("{p}:localhost:{p}")));
    }
    parts.push(sh_quote(&r.ssh));
    parts.push(sh_quote(&attach_shell(session, window_index)));
    parts.join(" ")
}

/// Find or create the local window attached to a remote conversation. It always lives in
/// the hidden `config::REMOTE_SESSION` (`__hive_remote`), named
/// `"<session> @<host>:<index>"`. Returns `(that session, window index)` for the caller to
/// switch to; a second call finds the same window.
pub fn attach_remote(c: &crate::common::registry::Conversation) -> Result<(String, String)> {
    let host = c
        .host
        .as_deref()
        .ok_or_else(|| anyhow!("not a remote conversation"))?;
    let p = c
        .placement
        .as_ref()
        .ok_or_else(|| anyhow!("remote conversation has no window to attach to"))?;
    attach_window(host, &p.session_name, &p.window_index, &c.ports)
}

/// Close the local attach window for a remote conversation, if one is open — the way out
/// of a hung ssh connection. Only the window on THIS machine goes: the conversation and
/// its tmux window on `host` are untouched. Returns whether there was one.
pub fn close_attach_window(host: &str, remote_session: &str, window_index: &str) -> bool {
    let listed = format!("{remote_session} @{host}");
    let mut closed = false;
    for (idx, session, remote_idx) in attach_windows() {
        if session == listed && remote_idx == window_index {
            let target =
                crate::common::tmux::exact_window(crate::common::config::REMOTE_SESSION, &idx);
            closed |= Command::new("tmux")
                .args(["kill-window", "-t", &target])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
        }
    }
    closed
}

/// [`attach_remote`] for a caller that holds only names (the sidebar, which sees the
/// dashboard's rows and not the registry): open — or find — the local window attached to
/// `remote_session:window_index` on `host`, in the hidden `config::REMOTE_SESSION`.
pub fn attach_window(
    host: &str,
    remote_session: &str,
    window_index: &str,
    ports: &[u16],
) -> Result<(String, String)> {
    use crate::common::tmux::exact;
    let r = find_remote(host)?;
    // Always the hidden session: the conversation lives on `host`, so nothing named after
    // its project may appear here as if it ran on this machine too.
    let local_session = crate::common::config::REMOTE_SESSION.to_string();
    let name = attach_window_name(host, remote_session, window_index);
    let cmd = attach_command(&r, remote_session, window_index, ports);
    // Every time: either tmux server may have restarted since the last click.
    allow_remote_clipboard();

    let tmux = |args: &[&str]| Command::new("tmux").args(args).output();
    let session_alive = tmux(&["has-session", "-t", &exact(&local_session)])
        .map(|o| o.status.success())
        .unwrap_or(false);

    if session_alive {
        // Every time, not only at creation: a session made by an older build has no
        // override yet, and a theme change is picked up on the next click.
        name_status_after_window(&local_session);
        // An existing attach window for this conversation: just switch to it.
        let listing = tmux(&[
            "list-windows",
            "-t",
            &exact(&local_session),
            "-F",
            "#{window_index}\t#{window_name}",
        ])?;
        for line in String::from_utf8_lossy(&listing.stdout).lines() {
            if let Some((idx, n)) = line.split_once('\t') {
                if n == name {
                    return Ok((local_session, idx.to_string()));
                }
            }
        }
        let out = tmux(&[
            "new-window",
            "-P",
            "-F",
            "#{window_index}",
            "-t",
            &format!("{}:", exact(&local_session)),
            "-n",
            &name,
            &cmd,
        ])?;
        if !out.status.success() {
            bail!(
                "tmux new-window failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let idx = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((local_session, idx))
    } else {
        let out = tmux(&[
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{window_index}",
            "-s",
            &local_session,
            "-n",
            &name,
            &cmd,
        ])?;
        if !out.status.success() {
            bail!(
                "tmux new-session failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        name_status_after_window(&local_session);
        Ok((
            local_session,
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        ))
    }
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
/// detail, while each window is named after the conversation it is attached to
/// (`🛰 Argus @mini:0`).
///
/// Themes reach `#S` through their own options (catppuccin: `@catppuccin_session_text`),
/// so every scalar global option naming the session gets a session-level override — the
/// user's config is read, never written. Best effort: a failure leaves the plain name.
fn name_status_after_window(session: &str) {
    let tmux = |args: &[&str]| {
        Command::new("tmux")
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
            // `=name:` — set-option takes a window-form target and rejects a bare `=name`
            // ("no such session").
            let target = format!("{}:", crate::common::tmux::exact(session));
            let _ = tmux(&["set-option", "-t", &target, name, &new]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn attach_command_forwards_ports_and_targets_the_exact_window() {
        let c = attach_command(&remote(), "📊 Avateen", "3", &[3000, 5432]);
        assert!(c.contains("-L '3000:localhost:3000'") && c.contains("-L '5432:localhost:5432'"));
        assert!(c.contains("'me@mini.local'"));
        // A silently dead connection must end on its own rather than freeze the window.
        assert!(
            c.contains("-o ServerAliveInterval=15 -o ServerAliveCountMax=3"),
            "{c}"
        );
        // `=` keeps tmux from prefix-matching a longer session name on the remote.
        assert!(c.contains("=📊 Avateen:3"), "{c}");
        assert!(c.contains("-t"), "{c}");
    }

    #[test]
    fn attach_command_survives_a_hostile_session_name() {
        let c = attach_command(&remote(), "it's $(x)", "1", &[]);
        // Runs through a real shell: the whole thing must come back as inert words.
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("set -- {}; echo $#", c.replace("'ssh'", "'echo'")))
            .output()
            .unwrap();
        assert!(out.status.success());
        // ssh, -t, two `-o <keepalive>` pairs, the target, the remote command.
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "8");
    }

    #[test]
    fn an_attach_window_name_reads_back_as_the_listed_session_and_window() {
        let name = attach_window_name("mini", "🌳 [cs] CSD-1", "3");
        assert_eq!(
            attached_target(&name),
            Some(("🌳 [cs] CSD-1 @mini".to_string(), "3".to_string()))
        );
        // A window someone else put there is not an attach window.
        assert_eq!(attached_target("zsh"), None);
        assert_eq!(attached_target("notes:1"), None);
    }

    #[test]
    fn attach_window_names_are_recognisable_plumbing() {
        assert_eq!(
            attach_window_name("mini", "🛰 Argus", "2"),
            "🛰 Argus @mini:2"
        );
    }

    /// The reason for `REMOTE_PATH`: on a macOS remote `tmux` lives in Homebrew, which a
    /// non-interactive ssh shell does not have on PATH. Run the prefix the way the remote
    /// shell receives it, from a bare PATH, and ask where `tmux` resolves.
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
    fn the_attach_command_the_remote_receives_is_path_prefixed_and_exact() {
        let c = attach_shell("🛰 Argus", "2");
        assert!(c.starts_with("PATH="), "{c}");
        assert!(c.ends_with("tmux attach-session -t '=🛰 Argus:2'"), "{c}");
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
        let bin = dir.join(".local").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("tmux");
        std::fs::write(
            &fake,
            "#!/bin/sh\nif [ \"$1\" = show ]; then echo \"$CLIP\"; else echo \"$*\" >> \"$HOME/calls\"; fi\n",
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
                .env_remove("TMUX")
                .env("CLIP", clip)
                .status()
                .unwrap()
                .success();
            assert!(ok);
            std::fs::read_to_string(dir.join("calls")).unwrap_or_default()
        };
        assert_eq!(
            run("external"),
            "set -s set-clipboard on\nattach-session -t =🛰 Argus:2\n"
        );
        assert_eq!(run("off"), "attach-session -t =🛰 Argus:2\n");
        assert_eq!(run("on"), "attach-session -t =🛰 Argus:2\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
