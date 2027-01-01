//! Setup and uninstall commands.

use crate::common::ghostty;
use anyhow::{bail, Context, Result};

/// Bundled janus-wt-portal agent definition, embedded at compile time.
const JANUS_AGENT_CONTENT: &str = include_str!("../../.claude/agents/janus-wt-portal.md");

/// Bundled `/hive:*` slash commands, embedded at compile time and installed to
/// `~/.claude/commands/hive/` so they work in every project, not just this repo.
const BUNDLED_COMMANDS: &[(&str, &str)] = &[
    (
        "create-project.md",
        include_str!("../../.claude/commands/hive/create-project.md"),
    ),
    (
        "fork.md",
        include_str!("../../.claude/commands/hive/fork.md"),
    ),
    (
        "spawn.md",
        include_str!("../../.claude/commands/hive/spawn.md"),
    ),
    ("ask.md", include_str!("../../.claude/commands/hive/ask.md")),
    (
        "wait.md",
        include_str!("../../.claude/commands/hive/wait.md"),
    ),
    (
        "stage.md",
        include_str!("../../.claude/commands/hive/stage.md"),
    ),
    (
        "freeze.md",
        include_str!("../../.claude/commands/hive/freeze.md"),
    ),
    (
        "close.md",
        include_str!("../../.claude/commands/hive/close.md"),
    ),
    (
        "tasks.md",
        include_str!("../../.claude/commands/hive/tasks.md"),
    ),
    (
        "mode.md",
        include_str!("../../.claude/commands/hive/mode.md"),
    ),
];

/// The mode protocols (`common/modes.rs`), kept up to date in `~/.hive/modes/` on
/// every setup run: hive's own data, so no question is asked. Returns what changed.
fn install_modes(home: &std::path::Path) -> Vec<String> {
    let dir = home.join(".hive").join("modes");
    let mut changed = Vec::new();
    for (file, content) in crate::common::modes::BUNDLED {
        let dest = dir.join(file);
        if std::fs::read_to_string(&dest).ok().as_deref() == Some(*content) {
            continue;
        }
        if std::fs::create_dir_all(&dir).is_ok() && std::fs::write(&dest, content).is_ok() {
            changed.push(dest.display().to_string());
        }
    }
    changed
}

fn commands_dir(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".claude").join("commands").join("hive")
}

/// Remove the AutoLaunch script of the retired iTerm2 Toolbelt sidebar, if an
/// older hive left one. The terminal sidebar (`hive sidebar`) replaced it; the
/// script would keep registering a panel that now loads the phone dashboard at
/// sidebar width. hive wrote the file under this fixed name, so it is safe to
/// remove unprompted. iTerm has no API to unregister a tool, so the empty
/// "hive" entry in its Toolbelt list is the one thing left to untick by hand.
///
/// Returns the path removed, or `None` when there was nothing to do.
fn remove_legacy_iterm_sidebar(home: &std::path::Path) -> Option<std::path::PathBuf> {
    let path = home
        .join("Library")
        .join("Application Support")
        .join("iTerm2")
        .join("Scripts")
        .join("AutoLaunch")
        .join("hive_sidebar.py");
    std::fs::remove_file(&path).ok().map(|_| path)
}

/// Check if a hook command belongs to hive
pub(crate) fn is_hive_hook_command(cmd: &str) -> bool {
    let is_hive_event = cmd.ends_with(" hook Stop")
        || cmd.ends_with(" hook PreToolUse")
        || cmd.ends_with(" hook PostToolUse")
        || cmd.ends_with(" hook UserPromptSubmit")
        || cmd.ends_with(" hook PermissionRequest")
        || cmd.ends_with(" hook Notification")
        || cmd.ends_with(" hook SessionEnd")
        || cmd.ends_with(" hook SessionStart");
    is_hive_event && (cmd.contains("/hive hook ") || cmd.starts_with("hive hook "))
}

/// Check whether `cmd` is available on PATH.
fn has_command(cmd: &str) -> bool {
    std::process::Command::new("which")
        .arg(cmd)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Warn about missing external dependencies. Setup is safe to run
/// without them (it's idempotent; the user can install and re-run),
/// but we want them to see the problem now rather than discover it
/// later when tmux keybindings silently no-op or no hooks ever fire.
fn warn_missing_deps() {
    let tmux_ok = has_command("tmux");
    let claude_ok = has_command("claude");
    if tmux_ok && claude_ok {
        return;
    }
    println!("Warning: some required tools are missing from PATH.");
    if !tmux_ok {
        println!(
            "  tmux not found — install with `brew install tmux` (hive uses tmux for sessions)."
        );
    }
    if !claude_ok {
        println!(
            "  claude CLI not found — see https://docs.claude.com/en/docs/claude-code/overview"
        );
    }
    println!("Setup will continue, but these need to be installed before hive works end-to-end.");
    println!();
}

/// Read a Y/n answer from stdin, or auto-accept when `yes` is set.
/// The caller is expected to have already printed the question + `[Y/n] `.
fn read_yn(yes: bool) -> Result<bool> {
    if yes {
        println!("[auto-yes]");
        return Ok(true);
    }
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let input = input.trim().to_lowercase();
    Ok(input.is_empty() || input == "y" || input == "yes")
}

/// Parse ~/.claude/settings.json as JSON. If the file is malformed, move
/// it aside to `.bak.malformed.<timestamp>` and return a user-facing error
/// that points at the backup — never silently corrupts user state.
fn load_settings(path: &std::path::Path) -> Result<serde_json::Value> {
    use std::fs;

    if !path.exists() {
        return Ok(serde_json::json!({}));
    }
    let content = fs::read_to_string(path)?;
    match serde_json::from_str(&content) {
        Ok(v) => Ok(v),
        Err(e) => {
            let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
            let backup = path.with_extension(format!("json.bak.malformed.{}", ts));
            fs::rename(path, &backup)?;
            bail!(
                "settings.json was malformed ({}). Backed up to {}. Re-run `hive setup` to write a clean one.",
                e,
                backup.display()
            );
        }
    }
}

/// Write settings.json atomically (write `.tmp`, rename). Creates a
/// sibling `.bak` of the prior contents if the file existed.
fn save_settings(path: &std::path::Path, settings: &serde_json::Value) -> Result<()> {
    use std::fs;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.exists() {
        let backup = path.with_extension("json.bak");
        fs::copy(path, &backup)?;
    }
    let tmp = path.with_extension("json.tmp");
    let content = serde_json::to_string_pretty(settings)?;
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// A tmux key of links to conversations.
struct LinkKey {
    table: &'static str,
    key: String,
    /// The hive command it runs, which is how a binding is known as ours.
    verb: &'static str,
    command: String,
}

/// The click, with and without modifiers, and the way back (docs/links.md).
///
/// **The click is the release of the button**, not the press: a drag ends in another event,
/// so text that starts on a link is still selected, and the release never lands in the
/// window that the click opens.
///
/// **The program in the pane doesn't get that release.** In Ghostty, Claude opens a link that is
/// clicked, and with Option or Ctrl in any terminal: the click would do two things. It still gets
/// the press, which a selection needs, and both halves of every other click.
///
/// Only an address that matches [`tmux_pattern`](crate::common::links::tmux_pattern), which
/// has no character a shell acts on, gets into the command.
fn link_keys(binary: &str, port: u16) -> Vec<LinkKey> {
    let pattern = crate::common::links::tmux_pattern(port);
    let click = |modifiers: &str| LinkKey {
        table: "root",
        key: format!("{modifiers}MouseUp1Pane"),
        verb: "link-click",
        command: format!(
            "if-shell -F '#{{m|r:{pattern},#{{mouse_hyperlink}}}}' \
             {{ run-shell -b \"'{binary}' link-click --client '#{{client_tty}}' \
             '#{{mouse_hyperlink}}'\" }} {{ send-keys -M }}"
        ),
    };
    let modifiers = ["", "C-", "M-", "S-", "C-M-", "C-S-", "M-S-", "C-M-S-"];
    let mut keys: Vec<LinkKey> = modifiers.into_iter().map(click).collect();
    keys.push(LinkKey {
        table: "prefix",
        key: "b".into(),
        verb: "link-back",
        command: format!("run-shell -b \"'{binary}' link-back --client '#{{client_tty}}'\""),
    });
    keys
}

impl LinkKey {
    /// What `keys` (`tmux list-keys`) has on it, whatever the path of the binary in there.
    fn state(&self, keys: &str) -> KeyState {
        let bound = keys.lines().find(|line| {
            let mut words = line.split_whitespace().skip_while(|w| *w != "-T").skip(1);
            words.next() == Some(self.table) && words.next() == Some(&self.key)
        });
        let Some(line) = bound else {
            return KeyState::Free;
        };
        match line.split_once(self.verb) {
            // The first form of the click passed the release on before it ran hive.
            Some((before, _)) if before.contains("send-keys") => KeyState::Old,
            Some(_) => KeyState::Ours,
            None => KeyState::Taken,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyState {
    Free,
    Ours,
    Old,
    Taken,
}

/// The link keys as `hive setup` leaves them: in a file of its own, which `~/.tmux.conf` reads, so
/// that a later version can change them. The first version had the person paste them there.
struct LinkSetup {
    file: std::path::PathBuf,
    text: String,
    tmux_conf: std::path::PathBuf,
    /// What is wrong, for the status; empty when all is in place.
    todo: Vec<&'static str>,
    /// Keys that do something else here, and keep doing it.
    taken: Vec<String>,
}

impl LinkSetup {
    /// `live`: what `tmux list-keys` says. Without a server tmux starts one to answer, which reads
    /// `~/.tmux.conf`, so the person's own keys are in it either way.
    fn look(binary: &str, port: u16, home: &std::path::Path, live: &str) -> LinkSetup {
        let file = links_file(home);
        let tmux_conf = home.join(".tmux.conf");
        let mut text = String::from(
            "# Links to conversations (hive, docs/links.md): a click goes there, prefix+b comes\n\
             # back. Written by `hive setup`.\n",
        );
        let (mut old, mut free) = (false, false);
        let mut taken = Vec::new();
        for k in link_keys(binary, port) {
            match k.state(live) {
                KeyState::Taken => {
                    let prefix = if k.table == "prefix" { "prefix+" } else { "" };
                    taken.push(format!("{prefix}{}", k.key));
                    continue;
                }
                KeyState::Old => old = true,
                KeyState::Free => free = true,
                KeyState::Ours => {}
            }
            text.push_str(&format!(
                "bind-key -T {} {} {}\n",
                k.table, k.key, k.command
            ));
        }
        // One that can't be read is an error where it would be changed.
        let conf = std::fs::read_to_string(&tmux_conf).unwrap_or_default();
        let mut todo = Vec::new();
        if old || conf.lines().any(is_pasted_link_key) {
            todo.push("an older version of them to replace");
        } else if free {
            todo.push("not in the running tmux");
        }
        if !conf.lines().any(|l| reads_links(l, &file)) {
            todo.push("not in ~/.tmux.conf");
        }
        if std::fs::read_to_string(&file).ok().as_deref() != Some(&text) {
            todo.push("their file is not up to date");
        }
        LinkSetup {
            file,
            text,
            tmux_conf,
            todo,
            taken,
        }
    }

    fn apply(&self) -> Result<()> {
        use std::fs;
        // First of all: one that can't be read is left as it is, and so is everything else.
        let conf = read_conf(&self.tmux_conf)?;
        if let Some(dir) = self.file.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&self.file, &self.text)
            .with_context(|| format!("{} can't be written", self.file.display()))?;
        let with = conf_with_links(&conf, &self.file);
        if with != conf {
            // Written through, not renamed over: it may be a link into a folder of dotfiles.
            fs::write(&self.tmux_conf, with)
                .with_context(|| format!("{} can't be written", self.tmux_conf.display()))?;
        }
        let out = crate::common::tmux::command()
            .arg("source-file")
            .arg(&self.file)
            .output()?;
        let why = String::from_utf8_lossy(&out.stderr);
        let no_server = ["no server running", "error connecting"];
        let when = if out.status.success() {
            "active now"
        } else if no_server.iter().any(|w| why.contains(w)) {
            "from the next tmux start"
        } else {
            bail!("the running tmux did not take them: {}", why.trim());
        };
        println!(
            "Link keys installed: {when}, and {} reads {}.",
            self.tmux_conf.display(),
            self.file.display()
        );
        Ok(())
    }
}

fn links_file(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".hive").join("link-keys.tmux")
}

/// The text of `~/.tmux.conf`, empty when there is none. An error for one that can't be read,
/// or isn't text: saved over, its content would be lost.
fn read_conf(path: &std::path::Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => bail!("{} can't be read: {e}", path.display()),
    }
}

/// Is this line of `~/.tmux.conf` the one that reads the link keys? A comment is not, nor is a
/// file of that name elsewhere.
fn reads_links(line: &str, file: &std::path::Path) -> bool {
    let Some((command, path)) = line.trim().split_once(char::is_whitespace) else {
        return false;
    };
    let path = path.trim().trim_matches(['\'', '"']);
    let ours = [
        file.display().to_string(),
        "~/.hive/link-keys.tmux".to_string(),
        "$HOME/.hive/link-keys.tmux".to_string(),
    ];
    matches!(command, "source-file" | "source") && ours.iter().any(|o| o == path)
}

/// A line of `~/.tmux.conf` that is one of the two that the first version had pasted there, as it
/// printed them. One with another key or more in it is the person's own.
fn is_pasted_link_key(line: &str) -> bool {
    let words: Vec<&str> = line.split_whitespace().collect();
    let line = words.join(" ");
    let is = |start: &str, verb: &str, end: &str| {
        let verb = format!("hive' {verb} --client '#{{client_tty}}'");
        line.starts_with(start) && line.contains(&verb) && line.ends_with(end)
    };
    is(
        "bind-key -n MouseUp1Pane if-shell -F '#{m|r:^http://localhost:",
        "link-click",
        "'#{mouse_hyperlink}'\" } { send-keys -M }",
    ) || is(
        "bind-key b run-shell -b \"'",
        "link-back",
        "link-back --client '#{client_tty}'\"",
    )
}

/// What stands above the line that reads the link keys, where setup adds it.
const LINKS_COMMENT: &str = "# hive links to conversations (managed by `hive setup`)";

/// `conf` with one line that reads `file`, in the place of the pasted keys when there are some.
fn conf_with_links(conf: &str, file: &std::path::Path) -> String {
    let source = format!(
        "source-file {}\n",
        crate::common::tmux::sh_quote(&file.to_string_lossy())
    );
    let mut there = conf.lines().any(|l| reads_links(l, file));
    let mut out = String::with_capacity(conf.len() + source.len() + 80);
    for line in conf.split_inclusive('\n') {
        if !is_pasted_link_key(line) {
            out.push_str(line);
        } else if !there {
            there = true;
            out.push_str(&source);
        }
    }
    if !there {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!("\n{LINKS_COMMENT}\n{source}"));
    }
    out
}

/// `conf` without what setup, or the first version's advice, put there for the links.
fn conf_without_links(conf: &str, file: &std::path::Path) -> String {
    conf.replace(&format!("\n{LINKS_COMMENT}\n"), "")
        .split_inclusive('\n')
        .filter(|l| !is_pasted_link_key(l) && !reads_links(l, file))
        .collect()
}

/// The tmux focus/blur hooks that feed the activity log. Sourced from a generated file so the
/// nested `run-shell` quoting (single-quoted `#{format}` args) survives `~/.tmux.conf`; the
/// brace form `{ … }` avoids escaping the double-quoted shell command. Fires `hive event`.
fn focus_hooks_conf(binary_str: &str) -> String {
    let template = r#"# hive focus/blur hooks — feed the session activity log. Managed by `hive setup`.
# Persist across tmux restarts by adding to ~/.tmux.conf:  source-file ~/.hive/focus-hooks.tmux
set -g focus-events on
set-hook -g client-session-changed { run-shell -b "'BIN' event focus '#{session_name}' '#{window_index}'" }
set-hook -g after-select-window { run-shell -b "'BIN' event focus '#{session_name}' '#{window_index}'" }
set-hook -g client-attached { run-shell -b "'BIN' event focus '#{session_name}' '#{window_index}'" }
set-hook -g client-focus-in { run-shell -b "'BIN' event focus '#{session_name}' '#{window_index}'" }
set-hook -g client-detached { run-shell -b "'BIN' event blur" }
set-hook -g client-focus-out { run-shell -b "'BIN' event blur" }
"#;
    template.replace("BIN", binary_str)
}

/// Distinctive substring marking hive's `~/.tmux.conf` source-file line.
const TMUX_CONF_MARKER: &str = "focus-hooks.tmux";

/// Outcome of ensuring the source-file line is present in `~/.tmux.conf`.
enum ConfStatus {
    Present,
    Added,
    Failed,
}

/// Ensure `~/.tmux.conf` contains a line matching `marker`; append `block` if missing. Creates
/// the file if absent. Preserves existing content.
fn ensure_line_in_file(path: &std::path::Path, marker: &str, block: &str) -> ConfStatus {
    use std::fs;
    // One that can't be read, or isn't text, is not an empty one to write anew.
    let Ok(existing) = read_conf(path) else {
        return ConfStatus::Failed;
    };
    if existing.contains(marker) {
        return ConfStatus::Present;
    }
    let mut updated = existing;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(block);
    match fs::write(path, updated) {
        Ok(_) => ConfStatus::Added,
        Err(_) => ConfStatus::Failed,
    }
}

/// Write `~/.hive/focus-hooks.tmux`, make `~/.tmux.conf` `source-file` it (so the hooks survive
/// tmux/machine restarts), and source it into the running server. Fully idempotent — safe to
/// run on every `hive setup`. Prints a status line.
fn ensure_tmux_focus_hooks(binary_str: &str, home: &std::path::Path) {
    use std::fs;
    let conf_path = home.join(".hive").join("focus-hooks.tmux");
    let desired = focus_hooks_conf(binary_str);
    if !fs::read_to_string(&conf_path)
        .map(|c| c == desired)
        .unwrap_or(false)
    {
        if let Some(parent) = conf_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&conf_path, &desired);
    }

    // Persistence: make ~/.tmux.conf source the hook file on every tmux server start.
    let tmux_conf = home.join(".tmux.conf");
    let block = format!(
        "\n# hive activity tracking — focus/blur hooks (managed by `hive setup`)\nsource-file {}\n",
        conf_path.display()
    );
    let persisted = ensure_line_in_file(&tmux_conf, TMUX_CONF_MARKER, &block);

    // Apply to the running server immediately.
    let live = crate::common::tmux::command()
        .args(["source-file", &conf_path.to_string_lossy()])
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    let when = if live {
        "active now"
    } else {
        "applies on next tmux start"
    };
    match persisted {
        ConfStatus::Present => {
            println!("  [ok]      tmux focus hooks ({when}; persisted in ~/.tmux.conf)")
        }
        ConfStatus::Added => {
            println!("  [set]     tmux focus hooks ({when}; added source-file to ~/.tmux.conf)")
        }
        ConfStatus::Failed => println!(
            "  [warn]    tmux focus hooks {when}, but couldn't update ~/.tmux.conf — add \
             `source-file {}` manually",
            conf_path.display()
        ),
    }
}

/// Setup hooks in ~/.claude/settings.json
pub fn run_setup(yes: bool) -> Result<()> {
    use std::fs;

    warn_missing_deps();

    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("Cannot find home directory"))?;
    let settings_path = home.join(".claude").join("settings.json");

    // Find the binary path: prefer installed location, fall back to current exe
    let installed_path = home.join(".local").join("bin").join("hive");
    let binary_path = if installed_path.exists() {
        installed_path
    } else {
        std::env::current_exe().unwrap_or_else(|_| installed_path.clone())
    };

    let binary_str = binary_path.to_string_lossy();

    // Read existing settings (malformed files are safely moved aside).
    let settings = load_settings(&settings_path)?;

    let hook_events = [
        "Stop",
        "PreToolUse",
        "PostToolUse",
        "UserPromptSubmit",
        "PermissionRequest",
        "SessionEnd",
        "SessionStart",
    ];

    // Check which hooks are already installed (with correct binary path)
    let mut hooks_missing: Vec<&str> = Vec::new();
    let mut hooks_stale: Vec<&str> = Vec::new(); // installed but wrong binary path
    let mut hooks_ok: Vec<&str> = Vec::new();

    if let Some(hooks_obj) = settings.get("hooks").and_then(|h| h.as_object()) {
        for event in &hook_events {
            let expected_cmd = format!("{} hook {}", binary_str, event);
            let mut found_exact = false;
            let mut found_other_hive = false;

            if let Some(groups) = hooks_obj.get(*event).and_then(|g| g.as_array()) {
                for group in groups {
                    if let Some(hooks) = group.get("hooks").and_then(|h| h.as_array()) {
                        for hook in hooks {
                            if let Some(cmd) = hook.get("command").and_then(|c| c.as_str()) {
                                if cmd == expected_cmd {
                                    found_exact = true;
                                } else if is_hive_hook_command(cmd) {
                                    found_other_hive = true;
                                }
                            }
                        }
                    }
                }
            }

            if found_exact {
                hooks_ok.push(event);
            } else if found_other_hive {
                hooks_stale.push(event);
            } else {
                hooks_missing.push(event);
            }
        }
    } else {
        hooks_missing.extend_from_slice(&hook_events);
    }

    // Check tmux keybindings
    let tmux_keys = crate::common::tmux::command()
        .args(["list-keys"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();

    let tmux_s_bound = tmux_keys
        .lines()
        .any(|line| line.contains("prefix") && line.contains(" s ") && line.contains("hive"));
    let tmux_d_bound = tmux_keys.lines().any(|line| {
        line.contains("prefix")
            && line.contains(" d ")
            && line.contains("hive")
            && line.contains("--detail")
    });
    let tmux_a_bound = tmux_keys.lines().any(|line| {
        line.contains("prefix")
            && line.contains(" a ")
            && line.contains("hive")
            && line.contains("--project-detail")
    });
    // The cycle bindings require `--pane` so stale, pre-`--pane` bindings are
    // treated as unbound and get upgraded on the next `hive setup`.
    let tmux_cn_bound = tmux_keys.lines().any(|line| {
        line.contains("C-n")
            && line.contains("hive")
            && line.contains("cycle-next")
            && line.contains("--pane")
    });
    let tmux_cp_bound = tmux_keys.lines().any(|line| {
        line.contains("C-p")
            && line.contains("hive")
            && line.contains("cycle-prev")
            && line.contains("--pane")
    });
    let tmux_wn_bound = tmux_keys.lines().any(|line| {
        line.contains("C-\\")
            && line.contains("hive")
            && line.contains("window-next")
            && line.contains("--pane")
    });
    let tmux_cf_bound = tmux_keys.lines().any(|line| {
        line.contains("C-g")
            && line.contains("hive")
            && line.contains("cycle-free")
            && line.contains("--pane")
    });

    // Links to conversations (docs/links.md). A key that something else uses is left alone.
    let live = crate::common::tmux::command().arg("list-keys").output();
    let live = live.ok().filter(|o| o.status.success());
    let links = live.map(|o| {
        let port = crate::common::config::HiveConfig::load().web.port;
        let keys = String::from_utf8_lossy(&o.stdout);
        LinkSetup::look(&binary_str, port, &home, &keys)
    });
    let links_todo = links.as_ref().filter(|l| !l.todo.is_empty());

    // Report status
    println!("hive setup status:");
    println!();

    // tmux focus/blur hooks (activity tracking) — self-contained + idempotent, so it runs
    // regardless of the hook/keybinding flow below (and even on the "already set up" path).
    ensure_tmux_focus_hooks(&binary_str, &home);

    if !hooks_ok.is_empty() {
        for event in &hooks_ok {
            println!("  [ok]      {} hook", event);
        }
    }
    if !hooks_stale.is_empty() {
        for event in &hooks_stale {
            println!("  [update]  {} hook (different binary path)", event);
        }
    }
    if !hooks_missing.is_empty() {
        for event in &hooks_missing {
            println!("  [missing] {} hook", event);
        }
    }

    if tmux_s_bound {
        println!("  [ok]      tmux prefix+s keybinding (conversations list)");
    } else {
        println!("  [missing] tmux prefix+s keybinding (conversations list)");
    }
    if tmux_d_bound {
        println!("  [ok]      tmux prefix+d keybinding (conversations detail)");
    } else {
        println!("  [missing] tmux prefix+d keybinding (conversations detail)");
    }
    if tmux_a_bound {
        println!("  [ok]      tmux prefix+a keybinding (project detail)");
    } else {
        println!("  [missing] tmux prefix+a keybinding (project detail)");
    }
    if tmux_cn_bound {
        println!("  [ok]      tmux Ctrl+n keybinding (cycle next)");
    } else {
        println!("  [missing] tmux Ctrl+n keybinding (cycle next)");
    }
    if tmux_cp_bound {
        println!("  [ok]      tmux Ctrl+p keybinding (cycle prev)");
    } else {
        println!("  [missing] tmux Ctrl+p keybinding (cycle prev)");
    }
    if tmux_wn_bound {
        println!("  [ok]      tmux Ctrl+\\ keybinding (window next)");
    } else {
        println!("  [missing] tmux Ctrl+\\ keybinding (window next)");
    }
    if tmux_cf_bound {
        println!("  [ok]      tmux Ctrl+g keybinding (cycle free)");
    } else {
        println!("  [missing] tmux Ctrl+g keybinding (cycle free)");
    }
    match (&links, links_todo) {
        (None, _) => println!(
            "  [skipped] tmux keys of links to conversations: tmux can't list its keys, so which \
             are free is not known"
        ),
        (_, None) => println!("  [ok]      tmux keys of links to conversations (click, prefix+b)"),
        (_, Some(l)) => println!(
            "  [missing] tmux keys of links to conversations (click, prefix+b): {}",
            l.todo.join(", ")
        ),
    }
    for key in links.iter().flat_map(|l| &l.taken) {
        println!("  [skipped] tmux {key}: it does something else here, not links");
    }

    // Ghostty: read, never written (see common::ghostty). The sidebar workflow is optional, so
    // an unset line is a `[hint]` and never keeps setup from finishing.
    let ghostty_report = if ghostty::installed(&home) {
        let (config, path) = ghostty::read_config(&home);
        let inspection = ghostty::inspect(&config, &ghostty::hive_root_keys(&tmux_keys));
        for (ok, what) in [
            (
                inspection.launches_sidebar,
                "first window opens tmux + the sidebar (initial-command)",
            ),
            (
                inspection.sidebar_undimmed,
                "sidebar split stays undimmed (unfocused-split-opacity = 1)",
            ),
        ] {
            let tag = if ok { "[ok]      " } else { "[hint]    " };
            println!("  {tag}Ghostty: {what}");
        }
        Some((inspection, path))
    } else {
        None
    };

    // Check janus-wt-portal agent
    let agent_dest = home
        .join(".claude")
        .join("agents")
        .join("janus-wt-portal.md");
    let agent_status = if agent_dest.exists() {
        let existing = fs::read_to_string(&agent_dest).unwrap_or_default();
        if existing == JANUS_AGENT_CONTENT {
            "ok"
        } else {
            "update"
        }
    } else {
        "missing"
    };

    // Runs before the "already set up" early return, so it always happens once.
    for path in install_modes(&home) {
        println!("  [update]  mode protocol {path}");
    }
    if let Some(path) = remove_legacy_iterm_sidebar(&home) {
        println!("  [removed] retired iTerm2 sidebar script {:?}", path);
        println!("            (untick 'hive' in iTerm's Toolbelt list if you ever open it)");
    }

    match agent_status {
        "ok" => println!("  [ok]      janus-wt-portal agent"),
        "update" => println!("  [update]  janus-wt-portal agent (content differs)"),
        _ => println!("  [missing] janus-wt-portal agent"),
    }

    // Check the bundled /hive:* commands
    let mut cmds_to_install: Vec<(&str, &str)> = Vec::new();
    for &(file, content) in BUNDLED_COMMANDS {
        let dest = commands_dir(&home).join(file);
        let name = file.trim_end_matches(".md");
        if !dest.exists() {
            println!("  [missing] /hive:{name} command");
        } else if fs::read_to_string(&dest).unwrap_or_default() != content {
            println!("  [update]  /hive:{name} command (content differs)");
        } else {
            println!("  [ok]      /hive:{name} command");
            continue;
        }
        cmds_to_install.push((file, content));
    }

    // Before the "already set up" early return, so the lines show on every run that needs them.
    if let Some((inspection, path)) = &ghostty_report {
        if !inspection.essentials_ok() {
            println!();
            println!(
                "Ghostty config: hive reads it and never writes it. Add this to {}:",
                path.display()
            );
            println!();
            for line in ghostty::snippet(&binary_str, inspection).lines() {
                if line.is_empty() {
                    println!();
                } else {
                    println!("  {line}");
                }
            }
        }
    }

    let needs_hook_changes = !hooks_missing.is_empty() || !hooks_stale.is_empty();
    let all_tmux_bound = tmux_s_bound
        && tmux_d_bound
        && tmux_a_bound
        && tmux_cn_bound
        && tmux_cp_bound
        && tmux_wn_bound
        && tmux_cf_bound;
    let agent_needs_install = agent_status != "ok";
    let cmd_needs_install = !cmds_to_install.is_empty();

    if !needs_hook_changes
        && all_tmux_bound
        && links_todo.is_none()
        && !agent_needs_install
        && !cmd_needs_install
    {
        println!();
        println!("Everything is already set up!");
        return Ok(());
    }

    // Install missing/stale hooks
    if needs_hook_changes {
        let events_to_install: Vec<&str> = hooks_missing
            .iter()
            .chain(hooks_stale.iter())
            .copied()
            .collect();

        println!();
        println!(
            "Install {} hook(s)? Existing hooks for other tools will be preserved.",
            events_to_install.len()
        );
        print!("[Y/n] ");
        std::io::Write::flush(&mut std::io::stdout()).ok();

        if !read_yn(yes)? {
            println!("Skipped hooks.");
        } else {
            let mut settings = settings.clone();
            let needs_matcher = ["PreToolUse", "PostToolUse", "PermissionRequest"];

            let hooks_obj = settings
                .as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("settings.json is not a JSON object"))?
                .entry("hooks")
                .or_insert_with(|| serde_json::json!({}));

            let hooks_map = hooks_obj
                .as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("hooks is not a JSON object"))?;

            for event in &events_to_install {
                let hive_command = format!("{} hook {}", binary_str, event);
                let hive_hook_entry = serde_json::json!({
                    "type": "command",
                    "command": hive_command
                });

                let event_array = hooks_map
                    .entry(event.to_string())
                    .or_insert_with(|| serde_json::json!([]));

                let groups = event_array
                    .as_array_mut()
                    .ok_or_else(|| anyhow::anyhow!("hooks.{} is not an array", event))?;

                // Remove any existing hive hooks from all groups
                for group in groups.iter_mut() {
                    if let Some(hooks_arr) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                        hooks_arr.retain(|h| {
                            h.get("command")
                                .and_then(|c| c.as_str())
                                .map(|c| !is_hive_hook_command(c))
                                .unwrap_or(true)
                        });
                    }
                }

                // Remove empty groups
                groups.retain(|group| {
                    group
                        .get("hooks")
                        .and_then(|h| h.as_array())
                        .map(|a| !a.is_empty())
                        .unwrap_or(true)
                });

                if needs_matcher.contains(event) {
                    let wildcard_group = groups.iter_mut().find(|g| {
                        g.get("matcher")
                            .and_then(|m| m.as_str())
                            .map(|m| m == "*")
                            .unwrap_or(false)
                    });

                    if let Some(group) = wildcard_group {
                        if let Some(hooks_arr) =
                            group.get_mut("hooks").and_then(|h| h.as_array_mut())
                        {
                            hooks_arr.push(hive_hook_entry);
                        }
                    } else {
                        groups.push(serde_json::json!({
                            "matcher": "*",
                            "hooks": [hive_hook_entry]
                        }));
                    }
                } else {
                    let no_matcher_group = groups.iter_mut().find(|g| g.get("matcher").is_none());

                    if let Some(group) = no_matcher_group {
                        if let Some(hooks_arr) =
                            group.get_mut("hooks").and_then(|h| h.as_array_mut())
                        {
                            hooks_arr.push(hive_hook_entry);
                        }
                    } else {
                        groups.push(serde_json::json!({
                            "hooks": [hive_hook_entry]
                        }));
                    }
                }
            }

            save_settings(&settings_path, &settings)?;

            println!("Hooks installed. Restart Claude Code sessions for hooks to take effect.");
        }
    }

    // Install tmux keybindings
    if !all_tmux_bound {
        let tmux_s_cmd = format!("display-popup -E -w 80% -h 70% \"{}\"", binary_str);
        let tmux_d_cmd = format!("display-popup -E -w 80% -h 70% \"{} --detail\"", binary_str);
        let tmux_a_cmd = format!(
            "display-popup -E -w 80% -h 70% \"{} --project-detail\"",
            binary_str
        );
        // `#{pane_id}` is expanded by tmux to the pane that triggered the key, so
        // hive can resolve the real current session/window (a run-shell child can't
        // determine it from the environment — see common::tmux::display_message_for_pane).
        let tmux_cn_cmd = format!(
            "run-shell \"{} cycle-next --pane #{{pane_id}}\"",
            binary_str
        );
        let tmux_cp_cmd = format!(
            "run-shell \"{} cycle-prev --pane #{{pane_id}}\"",
            binary_str
        );
        let tmux_wn_cmd = format!(
            "run-shell \"{} window-next --pane #{{pane_id}}\"",
            binary_str
        );
        let tmux_cf_cmd = format!(
            "run-shell \"{} cycle-free --pane #{{pane_id}}\"",
            binary_str
        );

        let bindings: Vec<(&str, &str, &str, bool)> = vec![
            ("prefix", "s", &tmux_s_cmd, tmux_s_bound),
            ("prefix", "d", &tmux_d_cmd, tmux_d_bound),
            ("prefix", "a", &tmux_a_cmd, tmux_a_bound),
            ("root", "C-n", &tmux_cn_cmd, tmux_cn_bound),
            ("root", "C-p", &tmux_cp_cmd, tmux_cp_bound),
            ("root", "C-\\", &tmux_wn_cmd, tmux_wn_bound),
            ("root", "C-g", &tmux_cf_cmd, tmux_cf_bound),
        ];

        let missing: Vec<_> = bindings.iter().filter(|(_, _, _, bound)| !bound).collect();

        println!();
        println!("Register tmux keybindings?");
        for (table, key, _cmd, _) in &missing {
            let label = if *table == "root" {
                key.to_string()
            } else {
                format!("prefix+{}", key)
            };
            println!("  {} -> hive", label);
        }
        print!("[Y/n] ");
        std::io::Write::flush(&mut std::io::stdout()).ok();

        if read_yn(yes)? {
            let mut registered = Vec::new();
            let mut failed = Vec::new();

            for (table, key, cmd, bound) in &bindings {
                if *bound {
                    continue;
                }
                let args = if *table == "root" {
                    vec!["bind-key", "-n", key, cmd]
                } else {
                    vec!["bind-key", key, cmd]
                };
                // stderr is suppressed because tmux prints "no server
                // running on ..." once per invocation; we surface a
                // single friendly line from the `failed` branch below.
                match crate::common::tmux::command()
                    .args(&args)
                    .stderr(std::process::Stdio::null())
                    .status()
                {
                    Ok(s) if s.success() => registered.push(*key),
                    _ => failed.push(*key),
                }
            }

            if !registered.is_empty() {
                println!("Tmux keybindings registered (current session only).");
            }
            if !failed.is_empty() {
                println!("No running tmux server — keybindings not applied yet.");
            }

            // Always print the tmux.conf snippets for every non-bound
            // key, so the user can paste them into ~/.tmux.conf to
            // persist (or start tmux and re-run `hive setup`).
            let unbound: Vec<_> = bindings.iter().filter(|(_, _, _, b)| !*b).collect();
            if !unbound.is_empty() {
                println!("Add to ~/.tmux.conf to persist:");
                for (table, key, cmd, _) in &unbound {
                    if *table == "root" {
                        println!("  bind-key -n {} {}", key, cmd);
                    } else {
                        println!("  bind-key {} {}", key, cmd);
                    }
                }
            }
        } else {
            println!("Skipped tmux keybindings.");
        }
    }

    if let Some(links) = links_todo {
        println!();
        print!(
            "Install the tmux keys of links to conversations (click, prefix+b)? ~/.tmux.conf gets a \
             line that reads them, in place of older ones. [Y/n] "
        );
        std::io::Write::flush(&mut std::io::stdout()).ok();
        if !read_yn(yes)? {
            println!("Skipped the link keys.");
        } else if let Err(e) = links.apply() {
            println!("The link keys are not all installed: {e:#}");
        }
    }

    // Install janus-wt-portal agent
    if agent_needs_install {
        println!();
        print!("Install janus-wt-portal agent to ~/.claude/agents/? [Y/n] ");
        std::io::Write::flush(&mut std::io::stdout()).ok();

        if read_yn(yes)? {
            if let Some(parent) = agent_dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&agent_dest, JANUS_AGENT_CONTENT)?;
            println!("Agent installed to {:?}", agent_dest);
        } else {
            println!("Skipped agent installation.");
        }
    }

    // Install the bundled /hive:* commands
    if cmd_needs_install {
        println!();
        print!("Install /hive:* commands to ~/.claude/commands/hive/? [Y/n] ");
        std::io::Write::flush(&mut std::io::stdout()).ok();

        if read_yn(yes)? {
            let dir = commands_dir(&home);
            fs::create_dir_all(&dir)?;
            for (file, content) in &cmds_to_install {
                fs::write(dir.join(file), content)?;
                println!("Command installed to {:?}", dir.join(file));
            }
        } else {
            println!("Skipped command installation.");
        }
    }

    println!();
    println!("Setup complete. Try:");
    println!("  hive project add <key> --path <dir>   # register your first project");
    println!("  hive connect <key>                    # launch a tmux session");
    println!("  hive                                  # open the dashboard");

    Ok(())
}

/// Remove hive hooks from ~/.claude/settings.json and related files.
pub fn run_uninstall(yes: bool) -> Result<()> {
    use std::fs;

    let home = dirs::home_dir().ok_or_else(|| anyhow::anyhow!("Cannot find home directory"))?;
    let settings_path = home.join(".claude").join("settings.json");

    // --- Hooks in settings.json ---------------------------------------
    let mut hooks_action = "none"; // "removed" | "none-found" | "file-missing"
    if !settings_path.exists() {
        hooks_action = "file-missing";
        println!(
            "No settings file found at {:?}, skipping hook removal.",
            settings_path
        );
    } else {
        let mut settings = load_settings(&settings_path)?;

        let had_hive_hooks = {
            let mut found: Vec<String> = Vec::new();
            if let Some(map) = settings.get("hooks").and_then(|h| h.as_object()) {
                for (event, groups) in map.iter() {
                    if let Some(arr) = groups.as_array() {
                        for group in arr {
                            if let Some(hooks) = group.get("hooks").and_then(|h| h.as_array()) {
                                for hook in hooks {
                                    if let Some(cmd) = hook.get("command").and_then(|c| c.as_str())
                                    {
                                        if is_hive_hook_command(cmd) {
                                            found.push(event.clone());
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            found.sort();
            found.dedup();
            found
        };

        if had_hive_hooks.is_empty() {
            hooks_action = "none-found";
            println!("No hive hooks found in settings.json.");
        } else {
            println!("Found hive hooks for the following events:");
            for event in &had_hive_hooks {
                println!("  {}", event);
            }
            println!();
            println!("Other hooks will be preserved.");
            print!("Remove hive hooks? [Y/n] ");
            std::io::Write::flush(&mut std::io::stdout()).ok();

            if read_yn(yes)? {
                let hooks_map = settings
                    .get_mut("hooks")
                    .and_then(|h| h.as_object_mut())
                    .expect("checked above");
                for (_event, groups) in hooks_map.iter_mut() {
                    if let Some(arr) = groups.as_array_mut() {
                        for group in arr.iter_mut() {
                            if let Some(hooks_arr) =
                                group.get_mut("hooks").and_then(|h| h.as_array_mut())
                            {
                                hooks_arr.retain(|h| {
                                    h.get("command")
                                        .and_then(|c| c.as_str())
                                        .map(|c| !is_hive_hook_command(c))
                                        .unwrap_or(true)
                                });
                            }
                        }
                        arr.retain(|group| {
                            group
                                .get("hooks")
                                .and_then(|h| h.as_array())
                                .map(|a| !a.is_empty())
                                .unwrap_or(true)
                        });
                    }
                }
                hooks_map
                    .retain(|_, groups| groups.as_array().map(|a| !a.is_empty()).unwrap_or(true));

                save_settings(&settings_path, &settings)?;
                hooks_action = "removed";
                println!("Hive hooks removed from {:?}", settings_path);
            } else {
                println!("Skipped hook removal.");
            }
        }
    }

    // --- Tmux keybindings -------------------------------------------
    println!();
    print!(
        "Unbind tmux keybindings (prefix+s, prefix+d, prefix+a, Ctrl+n, Ctrl+p, Ctrl+\\, Ctrl+g, \
         links: click and prefix+b)? [Y/n] "
    );
    std::io::Write::flush(&mut std::io::stdout()).ok();

    if read_yn(yes)? {
        for key in &["s", "d", "a"] {
            let _ = crate::common::tmux::command()
                .args(["unbind-key", key])
                .stderr(std::process::Stdio::null())
                .status();
        }
        for key in &["C-n", "C-p", "C-\\", "C-g"] {
            let _ = crate::common::tmux::command()
                .args(["unbind-key", "-n", key])
                .stderr(std::process::Stdio::null())
                .status();
        }
        let keys = crate::common::tmux::command()
            .arg("list-keys")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        for k in link_keys("hive", 0) {
            if matches!(k.state(&keys), KeyState::Ours | KeyState::Old) {
                let _ = crate::common::tmux::command()
                    .args(["unbind-key", "-T", k.table, &k.key])
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
        let (file, tmux_conf) = (links_file(&home), home.join(".tmux.conf"));
        let cleaned = read_conf(&tmux_conf).and_then(|conf| {
            let kept = conf_without_links(&conf, &file);
            if kept != conf {
                fs::write(&tmux_conf, kept)?;
            }
            Ok(())
        });
        match cleaned {
            // Nothing reads it any more.
            Ok(()) => drop(fs::remove_file(&file)),
            Err(e) => println!(
                "The link keys stay in {}, and so does {}: {e}",
                tmux_conf.display(),
                file.display()
            ),
        }
        println!("Tmux keybindings unbound (current session only).");
        println!("Remove the others from ~/.tmux.conf manually if present.");
    } else {
        println!("Skipped tmux keybinding removal.");
    }

    // --- Tmux focus hooks (activity tracking) -----------------------
    println!();
    print!("Remove tmux focus/blur hooks (activity tracking)? [Y/n] ");
    std::io::Write::flush(&mut std::io::stdout()).ok();
    if read_yn(yes)? {
        for hook in &[
            "client-session-changed",
            "after-select-window",
            "client-attached",
            "client-focus-in",
            "client-detached",
            "client-focus-out",
        ] {
            let _ = crate::common::tmux::command()
                .args(["set-hook", "-gu", hook])
                .stderr(std::process::Stdio::null())
                .status();
        }
        // Drop the source-file line (and its comment) from ~/.tmux.conf.
        let tmux_conf = home.join(".tmux.conf");
        if let Ok(content) = fs::read_to_string(&tmux_conf) {
            let mut filtered: String = content
                .lines()
                .filter(|l| !l.contains(TMUX_CONF_MARKER) && !l.contains("hive activity tracking"))
                .collect::<Vec<_>>()
                .join("\n");
            if content.ends_with('\n') && !filtered.is_empty() {
                filtered.push('\n');
            }
            let _ = fs::write(&tmux_conf, filtered);
        }
        let _ = fs::remove_file(home.join(".hive").join("focus-hooks.tmux"));
        println!("Tmux focus hooks removed (live hooks, ~/.tmux.conf line, and hook file).");
    } else {
        println!("Skipped focus-hook removal.");
    }

    // --- retired iTerm2 Toolbelt sidebar ----------------------------
    if let Some(path) = remove_legacy_iterm_sidebar(&home) {
        println!();
        println!("Removed retired iTerm2 sidebar script {:?}", path);
    }

    // --- janus-wt-portal agent --------------------------------------
    let agent_path = home
        .join(".claude")
        .join("agents")
        .join("janus-wt-portal.md");
    if agent_path.exists() {
        println!();
        print!("Remove janus-wt-portal agent? [Y/n] ");
        std::io::Write::flush(&mut std::io::stdout()).ok();

        if read_yn(yes)? {
            fs::remove_file(&agent_path)?;
            println!("Removed {:?}", agent_path);
            rmdir_if_empty(agent_path.parent());
        } else {
            println!("Skipped agent removal.");
        }
    }

    // --- /hive:* commands -------------------------------------------
    let installed: Vec<std::path::PathBuf> = BUNDLED_COMMANDS
        .iter()
        .map(|(file, _)| commands_dir(&home).join(file))
        .filter(|p| p.exists())
        .collect();
    if !installed.is_empty() {
        println!();
        print!("Remove /hive:* commands? [Y/n] ");
        std::io::Write::flush(&mut std::io::stdout()).ok();

        if read_yn(yes)? {
            for path in &installed {
                fs::remove_file(path)?;
                println!("Removed {:?}", path);
            }
            rmdir_if_empty(Some(&commands_dir(&home)));
        } else {
            println!("Skipped /hive:* command removal.");
        }
    }

    // --- Completion footer: what was left behind --------------------
    println!();
    println!("Uninstall complete.");
    let hive_dir = home.join(".hive");
    if hive_dir.exists() {
        println!("Your hive data is still at {}", hive_dir.display());
        println!("  Remove it with: rm -rf {}", hive_dir.display());
    }
    if let Ok(exe) = std::env::current_exe() {
        println!("The hive binary is at {}", exe.display());
        println!("  Remove it with: rm {}", exe.display());
    }
    let _ = hooks_action; // marker for future telemetry; kept to avoid unused-variable cleanup churn

    Ok(())
}

/// Remove a directory if it is empty. Ignores all errors (best-effort cleanup).
fn rmdir_if_empty(path: Option<&std::path::Path>) {
    let Some(path) = path else {
        return;
    };
    if let Ok(mut entries) = std::fs::read_dir(path) {
        if entries.next().is_none() {
            let _ = std::fs::remove_dir(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_home() -> std::path::PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("hive-setup-test-{}-{}", std::process::id(), id));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn autolaunch(home: &std::path::Path) -> std::path::PathBuf {
        home.join("Library")
            .join("Application Support")
            .join("iTerm2")
            .join("Scripts")
            .join("AutoLaunch")
    }

    #[test]
    fn a_key_is_known_as_ours_older_or_someone_elses() {
        let keys = link_keys("/x/hive", 8375);
        let (click, back) = (&keys[0], keys.last().unwrap());
        let list = "bind-key    -T prefix       b       send-prefix\n\
                    bind-key -r -T root         C-g     run-shell \"hive cycle-free\"\n\
                    bind-key    -T copy-mode    MouseUp1Pane  select-pane\n";
        assert_eq!(click.state(list), KeyState::Free);
        assert_eq!(back.state(list), KeyState::Taken);
        let ours = format!("bind-key    -T root    MouseUp1Pane   {}\n", click.command);
        assert_eq!(click.state(&ours), KeyState::Ours);
        assert_eq!(
            keys[1].state(&ours),
            KeyState::Free,
            "C- is a key of its own"
        );
        let old = ours.replace("{ run-shell", "{ send-keys -M ; run-shell");
        assert_eq!(click.state(&old), KeyState::Old);
    }

    /// The two lines as the first version printed them.
    const PASTED: &str = "bind-key -n MouseUp1Pane if-shell -F '#{m|r:^http://localhost:[0-9]+/c/[0-9a-fA-F-]+$,#{mouse_hyperlink}}' { send-keys -M ; run-shell -b \"'/x/hive' link-click --client '#{client_tty}' '#{mouse_hyperlink}'\" } { send-keys -M }\n\
        bind-key b run-shell -b \"'/x/hive' link-back --client '#{client_tty}'\"\n";

    #[test]
    fn pasted_link_keys_give_way_to_one_line() {
        let file = std::path::Path::new("/h o/.hive/link-keys.tmux");
        let source = "source-file '/h o/.hive/link-keys.tmux'\n";
        let want = format!("set -g mouse on\n# Links\n{source}bind r x\n");
        let with = |conf: &str| conf_with_links(conf, file);
        assert_eq!(
            with(&format!("set -g mouse on\n# Links\n{PASTED}bind r x\n")),
            want
        );
        assert_eq!(with(&want), want, "a second time changes nothing");
        let added = with("bind r x");
        assert_eq!(added, format!("bind r x\n\n{LINKS_COMMENT}\n{source}"));
        assert_eq!(with(&added), added);
        // And back.
        assert_eq!(conf_without_links(&added, file), "bind r x\n");
        assert_eq!(
            conf_without_links(&want, file),
            "set -g mouse on\n# Links\nbind r x\n"
        );
        assert_eq!(
            conf_without_links(&format!("a\n{PASTED}b\n"), file),
            "a\nb\n"
        );
    }

    #[test]
    fn a_persons_own_lines_are_not_taken_for_hives() {
        let file = std::path::Path::new("/h/.hive/link-keys.tmux");
        let own = [
            // Another key, more in the command, a comment.
            "bind-key B run-shell -b \"'/x/hive' link-back --client '#{client_tty}'\"",
            "bind-key b run-shell -b \"'/x/hive' link-back --client '#{client_tty}'\" \\; refresh",
            "bind-key -n F5 display \"link-click me\"",
            "# source-file /h/.hive/link-keys.tmux",
            "source-file /old/.hive/link-keys.tmux",
            "source-file /h/mine/link-keys.tmux",
        ];
        for line in own {
            assert!(
                !is_pasted_link_key(line) && !reads_links(line, file),
                "{line}"
            );
            let conf = format!("{line}\n");
            assert!(conf_with_links(&conf, file).starts_with(&conf), "{line}");
            assert!(
                conf_with_links(&conf, file).contains("\nsource-file '/h/"),
                "{line}"
            );
            assert_eq!(conf_without_links(&conf, file), conf, "{line}");
        }
        for line in [
            "source-file ~/.hive/link-keys.tmux",
            "  source \"/h/.hive/link-keys.tmux\"",
        ] {
            assert!(reads_links(line, file), "{line}");
        }
    }

    #[test]
    fn legacy_iterm_script_is_removed_once_and_only_that_file() {
        let home = temp_home();
        let dir = autolaunch(&home);
        std::fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join("hive_sidebar.py");
        let other = dir.join("someone_elses.py");
        std::fs::write(&legacy, "# written by an older hive").unwrap();
        std::fs::write(&other, "# not ours").unwrap();

        assert_eq!(remove_legacy_iterm_sidebar(&home), Some(legacy.clone()));
        assert!(!legacy.exists(), "the stale script is gone");
        assert!(other.exists(), "a neighbouring script is never touched");

        // Idempotent: a second sweep has nothing to do and reports so.
        assert_eq!(remove_legacy_iterm_sidebar(&home), None);

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn legacy_sweep_is_a_no_op_without_iterm() {
        let home = temp_home();
        assert_eq!(remove_legacy_iterm_sidebar(&home), None);
        let _ = std::fs::remove_dir_all(&home);
    }
}
