//! `hive ask`, end to end: a manager in one project asks another project, the answer lands
//! in its inbox, and the child closes. A private `$HOME`, a private tmux server (its own
//! `TMUX_TMPDIR`, with `$TMUX` removed — never the server of whoever runs the tests) and a
//! fake `claude` that records how it was started.
//!
//! Needs `tmux` on PATH: skipped with a message without it, a failure in CI.

mod support;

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
        for d in [
            "bin",
            "home/.hive/cache",
            "tmux",
            "front",
            "net",
            "books",
            "wild",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        // Like Claude: its own session record and a transcript, both in its profile. Started
        // with no id (a person's `claude`), it has a record and NO transcript: Claude writes
        // that at the first prompt (measured with 2.1.353).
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
if [ -z "$id" ]; then
  # A person's plain `claude`: an id of its own (f0000000-…, from the pid), no transcript.
  id=$(printf 'f0000000-0000-4000-8000-%012d' $$)
  t=/dev/null
else
  t="$cfg/projects/$slug/$id.jsonl"
fi
[ -e "$t" ] || printf '{{"type":"user","cwd":"%s","sessionId":"%s","timestamp":"%s","message":{{"role":"user","content":"hi"}}}}\n' "$PWD" "$id" "$(date -u +%Y-%m-%dT%H:%M:%SZ)" > "$t"
printf '{{"pid":%s,"sessionId":"%s","status":"busy","startedAt":%s000}}' $$ "$id" "$(date +%s)" > "$cfg/sessions/$$.json"
printf '\n────────────────\n❯ \n────────────────\n'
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
                 [projects.wild]\nemoji = \"W\"\nproject_root = \"{r}/wild\"\n\
                 startup_command = \"claude --permission-mode auto\"\n\n\
                 [projects.gone]\nemoji = \"G\"\nproject_root = \"{r}/nowhere\"\n",
                r = root.display()
            ),
        )
        .unwrap();
        // Where Claude keeps it: the default profile trusts two folders; `work` has no file.
        trust(&root, &["front", "net"]);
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
        support::isolated(c)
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

    /// What Claude's hook sends hive, with the permission mode it is in.
    fn hook(&self, event: &str, id: &str, mode: &str, tool: &str) {
        use std::io::Write;
        let mut c = self
            .cmd(env!("CARGO_BIN_EXE_hive"))
            .args(["hook", event])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let line = serde_json::json!({
            "session_id": id, "cwd": self.root.join("wild"), "hook_event_name": event,
            "permission_mode": mode, "tool_name": tool,
        });
        writeln!(c.stdin.take().unwrap(), "{line}").unwrap();
        assert!(c.wait().unwrap().success());
    }

    /// What the fake claude running `id` says it is doing (it starts `busy`).
    fn set_status(&self, id: &str, status: &str) {
        let dir = self.root.join("home/.claude/sessions");
        wait_for("its session record", || {
            let mut found = None;
            for f in std::fs::read_dir(&dir).ok()?.flatten() {
                let t = std::fs::read_to_string(f.path()).unwrap_or_default();
                if t.contains(id) {
                    std::fs::write(f.path(), t.replace("busy", status)).unwrap();
                    found = Some(());
                }
            }
            found
        });
    }

    /// `hive <args>` with `input` on its stdin.
    fn piped(&self, args: &[&str], input: &str) -> String {
        use std::io::Write;
        use std::process::Stdio;
        let mut c = self
            .cmd(env!("CARGO_BIN_EXE_hive"))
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

/// Claude's own record, default profile: these folders were accepted.
fn trust(root: &Path, dirs: &[&str]) {
    let projects: serde_json::Map<_, _> = dirs
        .iter()
        .map(|d| {
            (
                root.join(d).to_string_lossy().into_owned(),
                serde_json::json!({ "hasTrustDialogAccepted": true }),
            )
        })
        .collect();
    std::fs::write(
        root.join("home/.claude.json"),
        serde_json::json!({ "projects": projects }).to_string(),
    )
    .unwrap();
}

/// The id `hive ask` printed in full.
fn asked_id(out: &str) -> String {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("id "))
        .unwrap_or_else(|| panic!("no id in {out}"))
        .to_string()
}

/// The id `hive msg` printed.
fn sent_id(out: &str) -> String {
    let words = out.split_whitespace();
    words
        .skip_while(|w| *w != "Sent")
        .nth(1)
        .unwrap_or_else(|| panic!("no message id in {out}"))
        .to_string()
}

/// A long plan that would do damage if any of it reached a shell.
fn nasty_plan(pwned: &Path) -> String {
    let step = "- rm \"it's here\" `touch P` $(touch P) 🧹 \\ %s ; touch P\n";
    let first = "PLAN: free \"some\" disk, it's `touch P` $(touch P) 🧹\n\n";
    format!("{first}{}LAST LINE", step.repeat(200))
        .replace("touch P", &format!("touch {}", pwned.display()))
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
    if no_tmux() {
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
    for flag in ["--model opus", "--effort low", "--permission-mode auto"] {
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
        let (a, b) = (a.join().unwrap(), b.join().unwrap());
        // Started together in one checkout: the later one is told about the earlier.
        let (ia, ib) = (asked_id(&a), asked_id(&b));
        let told = |out: &str, other: &str| {
            out.lines()
                .any(|l| l.contains("still out") && l.contains(&other[..8]))
        };
        assert!(told(&a, &ib) != told(&b, &ia), "{a}\n{b}");
        (ia, ib)
    });
    for id in [&a, &b] {
        let line = &w.started(id, 1)[0];
        assert!(line.contains("/home/.claude-work|"), "{line}");
        assert!(line.contains("--model sonnet --effort low"), "{line}");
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
    assert!(kids.contains("net") && kids.contains("opus/low"), "{kids}");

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
            "#!/bin/sh\ncase \" $* \" in *' send-keys '*) exit 1;; esac\nexec '{}' \"$@\"\n",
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

/// `--plan`: the plan reaches the manager whole, the child sleeps until the answer, and a
/// human who answers in the child's window leaves no question open.
#[test]
fn a_plan_goes_to_the_manager_and_its_answer_comes_back() {
    if no_tmux() {
        return;
    }
    let w = World::new("m");
    trust(&w.root, &["wild", "front"]);
    // The manager has a window, for the pointer to be typed into.
    let manager = asked_id(&w.ok(&["ask", "front", "--from", MANAGER, "--", "manage"]));
    w.started(&manager, 1);
    let both = w.fails(&["ask", "wild", "--plan", "--plan-mode", "--", "x"]);
    assert!(both.contains("cannot be used with"), "{both}");
    let out = w.ok(&[
        "ask",
        "wild",
        "--plan",
        "--from",
        &manager,
        "--",
        "Free disk",
    ]);
    assert!(out.contains("you can't approve it"), "{out}");
    let id = asked_id(&out);
    assert!(w.started(&id, 1)[0].contains("--permission-mode auto"));
    assert_eq!(w.overlay(&id)["permission_mode"], "auto");
    assert!(w
        .read(&format!("home/.hive/cache/prompts/{id}.txt"))
        .contains("PLAN FIRST"));
    let children = || w.ok(&["children", "--id", &manager]);
    let seen = || {
        wait_for("the child to be seen", || {
            children().contains("working").then_some(())
        })
    };
    seen();

    // ── Sent: whole in the inbox, only a pointer in the window ──
    let pwned = w.root.join("pwned");
    let plan = nasty_plan(&pwned);
    let send = ["msg", "parent", "--id", &id, "--wait", "-"];
    w.set_status(&id, "idle");
    let first = sent_id(&w.piped(&send, &plan));
    let inbox = w.read(&format!("home/.hive/cache/inbox/{manager}.jsonl"));
    let line: serde_json::Value = serde_json::from_str(inbox.lines().last().unwrap()).unwrap();
    assert_eq!(line["body"], plan.as_str());
    let shown = w.ok(&["inbox", "--id", &manager, "--peek"]);
    assert!(
        shown.contains("LAST LINE") && shown.contains("only the human can approve it"),
        "{shown}"
    );
    let typed = wait_for("the pointer in the manager's window", || {
        let out = w
            .cmd("tmux")
            .args(["capture-pane", "-p", "-J", "-t", "=F front:"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.contains("run `hive inbox`").then_some(text)
    });
    assert!(
        typed.contains("(reply needed): \"PLAN: free") && !typed.contains("LAST LINE"),
        "{typed}"
    );

    // ── It waits, asleep, and both listings say for what ──
    let waits = format!("asleep, waiting for the human's answer to its plan ({first})");
    assert!(children().contains(&waits), "{}", children());
    let overview = w.ok(&["overview", "--project", "wild"]);
    assert!(overview.contains(&waits), "{overview}");

    // ── The answer wakes it, still in auto ──
    w.piped(
        &["msg", "--id", &manager, "--reply-to", &first, "-"],
        "The human said: \"yes, but keep `~/x`\"",
    );
    let line = w.started(&id, 2)[1].clone();
    assert!(
        line.contains("--resume") && line.contains("--permission-mode auto"),
        "{line}"
    );
    seen();
    assert!(!children().contains("waiting"), "{}", children());

    // ── Answered in the child's own window: it closes the question itself ──
    w.set_status(&id, "idle");
    let second = sent_id(&w.piped(&send, "**Plan:** the revised one"));
    w.ok(&["stage", "now", "--id", &id]);
    w.started(&id, 3);
    let peek = || w.ok(&["inbox", "--id", &manager, "--peek"]);
    assert!(peek().contains("Owed replies (1)"), "{}", peek());
    assert!(w
        .fails(&["msg", "--id", &id, "--reply-to", "m_00000000", "--", "x"])
        .contains("neither received nor sent"));
    let out = w.ok(&[
        "msg",
        "--id",
        &id,
        "--reply-to",
        &second,
        "--",
        "Answered in my window: yes",
    ]);
    assert!(out.contains(&format!("to {}", &manager[..8])), "{out}");
    assert!(!peek().contains("Owed"), "{}", peek());
    assert!(!children().contains("answer to its plan"), "{}", children());
    // Read together, the settled plan asks for nothing.
    let all = w.ok(&["inbox", "--id", &manager, "--all"]);
    assert!(
        all.contains("the revised one") && all.contains("· answered"),
        "{all}"
    );
    assert!(!all.contains("only the human can approve it"), "{all}");
    assert!(!pwned.exists(), "something in the plan was run");

    // ── Closed in the turn that asked: it is not frozen for an answer that won't come ──
    let out = w.ok(&["wait", "--reply", &second, "--id", &id, "--now"]);
    assert!(out.contains("Not waiting"), "{out}");

    // ── A manager asleep until every child is done wakes for a plan ──
    let wait = ["wait", "--all", "--id", &manager, "--now"];
    w.set_status(&manager, "idle");
    let out = w.ok(&wait);
    assert!(out.contains("sleeps — waiting (--all)"), "{out}");
    let third = sent_id(&w.piped(&send, "PLAN: one more"));
    assert!(w.started(&manager, 2)[1].contains("--resume"));
    w.ok(&["inbox", "--id", &manager]);
    let no = w.fails(&wait);
    assert!(no.contains("answer first") && no.contains(&third), "{no}");
}

/// `--plan-mode`, a folder Claude doesn't trust yet, and two children in one checkout.
#[test]
fn a_plan_child_waits_for_the_human_and_comes_back_as_it_was() {
    if no_tmux() {
        return;
    }
    let w = World::new("p");
    let ask = |flags: &[&str]| {
        let mut a = vec!["ask", "wild", "--from", MANAGER];
        a.extend(flags);
        a.extend(["--", "Free", "some", "disk"]);
        w.ok(&a)
    };

    // ── Never opened there: nothing starts, nothing is recorded, trust is not written ──
    let before = w.read("home/.claude.json");
    let no = w.fails(&["ask", "wild", "--from", MANAGER, "--", "x"]);
    assert!(no.contains("never been told to trust 'wild'"), "{no}");
    assert!(
        no.contains(&format!("cd {}/wild && claude", w.root.display())),
        "{no}"
    );
    assert_eq!(w.read("started"), "");
    assert_eq!(w.windows("W wild"), 0);
    assert!(!w
        .read("home/.hive/cache/conversations.json")
        .contains(MANAGER));
    assert_eq!(w.read("home/.claude.json"), before);
    // A profile with no record at all can't be judged: started, and said.
    let books = w.ok(&["ask", "books", "--from", MANAGER, "--", "x"]);
    assert!(
        books.contains("couldn't tell whether Claude trusts"),
        "{books}"
    );

    // One with a record: the command names the profile the answer has to land in.
    let work = w.root.join("home/.claude-work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::copy(w.root.join("home/.claude.json"), work.join(".claude.json")).unwrap();
    let no = w.fails(&["ask", "books", "--from", MANAGER, "--", "x"]);
    assert!(
        no.contains(&format!("CLAUDE_CONFIG_DIR={} claude", work.display())),
        "{no}"
    );

    // ── In plan mode, over the project's own flag ──
    trust(&w.root, &["wild", "front"]);
    let out = ask(&["--plan-mode"]);
    assert!(out.contains("plan mode") && !out.contains("note:"), "{out}");
    let id = asked_id(&out);
    let line = w.started(&id, 1)[0].clone();
    assert!(
        line.contains("--permission-mode auto") && line.contains("--permission-mode plan"),
        "{line}"
    );
    assert!(
        line.find("--permission-mode auto") < line.find("--permission-mode plan"),
        "the last one wins: {line}"
    );
    assert!(w
        .read(&format!("home/.hive/cache/prompts/{id}.txt"))
        .contains("PLAN MODE"));
    assert_eq!(w.overlay(&id)["permission_mode"], "plan");

    // ── A second one in the same checkout is started, and told about the first ──
    let out = ask(&[]);
    assert!(
        out.contains("still out in this same checkout") && out.contains(&id[..8]),
        "{out}"
    );
    let second = asked_id(&out);
    w.started(&second, 1);
    w.ok(&["report", "--id", &second, "--", "done"]);
    // Reported but still at it (given more work): named. Idle: no longer.
    let out = ask(&[]);
    assert!(out.contains(&second[..8]), "{out}");
    w.set_status(&second, "idle");
    // Another checkout: not concerned.
    let out = ask(&[]);
    assert!(
        out.contains(&id[..8]) && !out.contains(&second[..8]),
        "{out}"
    );
    assert!(!w
        .ok(&["ask", "front", "--from", MANAGER, "--", "x"])
        .contains("note:"));

    // ── Its plan is up: `hive children` says whose move it is ──
    w.hook("PermissionRequest", &id, "plan", "ExitPlanMode");
    w.set_status(&id, "waiting");
    let kids = w.ok(&["children", "--id", MANAGER]);
    assert!(
        kids.contains("waiting for the human to approve its plan, in its window ('W wild' window"),
        "{kids}"
    );

    // Its hook entry is pruned after 10 minutes, and a plan waits longer: the open call is
    // in the transcript. A late notification recreates the entry without the prompt.
    let slug = w.root.join("wild").to_string_lossy().replace('/', "-");
    let transcript = w
        .root
        .join(format!("home/.claude/projects/{slug}/{id}.jsonl"));
    let call = r#"{"type":"assistant","timestamp":"2026-01-01T00:00:00Z","message":{"content":[{"type":"tool_use","id":"t","name":"ExitPlanMode","input":{}}]}}"#;
    let mut t = std::fs::read_to_string(&transcript).unwrap();
    t.push_str(call);
    t.push('\n');
    std::fs::write(&transcript, t).unwrap();
    std::fs::write(
        w.root.join("home/.hive/cache/state.json"),
        r#"{"sessions":{}}"#,
    )
    .unwrap();
    for _ in 0..2 {
        let kids = w.ok(&["children", "--id", MANAGER]);
        assert!(
            kids.contains("waiting for the human to approve its plan"),
            "{kids}"
        );
        w.hook("Notification", &id, "plan", "");
    }

    // ── Frozen while planning: it comes back planning ──
    let refreeze = |n: usize| {
        wait_for("the child to be seen", || {
            w.hive(&["freeze", "--id", &id, "--now"]).0.then_some(())
        });
        w.ok(&["stage", "now", "--id", &id]);
        w.started(&id, n)[n - 1].clone()
    };
    let line = refreeze(2);
    assert!(
        line.contains("--resume") && line.contains("--permission-mode plan"),
        "{line}"
    );

    // ── Approved: it comes back in what the human picked ──
    w.hook("PostToolUse", &id, "auto", "Bash");
    assert_eq!(
        w.overlay(&id)["permission_mode"],
        "plan",
        "not read on every tool"
    );
    w.hook("PostToolUse", &id, "auto", "ExitPlanMode");
    let line = refreeze(3);
    assert!(
        line.contains("--permission-mode auto") && !line.contains("plan"),
        "{line}"
    );
    w.hook("Stop", &id, "default", "");
    assert_eq!(w.overlay(&id)["permission_mode"], "default");

    // ── Nothing would hold it to a plan ──
    let toml = w.read("home/.hive/projects.toml").replace(
        "claude --permission-mode auto",
        "claude --dangerously-skip-permissions",
    );
    std::fs::write(w.root.join("home/.hive/projects.toml"), toml).unwrap();
    assert!(w
        .fails(&["ask", "wild", "--plan-mode", "--from", MANAGER, "--", "x"])
        .contains("skips all permission checks"));
}

/// A coordinator's own project is a target like any other.
#[test]
fn a_conversation_can_ask_its_own_project() {
    if no_tmux() {
        return;
    }
    let w = World::new("o");
    let root = asked_id(&w.ok(&["ask", "front", "--from", MANAGER, "--", "coordinate"]));
    w.started(&root, 1);
    let out = w.ok(&["ask", "front", "--from", &root, "--", "a", "one-off"]);
    let child = asked_id(&out);
    w.started(&child, 1);
    assert!(
        !out.contains("still out"),
        "it is not told about itself: {out}"
    );
    assert_eq!(w.overlay(&child)["reports_to"], root.as_str());
    assert_eq!(w.windows("F front"), 2, "a window beside it, no worktree");
    w.ok(&["report", "--id", &child, "--", "Done: 3 files."]);
    assert!(w.ok(&["inbox", "--id", &root]).contains("Done: 3 files."));
    wait_for("the child to be seen", || {
        w.hive(&["close", "--id", &child, "--now"]).0.then_some(())
    });
    assert_eq!(w.windows("F front"), 1);
}

/// A worktree others work in, and a registry that names a main checkout: neither goes.
#[test]
fn a_checkout_that_is_not_the_childs_is_never_deleted() {
    if no_tmux() {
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

/// A person opens `claude` beside a coordinator whose asked child has just closed: the
/// window is a conversation of its own. It was listed as that child, under the coordinator:
/// it has no transcript before its first prompt, and the child's was the newest one free.
#[test]
fn a_window_a_person_opens_is_not_the_child_that_closed_there() {
    if no_tmux() {
        return;
    }
    let w = World::new("f");
    let front = w.root.join("front");
    // `tmux <how> -c <front> <command>`, on the private server.
    let window = |how: &[&str], command: &str| {
        let mut tmux = w.cmd("tmux");
        tmux.args(how).arg("-c").arg(&front).arg(command);
        assert!(tmux.output().unwrap().status.success());
    };
    let coordinator = format!("claude --session-id {MANAGER}");
    window(&["new-session", "-d", "-s", "F front"], &coordinator);
    let child = asked_id(&w.ok(&["ask", "front", "--from", MANAGER, "--", "x"]));
    wait_for("the child to be seen", || {
        w.hive(&["close", "--id", &child, "--now"]).0.then_some(())
    });
    assert_eq!(w.windows("F front"), 1);

    window(&["new-window", "-d", "-t", "=F front:"], "claude");
    // Its own row, not the child's: until Claude's record is there, a guess is all hive has.
    let own = |r: &serde_json::Value| r["id"].as_str().is_some_and(|i| i.starts_with("f0000000"));
    let (live, rows) = wait_for("the new window to have a row of its own", || {
        let all: serde_json::Value = serde_json::from_str(&w.ok(&["overview", "--json"])).unwrap();
        let rows = all["projects"][0]["places"][0]["conversations"].clone();
        let rows = rows.as_array()?.clone();
        rows.iter().any(own).then_some((all["live"].clone(), rows))
    });
    assert_eq!(live, 2, "{rows:#?}");
    let row = |id: &str| rows.iter().find(|r| r["id"] == id);
    assert_eq!(row(&child).unwrap()["state"], "closed", "{rows:#?}");
    let new = rows.iter().find(|r| own(r)).unwrap();
    assert!(new["spawned_by"].is_null(), "{new}");
    assert_ne!(new["state"], "closed", "{new}");
    // Nothing is kept for a window that may close without a word.
    assert!(w.overlay(new["id"].as_str().unwrap()).is_null());
}
