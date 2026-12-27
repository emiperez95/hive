//! A conversation's mode and what its Claude was told agree, also when the conversation comes
//! out of another one: `hive fork` and `/clear`. The real binary, a private `$HOME` and tmux
//! server (as in `tests/ask.rs`), and a fake `claude` that records how it was started. The
//! hooks get what Claude 2.1.358 sends them, in its order.
//!
//! The fork tests need `tmux` on PATH: skipped with a message without it, a failure in CI.

mod support;

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const OLD: &str = "aaaaaaaa-1111-4111-8111-111111111111";
const NEW: &str = "bbbbbbbb-2222-4222-8222-222222222222";
const MANAGER: &str = "cccccccc-3333-4333-8333-333333333333";
/// The pid of the Claude in the window, as it gives it to its hooks.
const PID: &str = "4242";

struct World {
    root: PathBuf,
    path: String,
}

impl World {
    fn new(tag: &str) -> World {
        // Canonical: a pane's cwd is the resolved path. Short: a socket path is limited.
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-modes-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "home/.hive/cache", "tmux", "one", "two"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let fake = root.join("bin/claude");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\nprintf '%s|%s\\n' \"${{CLAUDE_CONFIG_DIR:-default}}\" \"$*\" >> '{}'\nsleep 600\n",
                root.join("started").display()
            ),
        )
        .unwrap();
        Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
        std::fs::write(
            root.join("home/.hive/projects.toml"),
            format!(
                "[projects.one]\nemoji = \"O\"\nproject_root = \"{r}/one\"\n\n\
                 [projects.two]\nemoji = \"T\"\nproject_root = \"{r}/two\"\n\
                 auth_profile = \"work\"\n",
                r = root.display()
            ),
        )
        .unwrap();
        let path = format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let w = World { root, path };
        // The transcript of OLD, in the project `one`.
        let cwd = w.root.join("one").display().to_string();
        let dir = w
            .root
            .join("home/.claude/projects")
            .join(cwd.replace('/', "-"));
        std::fs::create_dir_all(&dir).unwrap();
        let line = serde_json::json!({
            "type": "user", "cwd": cwd, "sessionId": OLD, "timestamp": "2026-12-27T10:00:00Z",
            "message": { "role": "user", "content": "hi" },
        });
        std::fs::write(dir.join(format!("{OLD}.jsonl")), format!("{line}\n")).unwrap();
        w
    }

    fn cmd(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        c.env("HOME", self.root.join("home"))
            .env("PATH", &self.path)
            .env("SHELL", "/bin/sh")
            .env("TMUX_TMPDIR", self.root.join("tmux"))
            .env("HIVE_NO_NOTIFY", "1")
            .env(
                "LC_ALL",
                if cfg!(target_os = "macos") {
                    "en_US.UTF-8"
                } else {
                    "C.UTF-8"
                },
            )
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CLAUDE_CONFIG_DIR");
        support::isolated(c)
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self
            .cmd(env!("CARGO_BIN_EXE_hive"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "hive {args:?} failed: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// One hook of the Claude with pid `pid`: what it adds to the model's context.
    fn hook_of(&self, pid: Option<&str>, event: &str, id: &str, more: (&str, &str)) -> String {
        let mut c = self.cmd(env!("CARGO_BIN_EXE_hive"));
        if let Some(pid) = pid {
            c.env("CLAUDE_PID", pid);
        }
        let mut c = c
            .args(["hook", event])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let line = serde_json::json!({
            "session_id": id, "cwd": self.root.join("one"), "hook_event_name": event,
            more.0: more.1,
        });
        writeln!(c.stdin.take().unwrap(), "{line}").unwrap();
        let out = c.wait_with_output().unwrap();
        assert!(out.status.success());
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        if said.trim().is_empty() {
            return String::new();
        }
        let v: serde_json::Value = serde_json::from_str(&said).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], event);
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn prompt(&self, id: &str) -> String {
        self.hook_of(Some(PID), "UserPromptSubmit", id, ("prompt", "go on"))
    }

    /// `/clear` in the window of `from`, which goes on as `to`.
    fn clear(&self, from: &str, to: &str) -> String {
        self.hook_of(Some(PID), "SessionEnd", from, ("reason", "clear"));
        self.hook_of(Some(PID), "SessionStart", to, ("source", "clear"))
    }

    fn overlay(&self, id: &str) -> serde_json::Value {
        let file = self.root.join("home/.hive/cache/conversations.json");
        let all: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(file).unwrap_or("{}".into())).unwrap();
        all["conversations"][id].clone()
    }

    /// OLD in `mode`, and told so.
    fn told(&self, mode: &str) {
        self.ok(&["mode", mode, "--id", OLD]);
        assert!(self.prompt(OLD).contains(&format!("{mode} mode is ON")));
    }

    /// Mark OLD as a child of MANAGER, as `hive spawn` does.
    fn spawned_by_a_manager(&self) {
        let file = self.root.join("home/.hive/cache/conversations.json");
        let text = std::fs::read_to_string(&file).unwrap();
        let mut all: serde_json::Value = serde_json::from_str(&text).unwrap();
        all["conversations"][OLD]["reports_to"] = MANAGER.into();
        std::fs::write(file, all.to_string()).unwrap();
    }

    /// Fork OLD: the profile and the command line of the Claude that was started.
    fn fork(&self, args: &[&str]) -> (String, String) {
        let before = self.started().len();
        self.ok(&[&["fork", "--id", OLD], args].concat());
        let t = Instant::now();
        loop {
            if let Some(l) = self.started().get(before) {
                let (profile, line) = l.split_once('|').unwrap();
                return (profile.to_string(), line.to_string());
            }
            assert!(t.elapsed() < Duration::from_secs(30), "no fork started");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn started(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.root.join("started")).unwrap_or_default();
        log.lines().map(str::to_string).collect()
    }
}

impl Drop for World {
    fn drop(&mut self) {
        support::kill_server(&self.root.join("tmux"));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Skips where tmux is missing, and fails there in CI.
fn no_tmux() -> bool {
    let missing = Command::new("tmux").arg("-V").output().is_err();
    if missing {
        assert!(std::env::var_os("CI").is_none(), "tmux is not installed");
        eprintln!("skipped: tmux is not installed");
    }
    missing
}

/// The id in `--session-id <id>`.
fn new_id(line: &str) -> &str {
    let mut words = line.split_whitespace().skip_while(|w| *w != "--session-id");
    words.nth(1).unwrap()
}

#[test]
fn a_fork_has_no_mode_and_its_first_message_says_so() {
    if no_tmux() {
        return;
    }
    let w = World::new("fork");
    // Nothing to say when the source never had one.
    let (_, line) = w.fork(&[]);
    assert!(line.contains("You are a fork of conversation aaaaaaaa"));
    assert!(!line.contains("mode"), "{line}");

    w.told("orchestrator");
    // Beside it, and in a project under another profile.
    for (args, profile) in [(&[][..], "default"), (&["--to", "two"][..], ".claude-work")] {
        let (ran_as, line) = w.fork(args);
        assert!(ran_as.ends_with(profile), "{ran_as}");
        assert!(
            line.contains("The original's orchestrator mode is off in this fork"),
            "{line}"
        );
        // hive agrees: no mode, so no reminder either.
        let id = new_id(&line);
        assert_eq!(w.overlay(id)["forked_from"], OLD);
        assert!(w.overlay(id).get("mode").is_none());
        assert_eq!(w.prompt(id), "");
        // One set on the fork afterwards comes whole.
        w.ok(&["mode", "orchestrator", "--id", id]);
        assert!(w.prompt(id).contains("orchestrator mode is ON"));
    }
    assert_eq!(w.overlay(OLD)["mode"], "orchestrator");

    // Turned off in the source, which was not told yet: the protocol is still in the copy.
    w.ok(&["mode", "off", "--id", OLD]);
    let (_, line) = w.fork(&[]);
    assert!(line.contains("orchestrator mode is off in this fork"));
    // Told: the copy says it is off by itself.
    assert!(w.prompt(OLD).contains("orchestrator mode is off"));
    let (_, line) = w.fork(&[]);
    assert!(!line.contains("mode is off"), "{line}");
}

#[test]
fn a_fork_made_while_the_overlay_cannot_be_read_says_what_it_does_not_know() {
    if no_tmux() {
        return;
    }
    let w = World::new("torn");
    let file = w.root.join("home/.hive/cache/conversations.json");
    std::fs::write(&file, "{ torn").unwrap();
    let (_, line) = w.fork(&[]);
    assert!(line.contains("If the original is in a hive mode, that mode is off in this fork"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ torn");
}

#[test]
fn clear_keeps_the_mode_and_sends_the_whole_protocol() {
    let w = World::new("clear");
    // `orchestrator` is stored under `mode`, `coordinator` under `mode_ext`.
    for (mode, field) in [("orchestrator", "mode"), ("coordinator", "mode_ext")] {
        w.told(mode);
        assert!(w.clear(OLD, NEW).contains(&format!("{mode} mode is ON")));
        assert_eq!(w.overlay(NEW)[field], mode);
        assert_eq!(w.overlay(NEW)["mode_injected"], mode);
        assert!(w.prompt(NEW).contains("keep following its protocol"));
        // The one left behind keeps its own, and gets it back whole when it is resumed.
        assert_eq!(w.overlay(OLD)[field], mode);
        let resumed = w.hook_of(Some(PID), "SessionStart", OLD, ("source", "resume"));
        assert!(resumed.contains(&format!("{mode} mode is ON")));
        w.ok(&["mode", "off", "--id", NEW]);
        assert!(w.prompt(NEW).contains("is off"));
    }
    // Off, told or not, is nothing to keep. The new context has no protocol to call off.
    w.ok(&["mode", "off", "--id", OLD]);
    assert_eq!(w.clear(OLD, NEW), "");
    assert_eq!(w.prompt(NEW), "");
}

/// Not readable while the first hook runs only: nothing is lost. At the second: nothing is
/// carried, and the file stays as it is.
#[test]
fn clear_with_an_overlay_that_cannot_be_read() {
    let w = World::new("cleartorn");
    w.told("orchestrator");
    let file = w.root.join("home/.hive/cache/conversations.json");
    let whole = std::fs::read_to_string(&file).unwrap();
    let end = || w.hook_of(Some(PID), "SessionEnd", OLD, ("reason", "clear"));
    let start = || w.hook_of(Some(PID), "SessionStart", NEW, ("source", "clear"));

    std::fs::write(&file, "{ torn").unwrap();
    end();
    assert_eq!(start(), "");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ torn");

    end();
    std::fs::write(&file, whole).unwrap();
    assert!(start().contains("orchestrator mode is ON"));
}

/// `hive mode` promises a message only when the hook will send one.
#[test]
fn the_command_says_told_at_the_next_prompt_only_when_it_is() {
    let w = World::new("cli");
    let mode = |m: &str| w.ok(&["mode", m, "--id", OLD]).contains("next prompt");
    assert!(mode("ship"));
    assert!(!mode("off"), "never told, so nothing to call off");
    w.told("ship");
    assert!(mode("off"));
    assert!(mode("off"), "still not told");
    assert!(w.prompt(OLD).contains("ship mode is off"));
    assert!(!mode("off"));
}

#[test]
fn a_mode_chosen_after_clear_wins_over_the_one_it_kept() {
    let w = World::new("after");
    w.told("orchestrator");
    w.clear(OLD, NEW);
    w.ok(&["mode", "off", "--id", NEW]);
    assert!(w.prompt(NEW).contains("orchestrator mode is off"));
    assert_eq!(w.prompt(NEW), "");

    const NEXT: &str = "dddddddd-4444-4444-8444-444444444444";
    w.clear(OLD, NEXT);
    w.ok(&["mode", "discuss", "--id", NEXT]);
    assert!(w.prompt(NEXT).contains("discuss mode is ON"));

    // Also one that is there before the hook of the new conversation runs.
    const EARLY: &str = "eeeeeeee-5555-4555-8555-555555555555";
    w.ok(&["mode", "ship", "--id", EARLY]);
    assert!(w.clear(OLD, EARLY).contains("ship mode is ON"));
}

/// Its brief is gone with the context, and its manager waits for the old id.
#[test]
fn a_child_does_not_take_its_job_through_clear() {
    let w = World::new("child");
    w.told("ship");
    assert!(w.clear(OLD, NEW).contains("ship mode is ON"), "a person's");
    w.ok(&["mode", "off", "--id", NEW]);
    w.prompt(NEW);

    w.spawned_by_a_manager();
    assert_eq!(w.clear(OLD, NEW), "");
    assert_eq!(w.prompt(NEW), "");
    assert_eq!(w.overlay(OLD)["mode"], "ship");
}

#[test]
fn nothing_is_kept_when_it_is_not_certain_what_was_replaced() {
    let w = World::new("unsure");
    w.told("orchestrator");
    let start = |pid| w.hook_of(pid, "SessionStart", NEW, ("source", "clear"));
    let end = |pid, why| w.hook_of(pid, "SessionEnd", OLD, ("reason", why));
    // No `SessionEnd` came first.
    assert_eq!(start(Some(PID)), "");
    // It was no `/clear`.
    end(Some(PID), "other");
    assert_eq!(start(Some(PID)), "");
    // It was another Claude's.
    end(Some("77"), "clear");
    assert_eq!(start(Some(PID)), "");
    // Claude does not say which process it is.
    end(None, "clear");
    assert_eq!(start(None), "");
    // Another `/clear` came in between, from a conversation without a mode.
    end(Some(PID), "clear");
    w.hook_of(Some(PID), "SessionEnd", MANAGER, ("reason", "clear"));
    assert_eq!(start(Some(PID)), "");
    // It is an old one.
    end(Some(PID), "clear");
    let file = w.root.join(format!("home/.hive/cache/cleared/{PID}.json"));
    let old = serde_json::json!({ "from": OLD, "at": 1_000_000_000 });
    std::fs::write(&file, old.to_string()).unwrap();
    assert_eq!(start(Some(PID)), "");
    assert!(!file.exists(), "taken once, whatever comes of it");
    assert!(w.overlay(NEW).is_null());
}
