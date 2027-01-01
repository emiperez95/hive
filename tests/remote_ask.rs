//! `hive ask <project>@<remote>`, end to end, with two `$HOME`s standing in for two
//! machines: A asks, B runs the child. A fake `ssh` runs what it is given "on B" (B's home,
//! B's private tmux server), a fake `claude` stands in for Claude, and B's `hive` is this
//! build, found where the remote PATH looks (`~/.local/bin`). Nobody's real tmux server,
//! home or ssh is touched: each side has its own `TMUX_TMPDIR`, with `$TMUX` removed.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The manager of the asked child is itself an asked child on A (so it has a window to
/// freeze and wake); this is who asked it.
const TOP: &str = "38139292-442c-47ff-8169-51a81aae73fa";

/// A brief that would do damage if it ever reached a shell.
const BRIEF: &str = "Which DB? it's $(touch /tmp/hive-pwned) `id` \"q\" ; exit 1";

struct World {
    root: PathBuf,
    path: String,
}

impl World {
    fn new(tag: &str) -> World {
        // Canonical: a pane's cwd is the resolved path. Short: a socket path is limited.
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-ra{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "bin",
            "a/.hive/cache",
            "b/.hive/cache",
            "b/.local/bin",
            "old/.local/bin",
            "ta",
            "tb",
            "argus",
            "desk",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let exe = |p: &Path, text: String| {
            std::fs::write(p, text).unwrap();
            Command::new("chmod").arg("+x").arg(p).status().unwrap();
        };
        // Like Claude: its own session record and a transcript, in the home it runs under.
        exe(
            &root.join("bin/claude"),
            format!(
                r#"#!/bin/sh
printf '%s|%s|%s\n' "$HOME" "$PWD" "$*" >> '{log}'
cfg="$HOME/.claude"
id=
while [ $# -gt 0 ]; do
  case "$1" in --session-id|--resume) id=$2; shift;; esac
  shift
done
slug=$(printf %s "$PWD" | tr / -)
mkdir -p "$cfg/sessions" "$cfg/projects/$slug"
t="$cfg/projects/$slug/$id.jsonl"
[ -f "$t" ] || printf '{{"type":"user","cwd":"%s","sessionId":"%s","timestamp":"%s","message":{{"role":"user","content":"hi"}}}}\n' "$PWD" "$id" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$t"
printf '{{"pid":%s,"sessionId":"%s","status":"idle","startedAt":%s000}}' $$ "$id" "$(date +%s)" > "$cfg/sessions/$$.json"
printf '\n────────────────\n❯ \n────────────────\n'
sleep 600
"#,
                log = root.join("started").display()
            ),
        );
        // ssh: the target is the next-to-last word, the remote line the last. `b-host` is
        // B; `old` is a machine whose hive predates the relay; anything else is down.
        exe(
            &root.join("bin/ssh"),
            format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> '{r}/ssh-args'
n=$#
eval "target=\${{$((n - 1))}}"
eval "line=\${{$n}}"
case "$target" in
  b-host)
    [ -f '{r}/ssh-down' ] && {{ echo "ssh: connect to host b-host port 22: Connection refused" >&2; exit 255; }}
    case "$line" in *"'ask'"*) [ -f '{r}/ssh-drop-ask' ] && exit 255;; esac
    exec env -u TMUX -u TMUX_PANE HOME='{r}/b' TMUX_TMPDIR='{r}/tb' sh -c "$line";;
  old) exec env HOME='{r}/old' sh -c "$line";;
  *) echo "ssh: connect to host $target port 22: Connection refused" >&2; exit 255;;
esac
"#,
                r = root.display()
            ),
        );
        exe(
            &root.join("old/.local/bin/hive"),
            "#!/bin/sh\n[ \"$1\" = --version ] && { echo 'hive 0.1.100'; exit 0; }\n\
             echo \"error: unrecognized subcommand '$1'\" >&2; exit 2\n"
                .to_string(),
        );
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_hive"), root.join("b/.local/bin/hive"))
            .unwrap();

        std::fs::write(
            root.join("a/.hive/config.toml"),
            "[[remotes]]\nname = \"mini\"\nssh = \"b-host\"\n\n\
             [[remotes]]\nname = \"old\"\nssh = \"old\"\n\n\
             [[remotes]]\nname = \"down\"\nssh = \"down\"\n\n\
             [[remotes]]\nname = \"nossh\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("a/.hive/projects.toml"),
            format!(
                "[projects.desk]\nemoji = \"D\"\nproject_root = \"{}/desk\"\n",
                root.display()
            ),
        )
        .unwrap();
        std::fs::write(
            root.join("b/.hive/projects.toml"),
            format!(
                "[projects.argus]\nemoji = \"A\"\nproject_root = \"{}/argus\"\n\
                 display_name = \"Argus\"\n",
                root.display()
            ),
        )
        .unwrap();
        trust(&root.join("a"), &root.join("desk"));
        trust(&root.join("b"), &root.join("argus"));
        let path = format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        World { root, path }
    }

    /// A command "on" machine `m` (`a` or `b`).
    fn cmd(&self, m: &str, program: &str) -> Command {
        let mut c = Command::new(program);
        c.env("HOME", self.root.join(m))
            .env("PATH", &self.path)
            .env("SHELL", "/bin/sh")
            .env("TMUX_TMPDIR", self.root.join(format!("t{m}")))
            .env("HIVE_NO_NOTIFY", "1")
            .env("HIVE_RELAY_POLL_SECS", "1")
            .env(
                "LC_ALL",
                if cfg!(target_os = "macos") {
                    "en_US.UTF-8"
                } else {
                    "C.UTF-8"
                },
            )
            .env("HIVE_SSH", self.root.join("bin/ssh"))
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CLAUDE_CONFIG_DIR");
        support::isolated(c)
    }

    fn hive(&self, m: &str, args: &[&str]) -> (bool, String) {
        let out = self
            .cmd(m, env!("CARGO_BIN_EXE_hive"))
            .args(args)
            .output()
            .unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    /// `hive <args>` with `input` on its stdin.
    fn piped(&self, m: &str, args: &[&str], input: &str) -> String {
        use std::io::Write;
        use std::process::Stdio;
        let mut c = self
            .cmd(m, env!("CARGO_BIN_EXE_hive"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let out = c.wait_with_output().unwrap();
        assert!(out.status.success(), "hive {args:?} failed: {out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn ok(&self, m: &str, args: &[&str]) -> String {
        let (ok, out) = self.hive(m, args);
        assert!(ok, "hive {args:?} on {m} failed: {out}");
        out
    }

    fn fails(&self, m: &str, args: &[&str]) -> String {
        let (ok, out) = self.hive(m, args);
        assert!(!ok, "hive {args:?} on {m} should fail: {out}");
        out
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.root.join(file)).unwrap_or_default()
    }

    fn overlay(&self, m: &str, id: &str) -> serde_json::Value {
        let all: serde_json::Value =
            serde_json::from_str(&self.read(&format!("{m}/.hive/cache/conversations.json")))
                .unwrap_or_default();
        all["conversations"][id].clone()
    }

    /// The inbox lines of `id` on machine `m`.
    fn inbox(&self, m: &str, id: &str) -> Vec<serde_json::Value> {
        self.read(&format!("{m}/.hive/cache/inbox/{id}.jsonl"))
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    fn started(&self, id: &str, n: usize) -> Vec<String> {
        wait_for("claude to start", || {
            let l: Vec<String> = self
                .read("started")
                .lines()
                .filter(|l| l.contains(id))
                .map(str::to_string)
                .collect();
            (l.len() >= n).then_some(l)
        })
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // A relay still running (it polls every second here) sees its remote gone, and stops.
        // Before anything else goes: without `b/.local/bin/hive` its next pass would run the
        // hive installed on this machine, which may be a build that lets tmux fall back.
        let _ = std::fs::remove_file(self.root.join("a/.hive/config.toml"));
        let _ = std::fs::remove_file(self.root.join("bin/ssh"));
        std::thread::sleep(Duration::from_secs(3));
        for m in ["ta", "tb"] {
            support::kill_server(&self.root.join(m));
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn no_tmux() -> bool {
    let missing = Command::new("tmux").arg("-V").output().is_err();
    if missing {
        assert!(std::env::var_os("CI").is_none(), "tmux is not installed");
        eprintln!("skipped: tmux is not installed");
    }
    missing
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let t = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(t.elapsed() < Duration::from_secs(40), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Claude's own record in `home`: it was told to trust `dir`.
fn trust(home: &Path, dir: &Path) {
    std::fs::write(
        home.join(".claude.json"),
        serde_json::json!({ "projects": {
            dir.to_string_lossy(): { "hasTrustDialogAccepted": true }
        }})
        .to_string(),
    )
    .unwrap();
}

fn asked_id(out: &str) -> String {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("id "))
        .unwrap_or_else(|| panic!("no id in {out}"))
        .to_string()
}

/// A child that plans first, on another machine: the plan and the word that one is waiting
/// come back here, also from a hive older than `--plan-mode`.
#[test]
fn a_plan_comes_back_from_another_machine() {
    if no_tmux() {
        return;
    }
    let w = World::new("p");
    let ask = |flag: &str| {
        let out = w.ok(
            "a",
            &["ask", "argus@mini", flag, "--from", TOP, "--", "Tidy"],
        );
        let id = asked_id(&out);
        w.started(&id, 1);
        id
    };
    // What the ask of `id` put on ssh's command line, and the brief its Claude got.
    let sent = |id: &str| {
        let all = w.read("ssh-args");
        let line = all.lines().find(|l| l.contains("'ask'") && l.contains(id));
        line.unwrap().to_string()
    };
    let brief = |id: &str| w.read(&format!("b/.hive/cache/prompts/{id}.txt"));
    let children = |id: &str| {
        let all = w.ok("a", &["children", "--id", TOP]);
        let line = all.lines().find(|l| l.starts_with(&id[..8]));
        line.unwrap().to_string()
    };

    // ── `--plan`: a question here, until the human answers it there ──
    let id = ask("--plan");
    assert_eq!(w.overlay("b", &id)["permission_mode"], "auto");
    assert_eq!(brief(&id).matches("PLAN FIRST").count(), 1);
    let pwned = w.root.join("pwned");
    let plan = format!(
        "PLAN: \"tidy\" it's `touch {0}` 🧹\n{1}END",
        pwned.display(),
        "- $(touch x) 'a' \\\n".repeat(300)
    );
    let out = w.piped(
        "b",
        &["msg", "parent", "--id", &id, "--reply-needed", "-"],
        &plan,
    );
    let mid = out.split_whitespace().nth(1).unwrap();
    w.ok("a", &["inbox", "--id", TOP]);
    let got = w.inbox("a", TOP);
    assert_eq!(got.last().unwrap()["body"], plan.as_str());
    let waits = format!("out — waiting for the human's answer to its plan ({mid})");
    assert!(children(&id).contains(&waits), "{}", children(&id));
    w.ok(
        "b",
        &[
            "msg",
            "--id",
            &id,
            "--reply-to",
            mid,
            "--",
            "Answered in my window: yes",
        ],
    );
    let inbox = w.ok("a", &["inbox", "--id", TOP]);
    assert!(
        inbox.contains("Answered in my window") && !inbox.contains("Owed"),
        "{inbox}"
    );
    assert!(
        children(&id).contains("out — no report yet"),
        "{}",
        children(&id)
    );
    assert!(!pwned.exists());

    // ── `--plan-mode`: the word that a plan waits there ──
    let id = ask("--plan-mode");
    assert_eq!(w.overlay("b", &id)["permission_mode"], "plan");
    assert!(
        brief(&id).contains("in tmux session A Argus'"),
        "{}",
        brief(&id)
    );
    w.ok(
        "b",
        &["msg", "parent", "--id", &id, "--", "PLAN WAITING: tidy"],
    );
    w.ok("a", &["inbox", "--id", TOP]);
    assert!(
        children(&id).contains("its plan waits for the human"),
        "{}",
        children(&id)
    );

    // ── An older hive there: `--plan` is its plan mode, and `--plan-mode` is unknown ──
    let hive = w.root.join("b/.local/bin/hive");
    std::fs::remove_file(&hive).unwrap();
    std::fs::write(
        &hive,
        format!(
            "#!/bin/sh\ncase \"$*\" in\n\
             *--plan-to-manager*) echo 'error: unexpected argument' >&2; exit 2;;\n\
             'relay hello'*) '{0}' \"$@\" | sed 's/plan_to_manager/unknown/';;\n\
             *) exec '{0}' \"$@\";;\nesac\n",
            env!("CARGO_BIN_EXE_hive")
        ),
    )
    .unwrap();
    Command::new("chmod").arg("+x").arg(&hive).status().unwrap();
    let id = ask("--plan");
    assert!(!sent(&id).contains("--plan"), "{}", sent(&id));
    assert_eq!(w.overlay("b", &id)["permission_mode"], "auto");
    assert!(brief(&id).contains("Tidy\n\nPLAN FIRST"), "{}", brief(&id));
    let id = ask("--plan-mode");
    assert!(sent(&id).contains("'--plan'"), "{}", sent(&id));
    assert!(brief(&id).contains("PLAN WAITING"), "{}", brief(&id));
}

#[test]
fn a_project_on_another_machine_is_asked_answers_and_is_answered() {
    if no_tmux() {
        return;
    }
    let w = World::new("");

    // ── Refused, with the reason, before anything is recorded or started ──
    let ask = |target: &str| w.fails("a", &["ask", target, "--from", TOP, "--", "x"]);
    let e = ask("nope@mini");
    assert!(
        e.contains("@mini does not know the project 'nope'") && e.contains("argus"),
        "{e}"
    );
    let e = ask("argus@down");
    assert!(e.contains("@down is unreachable over ssh"), "{e}");
    assert!(e.contains("Connection refused"), "{e}");
    let e = ask("argus@old");
    assert!(e.contains("@old runs hive 0.1.100"), "{e}");
    let e = ask("argus@nossh");
    assert!(e.contains("no ssh target"), "{e}");
    let e = ask("argus@nowhere");
    assert!(e.contains("no remote named 'nowhere'"), "{e}");
    let e = ask("$(id)@mini");
    assert!(e.contains("not a project key"), "{e}");
    assert_eq!(w.read("started"), "");
    assert_eq!(w.read("a/.hive/cache/conversations.json"), "");
    // Only the machine that asks sets these.
    let e = w.fails(
        "a",
        &[
            "ask",
            "argus@mini",
            "--child-id",
            TOP,
            "--from",
            TOP,
            "--",
            "x",
        ],
    );
    assert!(e.contains("are for the machine that is asked"), "{e}");
    let e = w.fails(
        "b",
        &[
            "ask",
            "argus",
            "--child-id",
            "nope",
            "--from",
            TOP,
            "--",
            "x",
        ],
    );
    assert!(e.contains("not a fresh conversation id"), "{e}");
    // The manager's depth on the asking machine counts there too.
    let e = w.fails(
        "b",
        &[
            "ask",
            "argus",
            "--child-id",
            "22222222-3333-4444-8555-666666666666",
            "--manager-depth",
            "2",
            "--from",
            TOP,
            "--",
            "x",
        ],
    );
    assert!(e.contains("hive stops at 2"), "{e}");
    assert_eq!(w.read("started"), "");

    // ── Which hive each remote runs ──
    let list = w.ok("a", &["remote", "list"]);
    let block = |name: &str| -> String {
        list.split('@')
            .find(|b| b.starts_with(name))
            .unwrap_or_default()
            .to_string()
    };
    assert!(block("mini").contains("the same as here"), "{list}");
    assert!(
        block("old").contains("hive 0.1.100 — this machine has"),
        "{list}"
    );
    assert!(block("down").contains("hive version: unknown"), "{list}");
    assert!(!block("nossh").contains("hive"), "{list}");

    // ── The manager: a conversation with a window on A ──
    let manager = asked_id(&w.ok("a", &["ask", "desk", "--from", TOP, "--", "manage"]));
    w.started(&manager, 1);

    // ── The ask: B has no tmux server yet ──
    let out = w.ok("a", &["ask", "argus@mini", "--from", &manager, "--", BRIEF]);
    assert!(out.contains("Asked argus@mini"), "{out}");
    assert!(out.contains("no tmux server was running on @mini"), "{out}");
    let child = asked_id(&out);
    // Started on B, in B's checkout, under the id A minted, reporting to A's manager.
    let line = &w.started(&child, 1)[0];
    assert!(
        line.starts_with(&format!(
            "{}|{}|",
            w.root.join("b").display(),
            w.root.join("argus").display()
        )),
        "{line}"
    );
    assert!(line.contains("--model sonnet --effort low"), "{line}");
    assert_eq!(w.overlay("b", &child)["reports_to"], manager.as_str());
    let here = w.overlay("a", &child);
    assert_eq!(here["reports_to"], manager.as_str());
    assert_eq!(here["remote"], "mini");
    // The brief went over stdin: whole on B, never on a command line.
    let prompt = w.read(&format!("b/.hive/cache/prompts/{child}.txt"));
    assert!(prompt.contains(BRIEF), "{prompt}");
    assert!(!w.read("ssh-args").contains("hive-pwned"));
    assert!(!Path::new("/tmp/hive-pwned").exists());

    let children = w.ok("a", &["children", "--id", &manager]);
    assert!(
        children.contains("argus@mini") && children.contains("out — no report yet"),
        "{children}"
    );

    // ── Asleep there without a report: A is told since when, for a manager that waits ──
    let quiet = || {
        w.ok("a", &["children", "--id", &manager]);
        let file = format!("a/.hive/cache/inbox/{manager}.relay-mini.json");
        let state: serde_json::Value = serde_json::from_str(&w.read(&file)).unwrap_or_default();
        state["quiet"][&child].is_string()
    };
    w.ok("b", &["sleep", &child]);
    wait_for("A to hear that it sleeps", || quiet().then_some(()));
    w.ok("b", &["wake", &child]);
    wait_for("A to hear that it is awake", || (!quiet()).then_some(()));

    // ── The manager waits for it: asleep on A ──
    wait_for("the manager to be seen", || {
        w.hive("a", &["wait", "--all", "--id", &manager, "--now"]);
        (w.overlay("a", &manager)["wait"]["armed"] == true).then_some(())
    });

    // ── A question from the child, answered from A: it wakes the manager, or the two would
    //    wait for each other ──
    w.ok(
        "b",
        &[
            "msg",
            "parent",
            "--id",
            &child,
            "--reply-needed",
            "--",
            "Postgres or SQLite?",
        ],
    );
    let q = wait_for("the question to reach A", || {
        w.inbox("a", &manager)
            .into_iter()
            .find(|l| l["body"] == "Postgres or SQLite?")
    });
    assert_eq!(q["host"], "mini");
    let qid = q["id"].as_str().unwrap().to_string();
    let inbox = w.ok("a", &["inbox", "--id", &manager]);
    assert!(inbox.contains("REPLY NEEDED"), "{inbox}");
    assert!(inbox.contains("argus@mini"), "{inbox}");
    let out = w.ok(
        "a",
        &[
            "msg",
            "--reply-to",
            &qid,
            "--id",
            &manager,
            "--",
            "SQLite; it's $(x)",
        ],
    );
    assert!(out.contains("on @mini"), "{out}");
    let answer = wait_for("the answer to reach B", || {
        w.inbox("b", &child)
            .into_iter()
            .find(|l| l["reply_to"] == qid.as_str())
    });
    assert_eq!(answer["body"], "SQLite; it's $(x)");
    // Nothing owed any more, on A.
    assert!(!w
        .ok("a", &["inbox", "--id", &manager, "--peek"])
        .contains("Owed"));

    assert!(w.started(&manager, 2)[1].contains("--resume"));

    // ── The report ──
    w.ok(
        "b",
        &["report", "--id", &child, "--", "Done: SQLite, 3 tables."],
    );
    wait_for("the report to reach A", || {
        w.inbox("a", &manager)
            .into_iter()
            .find(|l| l["body"] == "Done: SQLite, 3 tables.")
    });
    wait_for("the child to count as reported", || {
        w.overlay("a", &child)["reported_at"].as_str().map(|_| ())
    });
    let children = w.ok("a", &["children", "--id", &manager]);
    assert!(children.contains("reported"), "{children}");

    // ── Finished and asleep there, it has nothing to fetch: no ssh for as long as it sleeps.
    //    A follow-up wakes it, and its next report comes by itself ──
    w.ok("b", &["inbox", "--id", &child]);
    w.ok("b", &["sleep", &child]);
    let log = || w.read("a/.hive/cache/after-turn.log");
    wait_for("the relay to end", || {
        log().contains("nothing left to fetch").then_some(())
    });
    let calls = || w.read("ssh-args").lines().count();
    let before = calls();
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(calls(), before, "{}", log());
    // Woken there by hand it reports again: the inbox asks for that too.
    w.ok("b", &["wake", &child]);
    w.ok("b", &["report", "--id", &child, "--", "By hand."]);
    let news = w.ok("a", &["inbox", "--id", &manager]);
    let state = w.read(&format!("a/.hive/cache/inbox/{manager}.relay-mini.json"));
    assert!(
        news.contains("By hand."),
        "{news}\n{state}\n{}\n{:?}",
        log(),
        w.inbox("b", &manager)
    );
    w.ok("b", &["sleep", &child]);
    let to = ["msg", "child:argus", "--id", &manager, "--", "And now?"];
    let out = w.ok("a", &to);
    assert!(
        out.contains("on @mini") && !out.contains("only filed"),
        "{out}"
    );
    wait_for("it to wake on B", || {
        w.overlay("b", &child)["asleep"].is_null().then_some(())
    });
    w.ok("b", &["report", "--id", &child, "--", "Now 4 tables."]);
    wait_for("the next report to reach A", || {
        let all = w.inbox("a", &manager);
        all.into_iter().find(|l| l["body"] == "Now 4 tables.")
    });

    // ── Nothing twice: the cursor lost, every line is still there once ──
    let count = |body: &str| {
        w.inbox("a", &manager)
            .iter()
            .filter(|l| l["body"] == body)
            .count()
    };
    std::fs::remove_file(
        w.root
            .join(format!("a/.hive/cache/inbox/{manager}.relay-mini.json")),
    )
    .unwrap();
    // The child is still open on B, so the relay keeps fetching: a later message comes.
    w.ok(
        "b",
        &[
            "msg",
            "parent",
            "--id",
            &child,
            "--reply-needed",
            "--",
            "One more?",
        ],
    );
    let inbox = w.ok("a", &["inbox", "--id", &manager]);
    assert!(inbox.contains("One more?"), "{inbox}");
    assert_eq!(count("Postgres or SQLite?"), 1);
    assert_eq!(count("Done: SQLite, 3 tables."), 1);
    assert_eq!(count("One more?"), 1);
    // …and an answer posted twice (the relay retrying one already taken) lands once.
    let out = w.ok("a", &["msg", "child:argus", "--id", &manager, "--", "No."]);
    assert!(out.contains("on @mini"), "{out}");
    std::fs::remove_file(
        w.root
            .join(format!("a/.hive/cache/inbox/{manager}.relay-mini.json")),
    )
    .unwrap();
    w.ok("a", &["children", "--id", &manager]);
    w.ok("a", &["inbox", "--id", &manager]);
    let nos = w
        .inbox("b", &child)
        .iter()
        .filter(|l| l["body"] == "No.")
        .count();
    assert_eq!(nos, 1);

    // ── A message B will never take (a child it doesn't know) is refused and leaves the
    //    queue: the next one to the real child still goes ──
    let ghost = "11111111-2222-4333-8444-555555555555";
    let file = w.root.join("a/.hive/cache/conversations.json");
    let mut all: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    all["conversations"][ghost] = serde_json::json!({
        "reports_to": manager, "remote": "mini", "parent": "argus",
        "reported_at": chrono_now(),
    });
    std::fs::write(&file, all.to_string()).unwrap();
    let e = w.fails("a", &["msg", ghost, "--id", &manager, "--", "Hello?"]);
    assert!(
        e.contains("@mini refused") && e.contains("does not report to"),
        "{e}"
    );
    w.ok(
        "a",
        &["msg", &child, "--id", &manager, "--", "Still there?"],
    );
    assert!(w
        .inbox("b", &child)
        .iter()
        .any(|l| l["body"] == "Still there?"));

    // ── What B takes from a post, message by message ──
    let msg = |id: &str, kind: &str, to: &str| {
        serde_json::json!({"id": id, "kind": kind, "from": manager, "to": to,
            "at": chrono_now(), "body": format!("post {id}"), "host": "mini"})
        .to_string()
    };
    let batch = [
        msg("m_0000aaaa", "msg", &child),
        msg("m_0000aaaa", "msg", &child),
        msg("m_0000bbbb", "report", &child),
        msg("m_0000cccc", "msg", ghost),
        "{not json".to_string(),
    ]
    .join("\n");
    let mut post = w
        .cmd("b", env!("CARGO_BIN_EXE_hive"))
        .args(["relay", "post"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    post.stdin
        .take()
        .unwrap()
        .write_all(batch.as_bytes())
        .unwrap();
    let answer: serde_json::Value =
        serde_json::from_slice(&post.wait_with_output().unwrap().stdout).unwrap();
    assert_eq!(
        answer["posted"],
        serde_json::json!(["m_0000aaaa", "m_0000aaaa"])
    );
    let refused: Vec<&str> = answer["refused"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    assert_eq!(refused, ["m_0000bbbb", "m_0000cccc"]);
    assert_eq!(answer["unreadable"], 1);
    let got: Vec<serde_json::Value> = w
        .inbox("b", &child)
        .into_iter()
        .filter(|l| l["id"] == "m_0000aaaa")
        .collect();
    assert_eq!(got.len(), 1);
    assert!(got[0].get("host").is_none(), "{:?}", got[0]);

    // ── ssh down: the answer is queued, and goes once ssh is back ──
    std::fs::write(w.root.join("ssh-down"), "").unwrap();
    let out = w.ok("a", &["msg", &child, "--id", &manager, "--", "While down"]);
    assert!(
        out.contains("Queued") && out.contains("Connection refused"),
        "{out}"
    );
    assert!(!w
        .inbox("b", &child)
        .iter()
        .any(|l| l["body"] == "While down"));
    std::fs::remove_file(w.root.join("ssh-down")).unwrap();
    w.ok("a", &["inbox", "--id", &manager]);
    let downs = w
        .inbox("b", &child)
        .iter()
        .filter(|l| l["body"] == "While down")
        .count();
    assert_eq!(downs, 1);

    // ── A child killed on B without a word: B files it ended, and A counts it ──
    let out = w.ok(
        "a",
        &["ask", "argus@mini", "--from", &manager, "--", "second"],
    );
    let second = asked_id(&out);
    w.started(&second, 1);
    // Its pane: the one whose shell is the parent of the (fake) Claude running it.
    let pid = wait_for("its session record on B", || {
        std::fs::read_dir(w.root.join("b/.claude/sessions"))
            .ok()?
            .flatten()
            .find(|f| std::fs::read_to_string(f.path()).is_ok_and(|t| t.contains(second.as_str())))
            .and_then(|f| {
                f.path()
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
            })
    });
    let out = Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid])
        .output()
        .unwrap();
    let shell = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let panes = String::from_utf8_lossy(
        &w.cmd("b", "tmux")
            .args(["list-panes", "-a", "-F", "#{pane_id} #{pane_pid}"])
            .output()
            .unwrap()
            .stdout,
    )
    .to_string();
    let pane = panes
        .lines()
        .find(|l| l.split_whitespace().nth(1) == Some(shell.as_str()))
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or_else(|| panic!("no pane with shell {shell} in {panes}"))
        .to_string();
    w.cmd("b", "tmux")
        .args(["kill-pane", "-t", &pane])
        .output()
        .unwrap();
    backdate(&w.root.join("b/.hive/cache/conversations.json"), &second);
    wait_for("the ended entry to reach A", || {
        w.ok("a", &["inbox", "--id", &manager, "--peek"]);
        w.overlay("a", &second)["ended_at"].as_str().map(|_| ())
    });
    assert!(w
        .ok("a", &["children", "--id", &manager])
        .contains("ended — NOT reported"));

    // ── The link drops while the ask starts: kept, then filed once as never started ──
    std::fs::write(w.root.join("ssh-drop-ask"), "").unwrap();
    let e = w.fails(
        "a",
        &["ask", "argus@mini", "--from", &manager, "--", "lost"],
    );
    std::fs::remove_file(w.root.join("ssh-drop-ask")).unwrap();
    assert!(e.contains("may or may not have started there"), "{e}");
    let file = w.root.join("a/.hive/cache/conversations.json");
    let all: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    let lost = all["conversations"]
        .as_object()
        .unwrap()
        .iter()
        .find(|(id, o)| {
            o["remote"] == "mini"
                && o["reported_at"].is_null()
                && o["ended_at"].is_null()
                && id.as_str() != child
                && id.as_str() != second
        })
        .map(|(id, _)| id.clone())
        .expect("the record is kept");
    backdate(&file, &lost);
    for _ in 0..2 {
        w.ok("a", &["inbox", "--id", &manager, "--peek"]);
    }
    let filed = w
        .inbox("a", &manager)
        .iter()
        .filter(|l| l["from"] == lost.as_str() && l["kind"] == "ended")
        .count();
    assert_eq!(filed, 1);
    let ended = w.overlay("a", &lost);
    assert!(ended["ended_at"].is_string(), "{ended}");
}

/// Move `id`'s `spawned_at` 10 minutes back: past the time a child is "still starting".
fn backdate(file: &Path, id: &str) {
    let mut all: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let then = Command::new("date")
        .args(["-u", "-v-10M", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .or_else(|| {
            Command::new("date")
                .args(["-u", "-d", "10 minutes ago", "+%Y-%m-%dT%H:%M:%SZ"])
                .output()
                .ok()
        })
        .unwrap();
    all["conversations"][id]["spawned_at"] = String::from_utf8_lossy(&then.stdout).trim().into();
    std::fs::write(file, all.to_string()).unwrap();
}

fn chrono_now() -> String {
    let out = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
