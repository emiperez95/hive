//! `hive ask <project>@<remote>`, end to end, with two `$HOME`s standing in for two
//! machines: A asks, B runs the child. A fake `ssh` runs what it is given "on B" (B's home,
//! B's private tmux server), a fake `claude` stands in for Claude, and B's `hive` is this
//! build, found where the remote PATH looks (`~/.local/bin`). Nobody's real tmux server,
//! home or ssh is touched: each side has its own `TMUX_TMPDIR`, with `$TMUX` removed.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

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
    fn new() -> World {
        // Canonical: a pane's cwd is the resolved path. Short: a socket path is limited.
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-ra-{}", std::process::id()));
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
printf '{{"pid":%s,"sessionId":"%s","status":"idle"}}' $$ "$id" > "$cfg/sessions/$$.json"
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
  b-host) exec env -u TMUX -u TMUX_PANE HOME='{r}/b' TMUX_TMPDIR='{r}/tb' sh -c "$line";;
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
        c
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
        // Scoped by TMUX_TMPDIR with $TMUX removed: the private servers only.
        for m in ["a", "b"] {
            let _ = self.cmd(m, "tmux").arg("kill-server").output();
        }
        // A relay still running (it polls every second here) sees its remote gone, and stops.
        let _ = std::fs::remove_dir_all(&self.root);
        std::thread::sleep(Duration::from_secs(3));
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

#[test]
fn a_project_on_another_machine_is_asked_answers_and_is_answered() {
    if no_tmux() {
        return;
    }
    let w = World::new();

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
    assert!(line.contains("--model sonnet --effort high"), "{line}");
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

    // ── The manager waits for it: frozen on A ──
    wait_for("the manager to be seen", || {
        w.hive("a", &["wait", "--all", "--id", &manager, "--now"])
            .0
            .then_some(())
    });
    assert!(w.overlay("a", &manager)["wait"]["armed"] == true);

    // ── A question from the child, answered from A ──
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

    // ── The report wakes the manager on A ──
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
    // Woken: thawed, its Claude started again.
    let lines = w.started(&manager, 2);
    assert!(lines[1].contains("--resume"), "{lines:?}");
    let children = w.ok("a", &["children", "--id", &manager]);
    assert!(children.contains("reported"), "{children}");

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
}

fn chrono_now() -> String {
    let out = Command::new("date")
        .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}
