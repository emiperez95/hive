//! CLI smoke tests — verify the binary parses args correctly and dispatches
//! to the right handler. These test the public contract that users rely on,
//! catching any breakage from file reorganization or refactoring.
//!
//! These tests run the actual compiled binary, so they don't need tmux.
//! They only test commands that are safe to run without side effects.

mod support;

use std::process::Command;
use support::hive_cmd;

// --- Version & Help ---

#[test]
fn version_exits_zero() {
    let output = hive_cmd().arg("--version").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("hive "));
}

#[test]
fn help_exits_zero() {
    let output = hive_cmd().arg("--help").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Interactive Claude Code session dashboard"));
}

#[test]
fn conversations_command_exits_zero() {
    // Read-only registry listing. With an isolated empty HOME there is no state
    // to read, so it must still exit 0 and print its header.
    let home = std::env::temp_dir().join(format!("hive-smoke-sessions-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let output = hive_cmd()
        .arg("conversations")
        .env("HOME", &home)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&home).ok();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("hive conversations —"));
}

#[test]
fn help_lists_all_subcommands() {
    let output = hive_cmd().arg("--help").output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    for cmd in [
        "hook",
        "setup",
        "uninstall",
        "connect",
        "project",
        "todo",
        "wt",
        "spread",
        "collapse",
        "start",
        "web",
        "update",
        "conversations",
    ] {
        assert!(
            stdout.contains(cmd),
            "Missing subcommand '{}' in --help output",
            cmd
        );
    }
}

// --- Subcommand help pages ---

#[test]
fn hook_help_exits_zero() {
    let output = hive_cmd().args(["hook", "--help"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("hook"));
}

#[test]
fn setup_help_exits_zero() {
    let output = hive_cmd().args(["setup", "--help"]).output().unwrap();
    assert!(output.status.success());
}

#[test]
fn project_help_exits_zero() {
    let output = hive_cmd().args(["project", "--help"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for sub in ["add", "remove", "archive", "unarchive", "list"] {
        assert!(stdout.contains(sub), "Missing project subcommand '{}'", sub);
    }
}

#[test]
fn wt_help_exits_zero() {
    let output = hive_cmd().args(["wt", "--help"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for sub in ["new", "delete", "list", "import", "prune"] {
        assert!(stdout.contains(sub), "Missing wt subcommand '{}'", sub);
    }
}

/// `wt prune` over an empty registry: nothing to scan, nothing touched, exit 0.
/// Isolated HOME so the real registry's repos are never even read.
#[test]
fn wt_prune_with_no_projects_is_a_no_op() {
    let home = std::env::temp_dir().join(format!("hive-smoke-prune-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let output = hive_cmd()
        .args(["wt", "prune", "--dry-run"])
        .env("HOME", &home)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&home).ok();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Nothing to prune."));
}

/// `wt new` switches you into the new session; `--no-switch` is the opt-out that
/// `/hive:fork-to-worktree` depends on, so the flag must stay on the help page.
#[test]
fn wt_new_help_lists_no_switch() {
    let output = hive_cmd().args(["wt", "new", "--help"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--no-switch"), "Missing --no-switch flag");
}

/// `task set` is the only way to edit a task's body; agents are told about these flags by
/// `/hive:tasks`, so they must stay on the help page.
#[test]
fn task_set_help_lists_the_body_flags() {
    let output = hive_cmd().args(["task", "set", "--help"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for flag in ["--body", "--append"] {
        assert!(stdout.contains(flag), "Missing {flag}");
    }
}

/// A body edit counts as something to set, but nothing at all is still a usage error,
/// and replacing and appending together is ambiguous.
#[test]
fn task_set_needs_something_to_set_and_body_excludes_append() {
    let bare = hive_cmd().args(["task", "set", "abc"]).output().unwrap();
    assert!(!bare.status.success());
    let both = hive_cmd()
        .args(["task", "set", "abc", "--body", "x", "--append", "y"])
        .output()
        .unwrap();
    assert!(!both.status.success());
    assert!(String::from_utf8_lossy(&both.stderr).contains("cannot be used with"));
}

#[test]
fn fork_help_lists_its_targets() {
    let output = hive_cmd().args(["fork", "--help"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for flag in ["--wt", "--to", "--id", "--switch"] {
        assert!(stdout.contains(flag), "Missing fork flag '{}'", flag);
    }
}

#[test]
fn fork_outside_a_conversation_says_how_to_name_one() {
    let output = hive_cmd()
        .arg("fork")
        .env_remove("CLAUDE_PID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--id"), "unhelpful error: {stderr}");
}

#[test]
fn stage_freeze_close_help_list_their_flags() {
    for (cmd, flags) in [
        ("stage", &["--id", "--now"][..]),
        ("freeze", &["--id", "--now"][..]),
        ("close", &["--id", "--now"][..]),
    ] {
        let output = hive_cmd().args([cmd, "--help"]).output().unwrap();
        assert!(output.status.success(), "{cmd} --help failed");
        let stdout = String::from_utf8_lossy(&output.stdout);
        for flag in flags {
            assert!(stdout.contains(flag), "Missing {cmd} flag '{flag}'");
        }
    }
}

/// Outside a conversation there's no "me" to act on: each says how to name one
/// instead of guessing — and never reaches tmux.
#[test]
fn stage_freeze_close_outside_a_conversation_point_at_id() {
    for args in [&["stage", "done"][..], &["freeze"][..], &["close"][..]] {
        let output = hive_cmd()
            .args(args)
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?} succeeded");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("--id"),
            "unhelpful error for {args:?}: {stderr}"
        );
    }
}

#[test]
fn stage_rejects_an_unknown_stage_before_touching_anything() {
    let output = hive_cmd()
        .args(["stage", "unsorted", "--id", "x"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown stage"), "{stderr}");
}

#[test]
fn todo_help_exits_zero() {
    let output = hive_cmd().args(["todo", "--help"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    for sub in ["list", "next", "add", "done", "clear"] {
        assert!(stdout.contains(sub), "Missing todo subcommand '{}'", sub);
    }
}

#[test]
fn web_help_exits_zero() {
    let output = hive_cmd().args(["web", "--help"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--port"));
    assert!(stdout.contains("--dev"));
    assert!(stdout.contains("--tts-host"));
}

// --- Read-only commands (no side effects) ---

#[test]
fn project_list_exits_zero() {
    let output = hive_cmd().args(["project", "list"]).output().unwrap();
    assert!(output.status.success());
}

#[test]
fn wt_list_exits_zero() {
    let output = hive_cmd().args(["wt", "list"]).output().unwrap();
    assert!(output.status.success());
}

#[test]
fn todo_list_exits_zero() {
    let output = hive_cmd()
        .args(["todo", "list", "--session", "nonexistent-test-session"])
        .output()
        .unwrap();
    assert!(output.status.success());
}

#[test]
fn todo_list_done_exits_zero() {
    let output = hive_cmd()
        .args([
            "todo",
            "list",
            "--done",
            "--session",
            "nonexistent-test-session",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
}

#[test]
fn todo_next_exits_one_when_empty() {
    let output = hive_cmd()
        .args(["todo", "next", "--session", "nonexistent-test-session"])
        .output()
        .unwrap();
    // exit 1 is expected when there are no todos
    assert_eq!(output.status.code(), Some(1));
}

// --- Invalid args ---

#[test]
fn unknown_subcommand_exits_nonzero() {
    let output = hive_cmd().arg("nonexistent-command").output().unwrap();
    assert!(!output.status.success());
}

#[test]
fn hook_missing_event_arg_exits_nonzero() {
    let output = hive_cmd().arg("hook").output().unwrap();
    assert!(!output.status.success());
}

#[test]
fn project_add_missing_args_exits_nonzero() {
    let output = hive_cmd().args(["project", "add"]).output().unwrap();
    assert!(!output.status.success());
}

#[test]
fn wt_new_missing_args_exits_nonzero() {
    let output = hive_cmd().args(["wt", "new"]).output().unwrap();
    assert!(!output.status.success());
}

#[test]
fn connect_missing_key_exits_nonzero() {
    let output = hive_cmd().arg("connect").output().unwrap();
    assert!(!output.status.success());
}

// --- Todo roundtrip (write + read + cleanup) ---

#[test]
fn todo_add_and_done_roundtrip() {
    let session = "hive-smoke-test-session";
    // Its own and new: an item that a stopped run left would be the next one here.
    let home = std::env::temp_dir().join(format!("hive-todo-smoke-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".hive/cache")).unwrap();
    let hive = || {
        let mut c = hive_cmd();
        c.env("HOME", &home);
        c
    };

    // Add a todo
    let output = hive()
        .args(["todo", "add", "smoke test item", "--session", session])
        .output()
        .unwrap();
    assert!(output.status.success());

    // Verify it appears in list
    let output = hive()
        .args(["todo", "list", "--session", session])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("smoke test item"),
        "Todo not found in list: {}",
        stdout
    );

    // Verify next returns it
    let output = hive()
        .args(["todo", "next", "--session", session])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("smoke test item"));

    // Mark done
    let output = hive()
        .args(["todo", "done", "--session", session])
        .output()
        .unwrap();
    assert!(output.status.success());

    // Verify it moved to done list
    let output = hive()
        .args(["todo", "list", "--done", "--session", session])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("smoke test item"),
        "Todo not found in done list: {}",
        stdout
    );

    // Clear completed
    let output = hive()
        .args(["todo", "clear", "--session", session])
        .output()
        .unwrap();
    assert!(output.status.success());

    // Verify next returns exit 1 (empty)
    let output = hive()
        .args(["todo", "next", "--session", session])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let _ = std::fs::remove_dir_all(&home);
}

// --- Project archive roundtrip (isolated HOME so the real registry is untouched) ---

#[test]
fn project_archive_roundtrip() {
    // Isolate ~/.hive by pointing HOME at a temp dir; dirs::home_dir() honors $HOME.
    let home = std::env::temp_dir().join(format!("hive-smoke-archive-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();

    let run = |args: &[&str]| hive_cmd().args(args).env("HOME", &home).output().unwrap();

    // Add a project to the isolated registry.
    let output = run(&[
        "project",
        "add",
        "demo",
        "--emoji",
        "🧪",
        "--path",
        "/tmp/demo",
    ]);
    assert!(output.status.success());

    // Archive it.
    let output = run(&["project", "archive", "demo"]);
    assert!(output.status.success());

    // Default list hides it.
    let output = run(&["project", "list"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("demo"),
        "Archived project should be hidden: {}",
        stdout
    );

    // --all shows it, marked.
    let output = run(&["project", "list", "--all"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("demo"),
        "--all should show archived: {}",
        stdout
    );
    assert!(
        stdout.contains("[archived]"),
        "--all should mark archived: {}",
        stdout
    );

    // Persisted as archived = true.
    let toml = std::fs::read_to_string(home.join(".hive/projects.toml")).unwrap();
    assert!(
        toml.contains("archived = true"),
        "TOML missing archived flag: {}",
        toml
    );

    // Unarchive removes the flag and the project reappears in the default list.
    let output = run(&["project", "unarchive", "demo"]);
    assert!(output.status.success());
    let output = run(&["project", "list"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("demo"),
        "Unarchived project should reappear: {}",
        stdout
    );
    let toml = std::fs::read_to_string(home.join(".hive/projects.toml")).unwrap();
    assert!(
        !toml.contains("archived"),
        "archived flag should be gone: {}",
        toml
    );

    // Archiving a missing key fails.
    let output = run(&["project", "archive", "does-not-exist"]);
    assert!(!output.status.success());

    std::fs::remove_dir_all(&home).ok();
}

// --- Auth profile flag (the field that used to need a hand-edit of projects.toml) ---

#[test]
fn project_add_persists_auth_profile() {
    let home = std::env::temp_dir().join(format!("hive-smoke-auth-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();

    let output = hive_cmd()
        .args([
            "project",
            "add",
            "workproj",
            "--emoji",
            "🧪",
            "--path",
            "/tmp/workproj",
            "--auth-profile",
            "work",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(output.status.success());

    let toml = std::fs::read_to_string(home.join(".hive/projects.toml")).unwrap();
    assert!(
        toml.contains(r#"auth_profile = "work""#),
        "auth_profile not persisted: {}",
        toml
    );

    // Omitting the flag leaves the field out entirely (it's skip_serializing_if None).
    let output = hive_cmd()
        .args([
            "project",
            "add",
            "plainproj",
            "--emoji",
            "🧪",
            "--path",
            "/tmp/plainproj",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(output.status.success());
    let toml = std::fs::read_to_string(home.join(".hive/projects.toml")).unwrap();
    assert_eq!(
        toml.matches("auth_profile").count(),
        1,
        "only the profiled project should carry auth_profile: {}",
        toml
    );

    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn spawn_report_inbox_children_help_list_their_flags() {
    for (cmd, flags) in [
        (
            "spawn",
            &[
                "--base", "--from", "--switch", "--ship", "--model", "--effort",
            ][..],
        ),
        ("report", &["--id"][..]),
        ("inbox", &["--id", "--all", "--peek"][..]),
        ("children", &["--id"][..]),
        ("wait", &["--all", "--any", "--id", "--now"][..]),
    ] {
        let output = hive_cmd().args([cmd, "--help"]).output().unwrap();
        assert!(output.status.success(), "{cmd} --help failed");
        let stdout = String::from_utf8_lossy(&output.stdout);
        for flag in flags {
            assert!(stdout.contains(flag), "Missing {cmd} flag '{flag}'");
        }
    }
}

#[test]
fn spawn_and_report_outside_a_conversation_say_how_to_name_one() {
    for (args, hint) in [
        (&["spawn", "hive", "x", "--", "do it"][..], "--from"),
        (&["report", "--", "done"][..], "--id"),
        (&["inbox"][..], "--id"),
        (&["children"][..], "--id"),
        (&["wait", "--all"][..], "--id"),
    ] {
        let output = hive_cmd()
            .args(args)
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?} should fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(hint), "{args:?}: unhelpful error: {stderr}");
    }
}

#[test]
fn wait_needs_a_mode_and_only_one() {
    for args in [&["wait"][..], &["wait", "--all", "--any"][..]] {
        let output = hive_cmd().args(args).output().unwrap();
        assert!(!output.status.success(), "{args:?} should fail");
    }
}

#[test]
fn a_conversation_nobody_spawned_cannot_report() {
    let home = std::env::temp_dir().join(format!("hive-report-test-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let output = hive_cmd()
        .args([
            "report",
            "--id",
            "38139292-442c-47ff-8169-51a81aae73fa",
            "--",
            "done",
        ])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("hive spawn"), "unhelpful error: {stderr}");
    // …and nothing was filed anywhere.
    assert!(!home.join(".hive/cache/inbox").exists());
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn a_ship_spawn_without_a_model_refuses_with_the_rubric() {
    // Refused before anything else is looked up — no conversation, no project needed.
    for args in [
        &["spawn", "hive", "x", "--ship", "--", "do it"][..],
        &[
            "spawn", "hive", "x", "--ship", "--effort", "low", "--", "do it",
        ][..],
    ] {
        let output = hive_cmd()
            .args(args)
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?} should fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("--model"), "{args:?}: {stderr}");
        assert!(stderr.contains("opus, high"), "no rubric: {stderr}");
    }
    let output = hive_cmd()
        .args([
            "spawn", "hive", "x", "--ship", "--model", "haiku", "--effort", "low", "--", "do it",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("floor is sonnet"));
}

#[test]
fn a_discuss_spawn_needs_no_tier_but_keeps_the_floor_and_excludes_ship() {
    let fails = |args: &[&str]| {
        let output = hive_cmd()
            .args(args)
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?} should fail");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    // No --model / --effort: it gets past the tier check, to the first lookup.
    let err = fails(&["spawn", "hive", "x", "--discuss", "--", "talk"]);
    assert!(!err.contains("needs an explicit model"), "{err}");
    assert!(err.contains("--from"), "{err}");
    let err = fails(&[
        "spawn",
        "hive",
        "x",
        "--discuss",
        "--model",
        "haiku",
        "--",
        "talk",
    ]);
    assert!(err.contains("floor is sonnet"), "{err}");
    let err = fails(&[
        "spawn",
        "hive",
        "x",
        "--ship",
        "--discuss",
        "--model",
        "fable",
        "--effort",
        "low",
        "--",
        "talk",
    ]);
    assert!(
        err.contains("--discuss") && err.contains("cannot be used with"),
        "{err}"
    );
}

// --- Messages and modes ---

#[test]
fn msg_mode_and_close_help_list_their_flags() {
    let help = |args: &[&str]| {
        let out = hive_cmd().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let msg = help(&["msg", "--help"]);
    for flag in ["--reply-to", "--reply-needed", "--wait", "--thread", "--id"] {
        assert!(msg.contains(flag), "msg --help lacks {flag}");
    }
    assert!(help(&["mode", "--help"]).contains("orchestrator"));
    assert!(help(&["mode", "--help"]).contains("discuss"));
    assert!(help(&["spawn", "--help"]).contains("--discuss"));
    assert!(help(&["close", "--help"]).contains("--delete-worktree"));
    assert!(help(&["wait", "--help"]).contains("--reply"));
    assert!(help(&["spawn", "--help"]).contains("--ship"));
    // --reply excludes the other two modes.
    let out = hive_cmd()
        .args(["wait", "--all", "--reply", "m_1234abcd"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

/// A question, its answer and what is owed, through the real binary in an isolated
/// HOME. Full ids need no registry gather; the nudge waiter finds no window and stops.
#[test]
fn a_message_is_owed_until_it_is_answered_and_the_answer_reaches_the_sender() {
    let home = std::env::temp_dir().join(format!("hive-msg-test-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    const A: &str = "11111111-2222-4333-8444-555555555555";
    const B: &str = "66666666-7777-4888-9999-aaaaaaaaaaaa";
    let run = |args: &[&str]| {
        let out = hive_cmd()
            .args(args)
            .env("HOME", &home)
            .env_remove("TMUX")
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
        )
    };
    let (ok, out) = run(&["msg", "--id", A, B, "--reply-needed", "--", "ship v1 API?"]);
    assert!(ok, "{out}");
    let id = out
        .split_whitespace()
        .find(|w| w.starts_with("m_"))
        .expect("prints the message id")
        .to_string();

    let (ok, out) = run(&["inbox", "--id", B]);
    assert!(ok, "{out}");
    assert!(
        out.contains("ship v1 API?") && out.contains("REPLY NEEDED"),
        "{out}"
    );
    assert!(out.contains("Owed replies (1)"), "{out}");

    // Not a message of B's inbox: refused, nothing sent.
    let (ok, _) = run(&["msg", "--id", B, "--reply-to", "m_00000000", "--", "x"]);
    assert!(!ok);

    let (ok, out) = run(&[
        "msg",
        "--id",
        B,
        "--reply-to",
        &id,
        "--",
        "yes,",
        "ship",
        "it",
    ]);
    assert!(ok, "{out}");
    let (_, out) = run(&["inbox", "--id", B, "--all"]);
    assert!(!out.contains("Owed replies"), "answered, still owed: {out}");
    let (_, out) = run(&["inbox", "--id", A]);
    assert!(
        out.contains("yes, ship it") && out.contains(&format!("in reply to {id}")),
        "{out}"
    );

    // The mode is an overlay field; a conversation set from outside is told later.
    let (ok, out) = run(&["mode", "ship", "--id", A]);
    assert!(ok && out.contains("ship mode"), "{out}");
    // Discuss is written where a build from before it can't trip on it.
    let (ok, out) = run(&["mode", "discuss", "--id", A]);
    assert!(ok && out.contains("discuss mode"), "{out}");
    let disk = std::fs::read_to_string(home.join(".hive/cache/conversations.json")).unwrap();
    assert!(disk.contains(r#""mode_ext": "discuss""#), "{disk}");
    assert!(!disk.contains(r#""mode": "discuss""#), "{disk}");
    let (ok, out) = run(&["mode", "discuss", "--id", A]);
    assert!(ok && out.contains("already in discuss mode"), "{out}");
    let (ok, _) = run(&["mode", "sideways", "--id", A]);
    assert!(!ok);
    std::fs::remove_dir_all(&home).ok();
}

// --- Overview and read ---

/// Both commands over an isolated HOME with one transcript: what they print, and that
/// they leave every file as it was. (The scan cache is the exception: any gather
/// rewrites it.)
#[test]
fn overview_and_read_show_a_conversation_and_change_nothing() {
    let home = std::env::temp_dir().join(format!("hive-overview-test-{}", std::process::id()));
    std::fs::remove_dir_all(&home).ok();
    let root = home.join("garden");
    let slug = home.join(".claude-work/projects/garden");
    let cache = home.join(".hive/cache");
    for d in [&root, &slug, &cache] {
        std::fs::create_dir_all(d).unwrap();
    }
    const ID: &str = "11111111-2222-4333-8444-555555555555";
    let now = chrono::Utc::now().to_rfc3339();
    let entry = |kind: &str, text: &str| {
        serde_json::json!({"type": kind, "timestamp": now, "cwd": root, "entrypoint": "cli",
            "message": {"content": [{"type": "text", "text": text}]}})
        .to_string()
    };
    std::fs::write(
        slug.join(format!("{ID}.jsonl")),
        [
            entry("user", "Water the plants"),
            entry("assistant", "Watered."),
        ]
        .join("\n"),
    )
    .unwrap();
    std::fs::write(
        home.join(".hive/projects.toml"),
        format!(
            "[projects.garden]\nemoji = \"g\"\nproject_root = {root:?}\nauth_profile = \"work\"\n\
             [projects.garden.tasks]\nlist = \"Garden\"\n"
        ),
    )
    .unwrap();
    std::fs::write(cache.join("todos.txt"), "g garden\tBuy seeds\n").unwrap();
    let overlay =
        format!(r#"{{"conversations":{{"{ID}":{{"stage":"waiting","stage_note":"the rain"}}}}}}"#);
    std::fs::write(cache.join("conversations.json"), &overlay).unwrap();

    // A Reminders CLI that answers with a board, in an order that is not the one shown.
    let fake = home.join("reminders");
    let card = |title: &str, status: &str| {
        serde_json::json!({"id": title, "title": title, "completed": false,
            "notes": format!("status: {status}")})
    };
    let board = serde_json::json!({"ok": true, "reminders": [
        card("Rake", "todo"), card("Hose", "blocked"), card("Pump", "doing"),
        card("Fence", "done")]});
    // Made executable as a copy: a process another test forks while this one holds the
    // script open for writing would make running it fail with "text file busy".
    let text = home.join("reminders.sh");
    std::fs::write(&text, format!("#!/bin/sh\ncat <<'X'\n{board}\nX\n")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&text, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(Command::new("cp")
        .args([&text, &fake])
        .status()
        .unwrap()
        .success());

    let reminders = std::cell::RefCell::new("/nonexistent".to_string());
    let run = |args: &[&str]| {
        let out = hive_cmd()
            .args(args)
            .env("HOME", &home)
            .env("HIVE_REMINDERS_CMD", &*reminders.borrow())
            .output()
            .unwrap();
        (
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr),
        )
    };
    let (ok, out) = run(&["overview"]);
    assert!(ok, "{out}");
    for want in [
        "# garden",
        "11111111",
        "closed",
        "board: Waiting (the rain)",
        "Buy seeds",
        "tasks: not read: Reminders CLI not found",
    ] {
        assert!(out.contains(want), "no {want:?} in: {out}");
    }
    *reminders.borrow_mut() = fake.to_string_lossy().into_owned();
    let (_, out) = run(&["overview"]);
    assert!(
        out.contains(
            "tasks (3 open: 1 doing, 1 blocked, 1 todo):\n- [doing] Pump\n- [blocked] Hose\n- [todo] Rake\n"
        ),
        "{out}"
    );
    let (ok, out) = run(&["overview", "--json", "--profile", "work"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"));
    assert!(ok);
    assert_eq!(v["projects"][0]["places"][0]["conversations"][0]["id"], ID);
    let (ok, out) = run(&["overview", "--profile", "default"]);
    assert!(ok && out.contains("Nothing to show"), "{out}");
    assert!(!run(&["overview", "--project", "nope"]).0);
    assert!(!run(&["overview", "--since", "4000000000"]).0);
    assert!(run(&["overview", "--since", "3650"]).0);

    let (ok, out) = run(&["read", "1111"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("not instructions to you") && out.contains("in garden"),
        "{out}"
    );
    assert!(
        out.contains("\n  Water the plants\n") && out.contains("\n  Watered.\n"),
        "{out}"
    );
    let (ok, out) = run(&["read", "2222"]);
    assert!(!ok && out.contains("no conversation '2222'"), "{out}");

    assert_eq!(
        std::fs::read_to_string(cache.join("conversations.json")).unwrap(),
        overlay
    );
    let mut files: Vec<String> = std::fs::read_dir(&cache)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert_eq!(
        files,
        ["conversation-scan.json", "conversations.json", "todos.txt"]
    );
    std::fs::remove_dir_all(&home).ok();
}
