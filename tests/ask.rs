//! `hive ask`, end to end: a manager in one project asks another project, the answer lands
//! in its inbox, and the child closes. A private `$HOME`, a private tmux server (its own
//! `TMUX_TMPDIR`, with `$TMUX` removed — never the server of whoever runs the tests) and a
//! fake `claude` that records how it was started.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

struct World {
    root: PathBuf,
    path: String,
}

impl World {
    fn new(tag: &str) -> World {
        // Canonical: a pane's cwd is the resolved path. Short: a socket path is limited.
        let root = std::fs::canonicalize("/tmp")
            .unwrap()
            .join(format!("hive-ask-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "home/.hive/cache", "tmux", "front", "net", "books"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        // Like Claude: its own session record and a transcript, both in its profile.
        let fake = root.join("bin/claude");
        std::fs::write(
            &fake,
            format!(
                r#"#!/bin/sh
printf '%s|%s|%s\n' "${{CLAUDE_CONFIG_DIR:-default}}" "$PWD" "$*" >> '{log}'
cfg="${{CLAUDE_CONFIG_DIR:-$HOME/.claude}}"
id=
while [ $# -gt 0 ]; do
  case "$1" in --session-id|--resume) id=$2; shift;; esac
  shift
done
slug=$(printf %s "$PWD" | tr / -)
mkdir -p "$cfg/sessions" "$cfg/projects/$slug"
t="$cfg/projects/$slug/$id.jsonl"
[ -f "$t" ] || printf '{{"type":"user","cwd":"%s","sessionId":"%s","timestamp":"%s","message":{{"role":"user","content":"hi"}}}}\n' "$PWD" "$id" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$t"
printf '{{"pid":%s,"sessionId":"%s","status":"busy"}}' $$ "$id" > "$cfg/sessions/$$.json"
sleep 600
"#,
                log = root.join("started").display()
            ),
        )
        .unwrap();
        Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
        std::fs::write(
            root.join("home/.hive/projects.toml"),
            format!(
                "[projects.front]\nemoji = \"F\"\nproject_root = \"{r}/front\"\n\n\
                 [projects.net]\nemoji = \"N\"\nproject_root = \"{r}/net\"\narchived = true\n\
                 startup_command = \"claude -c --model opus\"\n\n\
                 [projects.books]\nemoji = \"B\"\nproject_root = \"{r}/books\"\n\
                 auth_profile = \"work\"\n\n\
                 [projects.gone]\nemoji = \"G\"\nproject_root = \"{r}/nowhere\"\n",
                r = root.display()
            ),
        )
        .unwrap();
        let path = format!(
            "{}:{}",
            root.join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        World { root, path }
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
        c
    }

    fn hive(&self, args: &[&str]) -> (bool, String) {
        let out = self
            .cmd(env!("CARGO_BIN_EXE_hive"))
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

    fn ok(&self, args: &[&str]) -> String {
        let (ok, out) = self.hive(args);
        assert!(ok, "hive {args:?} failed: {out}");
        out
    }

    fn fails(&self, args: &[&str]) -> String {
        let (ok, out) = self.hive(args);
        assert!(!ok, "hive {args:?} should fail: {out}");
        out
    }

    fn windows(&self, session: &str) -> usize {
        let out = self
            .cmd("tmux")
            .args(["list-windows", "-t", &format!("={session}")])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).lines().count()
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.root.join(file)).unwrap_or_default()
    }

    fn overlay(&self, id: &str) -> serde_json::Value {
        let all: serde_json::Value =
            serde_json::from_str(&self.read("home/.hive/cache/conversations.json")).unwrap();
        all["conversations"][id].clone()
    }

    /// The lines the fake claude logged for `id`, once there are `n`.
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
        // Scoped by TMUX_TMPDIR with $TMUX removed: the private server only.
        let _ = self.cmd("tmux").arg("kill-server").output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let t = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The id `hive ask` printed in full.
fn asked_id(out: &str) -> String {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("id "))
        .unwrap_or_else(|| panic!("no id in {out}"))
        .to_string()
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// Edits of different conversations at the same moment all survive (no `ask.lock` here).
#[test]
fn parallel_overlay_edits_do_not_lose_each_other() {
    let w = World::new("c");
    std::thread::scope(|s| {
        for i in 0..24 {
            let w = &w;
            s.spawn(move || {
                let id = format!("{i:08x}-1111-4111-8111-111111111111");
                w.ok(&["mode", "ship", "--id", &id]);
            });
        }
    });
    let disk = w.read("home/.hive/cache/conversations.json");
    assert_eq!(disk.matches("\"mode\": \"ship\"").count(), 24);
}

const MANAGER: &str = "aaaaaaaa-1111-4111-8111-111111111111";

#[test]
fn an_asked_project_answers_into_the_managers_inbox_and_closes() {
    if Command::new("tmux").arg("-V").output().is_err() {
        assert!(std::env::var_os("CI").is_none(), "tmux is not installed");
        eprintln!("skipped: tmux is not installed");
        return;
    }
    let w = World::new("a");

    // Refused before anything starts.
    assert!(w
        .fails(&["ask", "nope", "--from", MANAGER, "--", "x"])
        .contains("no registered project"));
    assert!(w
        .fails(&["ask", "gone", "--from", MANAGER, "--", "x"])
        .contains("not a directory"));
    assert!(w
        .fails(&["ask", "net", "--from", MANAGER])
        .contains("no brief"));
    assert_eq!(w.read("started"), "");

    // A project whose session carries ANOTHER profile, and one whose session carries none.
    w.cmd("tmux")
        .args([
            "new-session",
            "-d",
            "-e",
            "CLAUDE_CONFIG_DIR=/wrong",
            "-s",
            "F front",
        ])
        .output()
        .unwrap();
    let front = asked_id(&w.ok(&["ask", "front", "--from", MANAGER, "--", "x"]));
    assert!(w.started(&front, 1)[0].starts_with("default|"));
    w.cmd("tmux")
        .args(["new-session", "-d", "-s", "B books"])
        .output()
        .unwrap();
    git(&w.root.join("net"), &["init", "-q"]);
    git(
        &w.root.join("net"),
        &["commit", "-q", "--allow-empty", "-m", "x"],
    );

    // ── A project with no session, archived, whose startup command picks the model ──
    let out = w.ok(&[
        "ask", "net", "--from", MANAGER, "--", "Is", "the", "NAS", "up?",
    ]);
    let net = asked_id(&out);
    // A default that lost to the project is not "what was asked for".
    assert!(!out.contains("startup command sets"), "{out}");
    let line = &w.started(&net, 1)[0];
    assert!(
        line.starts_with(&format!("default|{}/net|", w.root.display())),
        "{line}"
    );
    for flag in ["--model opus", "--effort high", "--permission-mode auto"] {
        assert!(line.contains(flag), "no {flag} in {line}");
    }
    assert!(!line.contains("-c "), "{line}");
    assert!(
        !w.read("home/.hive/projects.toml")
            .contains("archived = true"),
        "starting work un-archives"
    );
    let o = w.overlay(&net);
    assert_eq!(o["reports_to"], MANAGER);
    assert_eq!(o["mode_ext"], "task");
    assert!(o.get("mode").is_none(), "an older build would fail on it");
    assert_eq!(o["shared_checkout"], true);
    assert_eq!(o["parent"], "net");
    assert_eq!(o["model"], "opus");

    // ── Two at once, into another auth profile, in a session that does not carry it:
    //    both links survive and both get a window ──
    let (a, b) = std::thread::scope(|s| {
        let ask = || w.ok(&["ask", "books", "--from", MANAGER, "--", "Sum", "up"]);
        let (a, b) = (s.spawn(ask), s.spawn(ask));
        (asked_id(&a.join().unwrap()), asked_id(&b.join().unwrap()))
    });
    for id in [&a, &b] {
        let line = &w.started(id, 1)[0];
        assert!(line.contains("/home/.claude-work|"), "{line}");
        assert!(line.contains("--model sonnet --effort high"), "{line}");
        assert_eq!(w.overlay(id)["reports_to"], MANAGER);
    }
    assert_eq!(w.windows("B books"), 3);

    // ── Frozen and thawed (what `hive msg parent --wait` does): same profile, same
    //    permission mode, same tier ──
    wait_for("the child to be seen", || {
        w.hive(&["freeze", "--id", &a, "--now"]).0.then_some(())
    });
    assert_eq!(w.windows("B books"), 2);
    w.ok(&["stage", "now", "--id", &a]);
    let line = &w.started(&a, 2)[1];
    assert!(
        line.contains("/home/.claude-work|") && line.contains("--resume"),
        "{line}"
    );
    assert!(line.contains("--permission-mode auto"), "{line}");

    // ── The answer ──
    std::fs::write(w.root.join("net/someone-elses.txt"), "x").unwrap();
    w.ok(&["report", "--id", &net, "--", "The NAS is up, 12% free."]);
    let inbox = w.ok(&["inbox", "--id", MANAGER]);
    assert!(inbox.contains("The NAS is up, 12% free."), "{inbox}");
    assert!(inbox.contains("shared checkout"), "{inbox}");
    for claim in ["NOT CLEAN", "branch", "could not be read"] {
        assert!(!inbox.contains(claim), "'{claim}' in {inbox}");
    }
    let line = w.read(&format!("home/.hive/cache/inbox/{MANAGER}.jsonl"));
    assert!(!line.contains("\"git\""), "{line}");
    let kids = w.ok(&["children", "--id", MANAGER]);
    assert!(kids.contains("net") && kids.contains("opus/high"), "{kids}");

    // ── Its checkout can't be deleted with it; its window can be closed ──
    let no = wait_for("the child to be seen", || {
        let (ok, out) = w.hive(&["close", "--id", &net, "--now", "--delete-worktree"]);
        assert!(!ok, "{out}");
        out.contains("not its own").then_some(out)
    });
    assert!(no.contains("never"), "{no}");
    assert_eq!(w.windows("N net"), 1);
    w.ok(&["close", "--id", &net, "--now"]);
    assert_eq!(w.windows("N net"), 0);
    assert!(w.root.join("net/someone-elses.txt").exists());
    // It had reported: closing it files nothing more.
    assert!(w
        .ok(&["inbox", "--id", MANAGER])
        .contains("Nothing new for"));

    // ── `child:<project>` names it; two children there need an id ──
    w.ok(&["msg", "--id", MANAGER, "child:net", "--", "thanks"]);
    assert!(w
        .fails(&["msg", "--id", MANAGER, "child:books", "--", "x"])
        .contains("use an id"));

    // One of the two ended unreported: said without git facts, and the other is now
    // the one `child:books` means.
    wait_for("the child to be seen", || {
        w.hive(&["close", "--id", &a, "--now"]).0.then_some(())
    });
    let inbox = w.ok(&["inbox", "--id", MANAGER]);
    assert!(
        inbox.contains("NO REPORT") && inbox.contains("look at the project's files"),
        "{inbox}"
    );
    w.ok(&["msg", "--id", MANAGER, "child:books", "--", "hi"]);
    assert!(w.ok(&["inbox", "--id", &b]).contains("hi"));

    // ── A launch that fails leaves nothing behind ──
    let tmux = w.root.join("bin/tmux");
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("tmux"))
        .find(|p| p.is_file())
        .unwrap();
    std::fs::write(
        &tmux,
        format!(
            "#!/bin/sh\n[ \"$1\" = send-keys ] && exit 1\nexec '{}' \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    Command::new("chmod").arg("+x").arg(&tmux).status().unwrap();
    let before = w
        .read("home/.hive/cache/conversations.json")
        .matches(MANAGER)
        .count();
    // `net` has no session by now: the path that creates one.
    let out = w.fails(&["ask", "net", "--from", MANAGER, "--", "x"]);
    assert!(out.contains("no conversation was started"), "{out}");
    let after = w
        .read("home/.hive/cache/conversations.json")
        .matches(MANAGER)
        .count();
    assert_eq!(before, after);
    std::fs::remove_file(&tmux).unwrap();

    // ── manager → area → its child, and no deeper ──
    let grand = asked_id(&w.ok(&["ask", "net", "--from", &b, "--", "x"]));
    assert!(w
        .fails(&["ask", "books", "--from", &grand, "--", "x"])
        .contains("grandchild"));
}

/// A worktree others work in, and a registry that names a main checkout: neither goes.
#[test]
fn a_checkout_that_is_not_the_childs_is_never_deleted() {
    if Command::new("tmux").arg("-V").output().is_err() {
        assert!(std::env::var_os("CI").is_none(), "tmux is not installed");
        return;
    }
    let w = World::new("b");
    let front = w.root.join("front");
    git(&front, &["init", "-q", "-b", "main"]);
    git(&front, &["commit", "-q", "--allow-empty", "-m", "x"]);
    let wt = w.root.join("feat");
    git(
        &front,
        &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
    );
    let entry = |branch: &str, path: &Path| {
        serde_json::json!({
            "project_key": "front", "branch": branch, "worktree_type": "worktree",
            "path": path, "session_name": format!("F [front] {branch}"),
            "metadata": {}, "created_at": "2026-01-01T00:00:00Z"
        })
    };
    std::fs::write(
        w.root.join("home/.hive/cache/worktrees.json"),
        serde_json::json!({"worktrees": {
            "front/feat": entry("feat", &wt),
            "front/main": entry("main", &front),
        }})
        .to_string(),
    )
    .unwrap();

    let id = asked_id(&w.ok(&["ask", "front/feat", "--from", MANAGER, "--", "look"]));
    let line = &w.started(&id, 1)[0];
    assert!(line.contains("/feat|"), "{line}");
    // Off its mode too: the refusal isn't the mode's.
    w.ok(&["mode", "ship", "--id", &id]);
    wait_for("the child to be seen", || {
        let (ok, out) = w.hive(&["close", "--id", &id, "--now", "--delete-worktree"]);
        assert!(!ok, "{out}");
        out.contains("not its own").then_some(())
    });
    assert!(wt.is_dir());

    let out = w.fails(&["wt", "delete", "front", "main", "--force"]);
    assert!(out.contains("main checkout"), "{out}");
    assert!(front.join(".git").is_dir());
    // A real linked worktree still goes.
    w.ok(&["wt", "delete", "front", "feat", "--force"]);
    assert!(!wt.exists());
}
