//! Process detection and resource monitoring.

use crate::common::types::ProcessInfo;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;
use sysinfo::{Pid, System};

/// A command spawned by the absolute path PATH gives for `name`.
///
/// On macOS a bare name costs one process per PATH entry tried: `posix_spawnp` calls
/// `posix_spawn` for each directory, and the kernel makes the process before it finds the
/// file missing. With `ps` in the sixth entry one call used six pids. So what runs on a
/// refresh loop goes through here (tmux: `tmux::command`, git: `gitcmd::read_only`).
///
/// Looked up on every call, never cached: it is a few `stat`s against a process, and
/// `hive web` runs for weeks, so a remembered path could outlive the file. Not found: the
/// bare name, as before.
pub fn command(name: &str) -> Command {
    match find_on_path(name) {
        Some(path) => Command::new(path),
        None => Command::new(name),
    }
}

/// The program `name` in the first PATH directory that has it.
pub fn find_on_path(name: &str) -> Option<PathBuf> {
    find_in(&std::env::var_os("PATH")?, name)
}

/// [`find_on_path`] with PATH given. Like the shell it passes over a directory, or a file
/// this user cannot run, of that name. Unlike it, it skips relative entries: the child may
/// be started in another directory.
fn find_in(path: &OsStr, name: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let can_run = |p: &PathBuf| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            // SAFETY: a NUL-terminated string that outlives the call.
            .is_ok_and(|c| unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0)
    };
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|p| p.is_file() && can_run(p))
}

/// Check if a process is Claude Code based on name/command
pub fn is_claude_process(proc: &ProcessInfo) -> bool {
    let name_lower = proc.name.to_lowercase();
    let cmd_lower = proc.command.to_lowercase();

    // Exclude hive itself
    if cmd_lower.contains("hive") && !cmd_lower.contains("hive hook") {
        // Only exclude the hive TUI binary, not "hive hook" subcommand
        if name_lower == "hive" {
            return false;
        }
    }

    // Check for claude in command
    if cmd_lower.contains("claude") {
        return true;
    }

    // Check for version number pattern (e.g., "2.1.20") which is how claude shows in tmux
    if proc
        .name
        .chars()
        .next()
        .map(|c| c.is_ascii_digit())
        .unwrap_or(false)
        && proc.name.contains('.')
        && proc.name.chars().filter(|&c| c == '.').count() >= 1
    {
        return true;
    }

    // Check if it's node running something with claude
    if name_lower == "node" && cmd_lower.contains("claude") {
        return true;
    }

    false
}

/// Build a parent→children PID map by running `ps -eo pid,ppid` once.
/// Used on macOS for accurate parent-child data (sysinfo can report phantom relationships).
/// Build this once per gather pass and reuse via `collect_descendants` to avoid
/// re-spawning `ps` for every pane.
pub fn build_children_map() -> HashMap<u32, Vec<u32>> {
    let output = match command("ps").args(["-eo", "pid,ppid"]).output() {
        Ok(o) if o.status.success() => o,
        _ => return HashMap::new(),
    };

    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            if let (Ok(pid), Ok(ppid)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
                children.entry(ppid).or_default().push(pid);
            }
        }
    }
    children
}

/// Build a pid→full-command-line map via one `ps -axww -o pid=,command=` call.
/// Unlike `sysinfo`'s `cmd()` (empty for Claude on macOS, which is why claude is
/// detected by its version-string process name), `ps` reports the real argv, so
/// this recovers `claude --resume <session_id>` — the per-window conversation id
/// that survives hook-state pruning. `-ww` disables width truncation.
pub fn build_cmdline_map() -> HashMap<u32, String> {
    let output = match command("ps")
        .args(["-axww", "-o", "pid=,command="])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return HashMap::new(),
    };
    let mut map = HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let line = line.trim_start();
        if let Some((pid_str, cmd)) = line.split_once(char::is_whitespace) {
            if let Ok(pid) = pid_str.parse::<u32>() {
                map.insert(pid, cmd.trim().to_string());
            }
        }
    }
    map
}

/// Extract the `--resume <id>` (or `--resume=<id>`) Claude session id from a command
/// line, validated as UUID-shaped. None for `claude -c` / plain `claude` (no id in argv).
///
/// With `--fork-session` the resumed id is the SOURCE, not what this process runs: the
/// id that names it is `--session-id`, and without one it is unknowable from argv
/// (None, so the window falls to the other resolution steps rather than claiming its
/// source — which is still live in its own window).
pub fn parse_resume_id(cmd: &str) -> Option<String> {
    let toks: Vec<&str> = cmd.split_whitespace().collect();
    // A fresh conversation started under a minted id (`hive spawn`) has no `--resume`
    // at all: `--session-id` names it. Whichever of the two comes FIRST decides — the
    // real flags precede the prompt, whose text may mention either.
    let first = toks.iter().find_map(|t| {
        ["--resume", "--session-id"]
            .into_iter()
            .find(|f| t == f || t.strip_prefix(f).is_some_and(|r| r.starts_with('=')))
    });
    let flag = if toks.contains(&"--fork-session") {
        "--session-id"
    } else {
        first.unwrap_or("--resume")
    };
    let eq = format!("{flag}=");
    for (i, t) in toks.iter().enumerate() {
        let id = if let Some(rest) = t.strip_prefix(eq.as_str()) {
            Some(rest.to_string())
        } else if *t == flag {
            toks.get(i + 1).map(|s| s.to_string())
        } else {
            None
        };
        if let Some(id) = id {
            if is_uuidish(&id) {
                return Some(id);
            }
        }
    }
    None
}

/// Extract the session handle from `claude attach <id>` — a viewer onto a background
/// (`claude --bg`) session that runs in a separate, tmux-less process. The handle is
/// Claude's short job id (or a session id / prefix of one), not necessarily a UUID, so
/// it can only be resolved through Claude's own session records
/// (`claude_sessions::resolve_attach`).
pub fn parse_attach_id(cmd: &str) -> Option<String> {
    let mut toks = cmd.split_whitespace();
    let bin = toks.next()?;
    if bin.rsplit('/').next() != Some("claude") {
        return None;
    }
    if toks.next()? != "attach" {
        return None;
    }
    toks.find(|t| !t.starts_with('-')).map(str::to_string)
}

/// Canonical 8-4-4-4-12 hex UUID shape (a Claude session id), so a stray `--resume`
/// argument can't be mistaken for one.
pub fn is_uuidish(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    b.iter().enumerate().all(|(i, &c)| match i {
        8 | 13 | 18 | 23 => c == b'-',
        _ => c.is_ascii_hexdigit(),
    })
}

/// Walk a pre-built children map to collect all descendant PIDs of `parent_pid`.
pub fn collect_descendants(
    children: &HashMap<u32, Vec<u32>>,
    parent_pid: u32,
    descendants: &mut Vec<u32>,
) {
    let mut queue = vec![parent_pid];
    while let Some(pid) = queue.pop() {
        if let Some(kids) = children.get(&pid) {
            for &kid in kids {
                descendants.push(kid);
                queue.push(kid);
            }
        }
    }
}

/// Get process info from sysinfo
pub fn get_process_info(sys: &System, pid: u32) -> Option<ProcessInfo> {
    sys.process(Pid::from_u32(pid)).map(|p| {
        let cmd = p
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join(" ");

        ProcessInfo {
            pid,
            name: p.name().to_string_lossy().to_string(),
            cpu_percent: p.cpu_usage(),
            memory_kb: p.memory() / 1024,
            command: cmd,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_found_like_the_shell_finds_it() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("hive-find-{}", std::process::id()));
        let dir = |n: &str| root.join(n);
        std::fs::create_dir_all(dir("a-directory/tool")).unwrap();
        // 0o611: others may run it, its owner may not. Root may, on Linux.
        for (d, mode) in [
            ("not-executable", 0o644),
            ("not-for-us", 0o611),
            ("first", 0o755),
            ("second", 0o755),
        ] {
            std::fs::create_dir_all(dir(d)).unwrap();
            std::fs::write(dir(d).join("tool"), "").unwrap();
            let perms = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(dir(d).join("tool"), perms).unwrap();
        }
        // SAFETY: no arguments, cannot fail.
        let root_user = unsafe { libc::geteuid() } == 0;
        let path = |dirs: &[&str]| std::env::join_paths(dirs.iter().map(|d| dir(d))).unwrap();
        let all = path(&[
            "missing",
            "a-directory",
            "not-executable",
            if root_user { "missing" } else { "not-for-us" },
            "first",
            "second",
        ]);
        assert_eq!(find_in(&all, "tool"), Some(dir("first").join("tool")));
        // The file went away (an upgrade, an uninstall): the next call finds the other one.
        std::fs::remove_file(dir("first").join("tool")).unwrap();
        assert_eq!(find_in(&all, "tool"), Some(dir("second").join("tool")));
        assert_eq!(
            find_in(&path(&["a-directory", "not-executable"]), "tool"),
            None
        );
        // Unit tests run in the crate root, where `scripts` holds a script that can be run.
        let script = "deploy-homeserver.sh";
        let scripts = std::env::current_dir().unwrap().join("scripts");
        assert_eq!(find_in(OsStr::new("scripts"), script), None);
        assert_eq!(
            find_in(scripts.as_os_str(), script),
            Some(scripts.join(script))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn make_proc(name: &str, command: &str) -> ProcessInfo {
        ProcessInfo {
            pid: 1,
            name: name.to_string(),
            cpu_percent: 0.0,
            memory_kb: 0,
            command: command.to_string(),
        }
    }

    #[test]
    fn test_is_claude_version_pattern() {
        assert!(is_claude_process(&make_proc("2.1.20", "")));
        assert!(is_claude_process(&make_proc("2.1.23", "")));
        assert!(is_claude_process(&make_proc("3.0.0", "")));
    }

    #[test]
    fn test_is_claude_command_contains() {
        assert!(is_claude_process(&make_proc("node", "/path/to/claude")));
        assert!(is_claude_process(&make_proc("node", "claude -c")));
    }

    #[test]
    fn test_parse_attach_id() {
        assert_eq!(
            parse_attach_id("/Users/x/.local/bin/claude attach 897ea620").as_deref(),
            Some("897ea620")
        );
        assert_eq!(parse_attach_id("claude attach").as_deref(), None);
        assert_eq!(parse_attach_id("claude --resume abc").as_deref(), None);
        assert_eq!(parse_attach_id("vim attach foo").as_deref(), None);
    }

    #[test]
    fn test_parse_resume_id() {
        let id = "d67ea1c0-cd45-4c2e-b8f9-d531265e8dac";
        assert_eq!(
            parse_resume_id(&format!("claude --resume {id}")).as_deref(),
            Some(id)
        );
        assert_eq!(
            parse_resume_id(&format!("/usr/bin/claude --resume={id} --foo")).as_deref(),
            Some(id)
        );
        // No id in argv → None (fresh session / continue).
        assert_eq!(parse_resume_id("claude"), None);
        assert_eq!(parse_resume_id("claude -c"), None);
        // A non-UUID resume argument must not be mistaken for a session id.
        assert_eq!(parse_resume_id("claude --resume latest"), None);
        assert_eq!(parse_resume_id("claude --resume"), None);
    }

    #[test]
    fn a_fork_is_named_by_its_session_id_never_by_its_source() {
        let src = "11111111-2222-3333-4444-555555555555";
        let new = "66666666-7777-4888-9999-aaaaaaaaaaaa";
        assert_eq!(
            parse_resume_id(&format!(
                "claude --resume {src} --fork-session --session-id {new} 'hi'"
            ))
            .as_deref(),
            Some(new)
        );
        assert_eq!(
            parse_resume_id(&format!(
                "claude --fork-session --session-id={new} --resume {src}"
            ))
            .as_deref(),
            Some(new)
        );
        // No id given: the fork's id is Claude's choice, so argv can't name it.
        assert_eq!(
            parse_resume_id(&format!("claude --resume {src} --fork-session")),
            None
        );
    }

    #[test]
    fn test_is_not_claude_regular_process() {
        assert!(!is_claude_process(&make_proc("bash", "ls")));
        assert!(!is_claude_process(&make_proc("vim", "vim file.txt")));
    }

    #[test]
    fn test_is_not_claude_hive() {
        // hive itself should not match
        assert!(!is_claude_process(&make_proc("hive", "")));
    }
}
