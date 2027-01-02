//! The remote view, step 1 ("See") — the two-home test.
//!
//! Two `$HOME` directories stand in for two machines, A and B. Each has a private tmux
//! server (its own `TMUX_TMPDIR`, with `$TMUX` removed — never the tmux server of whoever
//! runs the tests), its own `hive web` on a free port, and a `[[remotes]]` entry for the
//! other one. A fake `claude` stands in for the real one: like it, it writes its own
//! `sessions/<pid>.json`, without which a window is not seen as running.
//!
//! Needs `tmux` on PATH. Without it the test is skipped with a message, except in CI,
//! where a missing tmux is a failure (the workflow installs it).

mod support;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use support::hive_cmd;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn http(port: u16, method: &str, path: &str, body: &str) -> String {
    let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return String::new();
    };
    s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
    let _ = write!(
        s,
        "{method} {path} HTTP/1.0\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    String::from_utf8_lossy(&out)
        .split_once("\r\n\r\n")
        .map(|x| x.1.to_string())
        .unwrap_or_default()
}

fn get_json(port: u16, path: &str) -> serde_json::Value {
    serde_json::from_str(&http(port, "GET", path, "")).unwrap_or(serde_json::Value::Null)
}

fn post(port: u16, path: &str, body: serde_json::Value) -> serde_json::Value {
    let out = http(port, "POST", path, &body.to_string());
    serde_json::from_str(&out).unwrap_or_else(|_| panic!("{path} answered {out:?}"))
}

/// A GET as the phone page sends it: (status, headers, body).
fn ask(port: u16, path: &str, headers: &[(&str, &str)]) -> (u16, HashMap<String, String>, Vec<u8>) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
    let extra: String = headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    write!(s, "GET {path} HTTP/1.0\r\nHost: localhost\r\n{extra}\r\n").unwrap();
    let mut out = Vec::new();
    s.read_to_end(&mut out).unwrap();
    let end = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&out[..end]).into_owned();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
        .collect();
    (status.parse().unwrap(), headers, out[end + 4..].to_vec())
}

/// Poll `f` until it returns `Some`, for up to 30 s.
fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let t = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(t.elapsed() < Duration::from_secs(30), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// One stand-in machine.
struct Home {
    home: PathBuf,
    tmux: PathBuf,
    path: String,
    port: u16,
    web: Option<std::process::Child>,
}

impl Home {
    fn new(root: &Path, name: &str, path: &str) -> Home {
        let home = root.join(name);
        // Short on purpose: a tmux socket path is limited to about 104 bytes.
        let tmux = root.join(format!("t{name}"));
        for d in [&home, &tmux] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::create_dir_all(home.join(".hive/cache")).unwrap();
        Home {
            home,
            tmux,
            path: path.to_string(),
            port: free_port(),
            web: None,
        }
    }

    /// A command that runs "on this machine": its home, its tmux server, nobody else's.
    fn env(&self, mut c: Command) -> Command {
        c.env("HOME", &self.home)
            .env("PATH", &self.path)
            .env("SHELL", "/bin/sh")
            .env("TMUX_TMPDIR", &self.tmux)
            .env("HIVE_NO_NOTIFY", "1")
            // Stands in for ssh: runs what it is given "on B" (see the test).
            .env("HIVE_SSH", self.home.with_file_name("bin").join("fake-ssh"))
            // Session names carry an emoji; without a UTF-8 locale tmux prints it as `_`.
            .env(
                "LC_ALL",
                if cfg!(target_os = "macos") {
                    "en_US.UTF-8"
                } else {
                    "C.UTF-8"
                },
            )
            .env_remove("TMUX")
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .env_remove("CLAUDE_CONFIG_DIR");
        support::isolated(c)
    }

    fn tmux(&self, args: &[&str]) -> String {
        let out = self.env(Command::new("tmux")).args(args).output().unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn hive(&self, args: &[&str]) -> (bool, String) {
        let out = self.env(hive_cmd()).args(args).output().unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    fn start_web(&mut self) {
        let child = self
            .env(hive_cmd())
            .args([
                "web",
                "--port",
                &self.port.to_string(),
                "--bind",
                "127.0.0.1",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        self.web = Some(child);
        let port = self.port;
        wait_for("web server up", || {
            std::net::TcpStream::connect(("127.0.0.1", port)).ok()
        });
    }

    fn stop_web(&mut self) {
        if let Some(mut c) = self.web.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// A transcript for `id`, launched in `cwd`, last used just now.
    fn transcript(&self, id: &str, cwd: &Path) -> PathBuf {
        self.transcript_used_at(id, cwd, &chrono::Utc::now().to_rfc3339())
    }

    /// A transcript whose one entry is stamped `used`: the entry's time, not the
    /// file's, is what bounds a closed conversation.
    fn transcript_used_at(&self, id: &str, cwd: &Path, used: &str) -> PathBuf {
        let slug = cwd.to_str().unwrap().replace('/', "-");
        let dir = self.home.join(".claude/projects").join(slug);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{id}.jsonl"));
        std::fs::write(
            &file,
            format!(
                "{{\"type\":\"user\",\"cwd\":\"{}\",\"sessionId\":\"{id}\",\
                 \"timestamp\":\"{}\",\
                 \"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n",
                cwd.display(),
                used
            ),
        )
        .unwrap();
        file
    }

    /// Start a (fake) Claude for `id` in a window of tmux session `session`.
    fn run_claude(&self, session: &str, id: &str, cwd: &Path) {
        self.transcript(id, cwd);
        let cmd = format!("claude --resume {id}");
        let has = self
            .env(Command::new("tmux"))
            .args(["has-session", "-t", &format!("={session}")])
            .output()
            .unwrap()
            .status
            .success();
        let cwd = cwd.to_str().unwrap();
        if has {
            self.tmux(&[
                "new-window",
                "-d",
                "-t",
                &format!("={session}:"),
                "-c",
                cwd,
                &cmd,
            ]);
        } else {
            self.tmux(&["new-session", "-d", "-s", session, "-c", cwd, &cmd]);
        }
    }

    fn windows(&self) -> Vec<String> {
        self.tmux(&[
            "list-windows",
            "-a",
            "-F",
            "#{session_name}:#{window_index}",
        ])
        .lines()
        // A view session shows the same windows again; it is not a window of its own.
        .filter(|l| !l.starts_with("__hive_view_"))
        .map(str::to_string)
        .collect()
    }

    fn cache(&self, file: &str) -> String {
        std::fs::read_to_string(self.home.join(".hive/cache").join(file)).unwrap_or_default()
    }

    fn remotes(&self, text: &str) {
        std::fs::write(self.home.join(".hive/config.toml"), text).unwrap();
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        self.stop_web();
        support::kill_server(&self.tmux);
    }
}

/// The local index of the attach window named `name`.
fn other_local_index(h: &Home, name: &str) -> String {
    h.tmux(&[
        "list-windows",
        "-t",
        "=__hive_remote",
        "-F",
        "#{window_index}|#{window_name}",
    ])
    .lines()
    .find_map(|l| {
        l.split_once('|')
            .filter(|(_, n)| *n == name)
            .map(|(i, _)| i.to_string())
    })
    .unwrap_or_else(|| panic!("no attach window named {name}"))
}

struct RemoveDir(PathBuf);
impl Drop for RemoveDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The session named `name` in a machine's `/api/active`.
fn session<'a>(active: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
    active.as_array()?.iter().find(|s| s["name"] == name)
}

fn window_ids(session: &serde_json::Value) -> Vec<String> {
    session["windows"]
        .as_array()
        .map(|w| {
            w.iter()
                .filter_map(|w| w["session_id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn conversation<'a>(convs: &'a serde_json::Value, id: &str) -> Option<&'a serde_json::Value> {
    convs.as_array()?.iter().find(|c| c["id"] == id)
}

const A_LIVE: &str = "aaaaaaaa-1111-4111-8111-111111111111";
const B_LIVE: &str = "bbbbbbbb-1111-4111-8111-111111111111";
const B_FROZEN: &str = "bbbbbbbb-2222-4222-8222-222222222222";
const B_CLOSED: &str = "bbbbbbbb-3333-4333-8333-333333333333";
const B_OLD: &str = "bbbbbbbb-4444-4444-8444-444444444444";
/// Both machines have a session by this name. Nothing aimed at B's may land on A's.
const SESSION: &str = "🐝 work";

#[test]
fn two_homes_see_each_others_conversations_and_cannot_act_on_them() {
    if Command::new("tmux").arg("-V").output().is_err() {
        assert!(
            std::env::var_os("CI").is_none(),
            "tmux is not installed: the CI workflow must install it for this test"
        );
        eprintln!("skipped: tmux is not installed");
        return;
    }
    // Canonical (`/private/tmp` on macOS): a pane's cwd is the resolved path, and a
    // transcript is filed under the slug of the directory Claude was launched in.
    let root = std::fs::canonicalize("/tmp")
        .unwrap()
        .join(format!("hive-2h-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // Declared before the homes, so it is dropped after them — also when an assertion
    // fails: the tmux servers go first, then the directory they lived in.
    let _cleanup = RemoveDir(root.clone());
    let bin = root.join("bin");
    let work = root.join("work");
    for d in [&bin, &work] {
        std::fs::create_dir_all(d).unwrap();
    }
    // The fake Claude: records itself as Claude does, then stays up.
    let fake = bin.join("claude");
    std::fs::write(
        &fake,
        "#!/bin/sh\nmkdir -p \"$HOME/.claude/sessions\"\n\
         printf '{\"pid\":%s,\"sessionId\":\"%s\",\"status\":\"busy\"}' $$ \"$2\" \
         > \"$HOME/.claude/sessions/$$.json\"\nsleep 600\n",
    )
    .unwrap();
    Command::new("chmod").arg("+x").arg(&fake).status().unwrap();
    // The fake ssh: its last argument is what the remote shell would run. Run it under
    // B's home and B's tmux server, and without `$TMUX` — a real ssh carries none across.
    let fake_ssh = bin.join("fake-ssh");
    std::fs::write(
        &fake_ssh,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\nfor a; do last=$a; done\n\
             exec env -u TMUX HOME='{home}' TMUX_TMPDIR='{tmux}' sh -c \"$last\"\n",
            log = root.join("ssh-args").display(),
            home = root.join("b").display(),
            tmux = root.join("tb").display(),
        ),
    )
    .unwrap();
    Command::new("chmod")
        .arg("+x")
        .arg(&fake_ssh)
        .status()
        .unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let mut a = Home::new(&root, "a", &path);
    let mut b = Home::new(&root, "b", &path);

    // B knows the directory as a project (whose session is the one named below): a closed
    // conversation is resumed into its project's session, and has to have one.
    std::fs::write(
        b.home.join(".hive/projects.toml"),
        format!(
            "[projects.work]\nemoji = \"🐝\"\nproject_root = \"{}\"\n",
            work.display()
        ),
    )
    .unwrap();
    // ── B: one running, one frozen, one closed, one closed long ago ──
    b.run_claude(SESSION, B_LIVE, &work);
    // A second, plain window in the same session: two views of one session must be able
    // to show different windows.
    b.tmux(&[
        "new-window",
        "-d",
        "-t",
        &format!("={SESSION}:"),
        "sleep 600",
    ]);
    b.transcript(B_FROZEN, &work);
    b.transcript(B_CLOSED, &work);
    // Touched just now, like every transcript Claude re-stamps: the age is the entry's.
    b.transcript_used_at(B_OLD, &work, "2026-01-01T00:00:00Z");
    let frozen_json = format!(
        "{{\"frozen\":{{\"{B_FROZEN}\":{{\"session_name\":\"{SESSION}\",\"window_name\":\"w\",\
         \"window_index\":\"5\",\"cwd\":\"{}\",\"claude_session_id\":\"{B_FROZEN}\",\
         \"note\":\"parked on b\",\"frozen_at\":\"2026-11-20T10:00:00Z\"}}}}}}",
        work.display()
    );
    std::fs::write(b.home.join(".hive/cache/frozen.json"), &frozen_json).unwrap();

    // ── A: its own running conversation, in a session of the SAME name ──
    a.run_claude(SESSION, A_LIVE, &work);

    // ── Each registers the other. A's config is one the earlier build wrote: old fields
    //    and all, plus a remote nothing listens on. ──
    a.remotes(&format!(
        "[web]\naccept_boxes = true\nport = {}\n\n[sandbox]\nenabled = false\n\n\
         [[remotes]]\nname = \"b\"\nssh = \"x@b\"\napi = \"http://127.0.0.1:{}\"\n\
         hive_path = \"/opt/hive-boxes\"\n\n\
         [[remotes]]\nname = \"dead\"\nssh = \"x@dead\"\napi = \"http://127.0.0.1:{}\"\n",
        a.port,
        b.port,
        free_port()
    ));
    b.remotes(&format!(
        "[[remotes]]\nname = \"a\"\nssh = \"x@a\"\napi = \"http://127.0.0.1:{}\"\n",
        a.port
    ));
    // And an overlay the earlier build wrote on A, with its `location`.
    std::fs::write(
        a.home.join(".hive/cache/conversations.json"),
        format!("{{\"conversations\":{{\"{A_LIVE}\":{{\"note\":\"mine\",\"location\":\"b\"}}}}}}"),
    )
    .unwrap();
    b.start_web();
    a.start_web();
    let (pa, pb) = (a.port, b.port);
    let listed = format!("{SESSION} @b");

    // ── 1. B's running, frozen and closed conversations are listed on A ──
    let active = wait_for("A lists B's running conversation", || {
        let v = get_json(pa, "/api/active");
        let both = session(&v, &listed).is_some_and(|s| window_ids(s) == [B_LIVE])
            && session(&v, SESSION).is_some_and(|s| window_ids(s) == [A_LIVE]);
        both.then_some(v)
    });
    let theirs = session(&active, &listed).unwrap();
    assert_eq!(theirs["host"], "b");
    assert!(theirs["unreachable"].is_null(), "B answers");
    let mine = session(&active, SESSION).unwrap();
    assert!(
        mine["host"].is_null(),
        "A's own session of the same name is A's"
    );

    let convs = get_json(pa, "/api/conversations");
    let row = |id: &str| conversation(&convs, id).unwrap_or_else(|| panic!("{id} not on A"));
    assert_eq!(row(B_LIVE)["host"], "b");
    assert_eq!(row(B_LIVE)["lifecycle"], "live");
    assert_eq!(row(B_FROZEN)["host"], "b");
    assert_eq!(row(B_FROZEN)["frozen"], true);
    assert_eq!(row(B_FROZEN)["frozen_note"], "parked on b");
    assert_eq!(row(B_CLOSED)["host"], "b");
    assert_eq!(row(B_CLOSED)["lifecycle"], "closed");
    assert!(
        conversation(&convs, B_OLD).is_none(),
        "closed 11 months ago: past the 14 days B reports"
    );
    assert!(row(A_LIVE)["host"].is_null());
    assert_eq!(row(A_LIVE)["note"], "mine", "the old overlay loaded");
    // The board carries them too, tagged, and the pages still serve.
    let board = get_json(pa, "/api/board");
    let card = board
        .as_array()
        .and_then(|c| c.iter().find(|c| c["id"] == B_LIVE))
        .expect("B's running conversation is a card on A's board");
    assert_eq!(card["host"], "b");
    assert!(http(pa, "GET", "/", "").contains("<html"));
    assert!(http(pa, "GET", "/board", "").contains("<html"));

    // ── 2. The other direction, and no row ever travels in a circle ──
    let listed_a = format!("{SESSION} @a");
    wait_for("B lists A's running conversation", || {
        let v = get_json(pb, "/api/active");
        session(&v, &listed_a)
            .is_some_and(|s| s["host"] == "a" && window_ids(s) == [A_LIVE])
            .then_some(())
    });
    for _ in 0..4 {
        let from_a = http(pa, "GET", "/api/registry", "");
        let from_b = http(pb, "GET", "/api/registry", "");
        assert!(
            from_a.contains(A_LIVE) && !from_a.contains("bbbbbbbb"),
            "{from_a}"
        );
        assert!(
            from_b.contains(B_LIVE) && !from_b.contains("aaaaaaaa"),
            "{from_b}"
        );
        assert!(!from_a.contains("\"host\"") && !from_b.contains("\"host\""));
        assert!(!from_b.contains(B_OLD), "the 14 days are B's to apply");
        std::thread::sleep(Duration::from_millis(700));
    }
    let (ok, out) = a.hive(&["remote", "list"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("@b") && out.contains("1 running · 1 frozen · 1 closed"),
        "{out}"
    );
    assert!(
        out.contains("@dead") && out.contains("not answering"),
        "{out}"
    );

    // ── 3. What is refused from A: destroying, forking or moving B's conversations,
    //       and any request that names A's own session beside one of B's ids. (What CAN
    //       be asked of B — open, send, freeze, thaw, resume — is in 3b and 5b.) ──
    let b_before = (b.windows(), b.cache("frozen.json"));
    let a_before = a.windows();
    assert_eq!(a_before.len(), 1);
    let refused = |path: &str, body: serde_json::Value| {
        let v = post(pa, path, body.clone());
        let err = v["error"].as_str().unwrap_or_default().to_string();
        assert!(
            err.contains("runs on b, not here"),
            "{path} {body} was not refused: {v}"
        );
        assert_ne!(v["ok"], true, "{path}");
    };
    let window = theirs["windows"][0].clone();
    // A freeze that names A's OWN session of that name and, beside it, B's id: refused,
    // not sent to B either.
    refused(
        "/api/freeze",
        serde_json::json!({"session": SESSION, "window_index": "0", "window_name": "w",
            "cwd": work, "session_id": B_LIVE, "note": "from a"}),
    );
    // Another machine's windows are not ours to destroy, and nothing project-level here
    // applies to its conversations.
    refused("/api/kill-session", serde_json::json!({"session": listed}));
    refused("/api/close-window", serde_json::json!({"id": B_LIVE}));
    refused("/api/fork", serde_json::json!({"id": B_LIVE}));
    for stage in ["waiting", "later", "done", "now"] {
        refused(
            "/api/stage",
            serde_json::json!({"id": B_LIVE, "stage": stage}),
        );
    }
    refused(
        "/api/stage",
        serde_json::json!({"id": B_FROZEN, "stage": "now"}),
    );
    refused("/api/connect", serde_json::json!({"session_name": listed}));
    refused(
        "/api/conv-notes",
        serde_json::json!({"id": B_LIVE, "notes": "x"}),
    );
    refused(
        "/api/todo-dispatch",
        serde_json::json!({"session": listed, "text": "x", "mode": "send"}),
    );
    // Reads that would look on THIS disk for another machine's conversation.
    for path in [
        format!("/api/conv-stats?id={B_LIVE}"),
        format!("/api/conv-work?id={B_LIVE}"),
        format!("/api/conv-notes?id={B_LIVE}"),
    ] {
        let v = get_json(pa, &path);
        assert!(
            v["error"].as_str().is_some_and(|e| e.contains("runs on b")),
            "{path}: {v}"
        );
    }
    // What B itself answers is passed on: its conversation's messages, as B reads them.
    let chat = get_json(pa, "/api/messages?session=%F0%9F%90%9D%20work%20%40b");
    assert_eq!(chat[0]["text"], "hi", "{chat}");

    // The phone page gets a chat once and then what is new, from B itself and through A.
    // Both read B's transcript, so both see the lines added here.
    let slug = work.to_str().unwrap().replace('/', "-");
    let b_transcript = b
        .home
        .join(format!(".claude/projects/{slug}/{B_LIVE}.jsonl"));
    let add = |text: &str| {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&b_transcript)
            .unwrap();
        let line =
            serde_json::json!({"type": "user", "message": {"role": "user", "content": text}});
        f.write_all(format!("{line}\n").as_bytes()).unwrap();
    };
    let count = chat.as_array().unwrap().len();
    add("second");
    for (i, (port, path)) in [
        (pb, "/api/messages?session=%F0%9F%90%9D%20work"),
        (pa, "/api/messages?session=%F0%9F%90%9D%20work%20%40b"),
    ]
    .into_iter()
    .enumerate()
    {
        let (status, h, body) = ask(port, path, &[]);
        let list: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!((status, list.len()), (200, count + 1 + i));
        assert!(!h.contains_key("x-hive-from"), "{h:?}");
        assert_eq!(h["cache-control"], "no-store");
        let held = [
            ("If-None-Match", h["etag"].as_str()),
            ("X-Hive-Have", h["x-hive-have"].as_str()),
        ];
        let (status, _, body) = ask(port, path, &held);
        assert_eq!((status, body.len()), (304, 0));
        add("one more");
        let (status, h, body) = ask(port, path, &held);
        let tail: Vec<serde_json::Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!((status, tail.len()), (200, 2), "{tail:?}");
        assert_eq!(h["x-hive-from"], (list.len() - 1).to_string());
        assert_eq!(tail[0], list[list.len() - 1]);
        assert_eq!(tail[1]["text"], "one more");
    }
    // The list leaves the processes out; the info window still gets them.
    let active = get_json(pb, "/api/active");
    let row = session(&active, SESSION).unwrap();
    assert_eq!(row["processes"], serde_json::json!([]));
    let info = get_json(pb, "/api/session-info?session=%F0%9F%90%9D%20work");
    assert!(!info["processes"].as_array().unwrap().is_empty(), "{info}");
    // The pages and the lists: the same tag again is a 304, and gzip only for who takes it.
    let (_, h, plain) = ask(pa, "/", &[]);
    assert!(!h.contains_key("content-encoding"));
    let (_, z, small) = ask(pa, "/", &[("Accept-Encoding", "gzip, deflate")]);
    assert_eq!(z["content-encoding"], "gzip");
    assert!(small.len() < plain.len() / 2);
    assert_eq!(ask(pa, "/", &[("If-None-Match", &h["etag"])]).0, 304);
    // The page knows which one it is, and the list it polls says which one the server has.
    let id = ask(pa, "/api/active", &[]).1["x-hive-page"].clone();
    let page = String::from_utf8_lossy(&plain);
    assert!(page.contains(&format!("const PAGE_ID = '{id}';")), "{id}");
    wait_for("the list stands still between two polls", || {
        let (_, h, _) = ask(pa, "/api/active", &[]);
        let (status, same, _) = ask(pa, "/api/active", &[("If-None-Match", &h["etag"])]);
        (status == 304 && same["x-hive-page"] == id).then_some(())
    });

    // The command line on A: a one-shot never sees a remote row, and says where it is.
    for args in [
        vec!["freeze", "--now", "--id", B_LIVE],
        vec!["close", "--now", "--id", B_LIVE],
        vec!["stage", "done", "--now", "--id", B_LIVE],
        vec!["stage", "later", "--id", B_FROZEN],
        vec!["fork", "--id", B_LIVE],
        vec!["read", B_LIVE],
    ] {
        let (ok, out) = a.hive(&args);
        assert!(!ok, "hive {args:?} succeeded: {out}");
        assert!(out.contains("runs on b, not here"), "hive {args:?}: {out}");
    }
    let (_, listing) = a.hive(&["conversations", "--list"]);
    assert!(
        !listing.contains("bbbbbbbb"),
        "a one-shot lists this machine only"
    );

    // The overview only lists, so it does show them, from A's saved snapshot.
    let (ok, text) = a.hive(&["overview"]);
    assert!(ok, "{text}");
    let rows = text.matches("- bbbbbbbb ").count();
    assert_eq!(rows, 3, "running, frozen and closed: {text}");
    assert!(
        text.contains(" @b\n") && text.contains("note: @b is another machine"),
        "{text}"
    );
    assert!(!text.contains("when last seen"), "B answers: {text}");

    // Nothing moved on either machine, and A recorded nothing about B's conversations.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        a.windows(),
        a_before,
        "A's own window of the same session name"
    );
    assert_eq!((b.windows(), b.cache("frozen.json")), b_before);
    assert!(!a.cache("frozen.json").contains("bbbbbbbb"));
    assert!(!a.cache("conversations.json").contains("bbbbbbbb"));
    assert!(
        !a.cache("open-windows.json").contains("bbbbbbbb"),
        "not in A's recovery frame"
    );
    assert!(!a.cache("todos.txt").contains("@b"));
    assert!(
        a.cache("conversations.json").contains("\"location\""),
        "the old field survives"
    );
    // The same request for A's OWN conversation still goes through.
    let own = post(
        pa,
        "/api/stage",
        serde_json::json!({"id": A_LIVE, "stage": "later"}),
    );
    assert_eq!(own["ok"], true, "{own}");
    // Skip is A's own preference and may name B's session.
    let skip = post(
        pa,
        "/api/toggle-flag",
        serde_json::json!({"session": listed, "flag": "skip"}),
    );
    assert!(skip["error"].is_null(), "{skip}");
    // The metrics count A's conversations, not B's.
    let metrics = http(pa, "GET", "/metrics", "");
    assert!(
        metrics.contains("hive_conversations{lifecycle=\"live\"} 1"),
        "{}",
        metrics
            .lines()
            .filter(|l| l.starts_with("hive_conversations{"))
            .collect::<Vec<_>>()
            .join("\n")
    );

    // ── 3b. Opening a remote row ──
    // "Switch to" B's running conversation opens a window on A attached to it over (fake)
    // ssh. A has no tmux client in this test, so nothing is switched; the window is there.
    let opened = post(
        pa,
        "/api/switch",
        serde_json::json!({"session": listed, "window_index": window["window_index"]}),
    );
    assert_eq!(opened["opened"], true, "{opened}");
    let attach_name = format!("{listed}:{}", window["window_index"].as_str().unwrap());
    let attach_windows = |h: &Home| -> Vec<String> {
        h.tmux(&[
            "list-windows",
            "-t",
            "=__hive_remote",
            "-F",
            "#{window_name}",
        ])
        .lines()
        .map(str::to_string)
        .collect()
    };
    assert_eq!(attach_windows(&a), vec![attach_name.clone()]);
    // It reached B: B's tmux has a client viewing that session's window, through a view
    // session of its own (grouped with the real one), and it came from A's window.
    let views = |b: &Home| -> Vec<String> {
        let mut v: Vec<String> = b
            .tmux(&[
                "list-clients",
                "-F",
                "#{session_group}|#{window_index}|#{session_name}",
            ])
            .lines()
            .map(str::to_string)
            .collect();
        v.sort();
        v
    };
    let first = wait_for("B has a client viewing its session", || {
        views(&b).into_iter().next()
    });
    let w0 = window["window_index"].as_str().unwrap().to_string();
    assert!(
        first.starts_with(&format!("{SESSION}|{w0}|__hive_view_{w0}_")),
        "{first}"
    );
    // The other window of the same session, opened beside it: each view keeps its own
    // window. (Attached to the session itself, both would show whichever came last.)
    let w1 = (w0.parse::<u32>().unwrap() + 1).to_string();
    let other = post(
        pa,
        "/api/switch",
        serde_json::json!({"session": listed, "window_index": w1}),
    );
    assert_eq!(other["opened"], true, "{other}");
    wait_for("two views, on two different windows", || {
        let v = views(&b);
        let shown: Vec<&str> = v.iter().filter_map(|l| l.split('|').nth(1)).collect();
        (shown == [w0.as_str(), w1.as_str()]).then_some(())
    });
    // B's own lists do not show the view sessions, and its conversation is still filed
    // under its real session.
    let on_b = get_json(pb, "/api/active");
    assert!(on_b
        .as_array()
        .unwrap()
        .iter()
        .all(|s| !s["name"].as_str().unwrap().starts_with("__hive_view_")));
    assert_eq!(window_ids(session(&on_b, SESSION).unwrap()), [B_LIVE]);
    // Closing the second local window ends its view on B.
    let second = other_local_index(&a, &format!("{listed}:{w1}"));
    a.tmux(&["kill-window", "-t", &format!("=__hive_remote:{second}")]);
    wait_for("the closed view is gone from B", || {
        (views(&b).len() == 1).then_some(())
    });
    let args = std::fs::read_to_string(root.join("ssh-args")).unwrap();
    assert!(
        args.contains("-t -o BatchMode=yes -o ConnectTimeout=8 -o ServerAliveInterval=15"),
        "{args}"
    );
    assert!(
        args.contains("x@b") && args.contains("new-session -t"),
        "{args}"
    );
    // A second open finds the same window, and the name survives tmux's auto-rename.
    let again = post(
        pa,
        "/api/switch",
        serde_json::json!({"session": listed, "window_index": window["window_index"]}),
    );
    assert_eq!(again["opened"], true, "{again}");
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(attach_windows(&a), vec![attach_name.clone()]);
    // The hidden session is plumbing: no list on A shows it, and B's windows are as before.
    let active = get_json(pa, "/api/active");
    assert!(session(&active, "__hive_remote").is_none());
    assert_eq!(b.windows(), b_before.0);
    assert_eq!(
        a.windows().len(),
        a_before.len() + 1,
        "A's own window, plus the attach one"
    );
    // `Ctrl+n` steps from A's own row to B's, in that window, and from there on again.
    let client = format!("env -u TMUX tmux attach -t '={SESSION}'");
    a.tmux(&["new-session", "-d", "-s", "__hive_view_person", &client]);
    let looks = || {
        let on = a.tmux(&["list-clients", "-F", "#{session_name}|#{pane_id}"]);
        on.trim()
            .split_once('|')
            .map(|(s, p)| (s.to_string(), p.to_string()))
    };
    wait_for("a person on A", looks);
    std::fs::write(
        a.home.join(".hive/cache/sidebar.json"),
        "{\"view\": \"live\"}",
    )
    .unwrap();
    // It was skipped above, which the keys keep to.
    let toggle_skip = || {
        let v = post(
            pa,
            "/api/toggle-flag",
            serde_json::json!({"session": listed, "flag": "skip"}),
        );
        assert!(v["error"].is_null(), "{v}");
    };
    toggle_skip();
    wait_for("B's row is not skipped", || {
        let v = get_json(pa, "/api/active");
        session(&v, &listed)?["skipped"].is_null().then_some(())
    });
    for (key, to) in [
        ("cycle-next", "__hive_remote"),
        ("cycle-next", SESSION),
        ("cycle-prev", "__hive_remote"),
        ("cycle-prev", SESSION),
    ] {
        let (_, pane) = looks().unwrap();
        let (ok, out) = a.hive(&[key, "--pane", &pane]);
        assert!(ok, "{out}");
        assert_eq!(looks().unwrap().0, to, "{key}: {out}");
    }
    assert_eq!(attach_windows(&a), vec![attach_name.clone()]);
    a.tmux(&["kill-session", "-t", "=__hive_view_person"]);
    toggle_skip();
    // Something that is not a window index is not opened.
    let bogus = post(
        pa,
        "/api/switch",
        serde_json::json!({"session": listed, "window_index": "0; touch /tmp/x"}),
    );
    assert!(
        bogus["error"]
            .as_str()
            .unwrap()
            .contains("not a window index"),
        "{bogus}"
    );
    // Still nothing else can be done to it.
    refused("/api/kill-session", serde_json::json!({"session": listed}));

    // ── 4. B stops answering: its rows stay, marked ──
    b.stop_web();
    wait_for("A marks B unreachable", || {
        let v = get_json(pa, "/api/active");
        (session(&v, &listed)?["unreachable"] == true).then_some(())
    });
    let convs = get_json(pa, "/api/conversations");
    for id in [B_LIVE, B_FROZEN, B_CLOSED] {
        let row = conversation(&convs, id).unwrap_or_else(|| panic!("{id} vanished"));
        assert_eq!(row["host"], "b");
        assert_eq!(row["unreachable"], true, "{id}");
    }
    let down = get_json(pa, "/api/ambient")["remotes_down"].clone();
    assert!(down.as_array().unwrap().iter().any(|n| n == "b"), "{down}");
    let active = get_json(pa, "/api/active");
    let stale = &session(&active, &listed).unwrap()["windows"][0];
    assert!(
        stale["attention_rank"].is_null(),
        "a silent machine takes no place in the queue"
    );
    assert!(session(&active, SESSION).unwrap()["windows"][0]["attention_rank"].is_number());
    // Still refused: a silent machine's rows are no more local than before.
    refused("/api/kill-session", serde_json::json!({"session": listed}));

    // The last answer is on disk, so a hive that starts while B is down still has them.
    let snapshot = a.cache("remote-b.json");
    assert!(
        snapshot.contains(B_LIVE) && snapshot.contains(B_FROZEN),
        "{snapshot}"
    );
    a.stop_web();
    a.start_web();
    wait_for("a restarted A lists B's rows from disk, marked", || {
        let v = get_json(pa, "/api/conversations");
        let row = conversation(&v, B_FROZEN)?;
        (row["host"] == "b" && row["unreachable"] == true).then_some(())
    });

    // ── 5. B answers again: the mark goes ──
    b.start_web();
    wait_for("A sees B again", || {
        let v = get_json(pa, "/api/active");
        let s = session(&v, &listed)?;
        (s["unreachable"].is_null() && window_ids(s) == [B_LIVE]).then_some(())
    });

    // ── 5b. What CAN be done to B's conversations from A, done by B ──
    // Send: the text lands in B's pane (the fake Claude does not read it; the pane shows it).
    let sent = post(
        pa,
        "/api/send",
        serde_json::json!({"session": listed, "text": "hello-from-a", "window": window["pane_id"]}),
    );
    assert!(sent["error"].is_null(), "{sent}");
    wait_for("the text reaches B's pane", || {
        b.tmux(&["capture-pane", "-p", "-t", &format!("={SESSION}:{w0}")])
            .contains("hello-from-a")
            .then_some(())
    });
    assert!(!a
        .tmux(&["capture-pane", "-p", "-t", &format!("={SESSION}:0")])
        .contains("hello-from-a"));
    // Thaw the one frozen on B, resume the one closed on B: both run on B, not on A.
    let thawed = post(pa, "/api/thaw", serde_json::json!({"key": B_FROZEN}));
    assert!(thawed["error"].is_null(), "{thawed}");
    // (The set-aside list shows a closed one beside the frozen ones, and thaws by id.)
    let resumed = post(pa, "/api/thaw", serde_json::json!({"key": B_CLOSED}));
    assert!(resumed["error"].is_null(), "{resumed}");
    wait_for("both run on B and are listed as running on A", || {
        let v = get_json(pa, "/api/conversations");
        let live = |id: &str| {
            conversation(&v, id).is_some_and(|c| c["lifecycle"] == "live" && c["host"] == "b")
        };
        (live(B_FROZEN) && live(B_CLOSED)).then_some(())
    });
    assert!(!b.cache("frozen.json").contains(B_FROZEN), "thawed there");
    assert_eq!(
        a.windows().len(),
        2,
        "nothing was started on A: its own window and the attach one"
    );
    // Freeze B's first conversation from A: B freezes it and keeps the entry.
    let frozen = post(
        pa,
        "/api/freeze",
        serde_json::json!({"session": listed, "window_index": window["window_index"],
            "window_name": window["window_name"], "cwd": work, "session_id": B_LIVE,
            "note": "parked from a"}),
    );
    assert!(frozen["error"].is_null(), "{frozen}");
    wait_for("B froze it, and A lists it as frozen there", || {
        let v = get_json(pa, "/api/conversations");
        let row = conversation(&v, B_LIVE)?;
        (row["frozen"] == true && row["host"] == "b" && row["frozen_note"] == "parked from a")
            .then_some(())
    });
    assert!(b.cache("frozen.json").contains(B_LIVE));
    assert!(
        !a.cache("frozen.json").contains("bbbbbbbb"),
        "A keeps no entry for it"
    );
    // It is in A's set-aside list, as B's.
    let aside = get_json(pa, "/api/frozen");
    let row = aside
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["key"] == B_LIVE)
        .unwrap_or_else(|| panic!("not set aside on A: {aside}"));
    assert_eq!(row["host"], "b");

    // ── 6. Removed: its rows and its snapshot go, without a restart ──
    let (ok, out) = a.hive(&["remote", "remove", "b"]);
    assert!(ok, "{out}");
    wait_for("B's rows leave A", || {
        let v = get_json(pa, "/api/conversations");
        let gone = conversation(&v, B_LIVE).is_none() && conversation(&v, B_FROZEN).is_none();
        (gone && session(&get_json(pa, "/api/active"), &listed).is_none()).then_some(())
    });
    assert!(conversation(&get_json(pa, "/api/conversations"), A_LIVE).is_some());
    wait_for("the snapshot is gone and stays gone", || {
        std::thread::sleep(Duration::from_millis(1500));
        (!a.home.join(".hive/cache/remote-b.json").exists()).then_some(())
    });
    let (ok, out) = a.hive(&["remote", "list"]);
    assert!(ok && !out.contains("@b ") && out.contains("@dead"), "{out}");
}

#[test]
fn remote_add_list_remove_roundtrip_keeps_the_rest_of_the_config() {
    let home = PathBuf::from(format!("/tmp/hive-remote-cli-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(home.join(".hive")).unwrap();
    let config = home.join(".hive/config.toml");
    std::fs::write(
        &config,
        "# my settings\n[web]\nautostart = false\nport = 9123\n\n[pricing.opus]\ninput = 5.0\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = hive_cmd().args(args).env("HOME", &home).output().unwrap();
        (
            out.status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    };
    let dead = format!("http://127.0.0.1:{}", free_port());
    let (ok, out) = run(&["remote", "add", "pc", "--ssh", "me@pc", "--api", &dead]);
    assert!(ok, "{out}");
    assert!(out.contains("does not answer yet"), "{out}");
    // Refused: a second one of the same name, a name that is not a plain word, an
    // address that is not a dashboard's.
    assert!(!run(&["remote", "add", "pc", "--api", &dead]).0);
    assert!(!run(&["remote", "add", "../x", "--api", &dead]).0);
    assert!(!run(&["remote", "add", "tls", "--api", "https://pc:8375"]).0);
    assert!(!run(&["remote", "add", "path", "--api", "http://pc:8375/api"]).0);
    let (ok, out) = run(&["remote", "add", "nas"]);
    assert!(ok && out.contains("lists nothing"), "{out}");

    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.starts_with("# my settings\n[web]"), "{text}");
    assert!(text.contains("[pricing.opus]") && text.contains("name = \"pc\""));
    let (ok, out) = run(&["remote", "list"]);
    assert!(
        ok && out.contains("@pc") && out.contains("not answering"),
        "{out}"
    );
    assert!(out.contains("@nas") && out.contains("no api"), "{out}");

    let (ok, out) = run(&["remote", "remove", "pc"]);
    assert!(ok, "{out}");
    assert!(!run(&["remote", "remove", "pc"]).0, "already gone");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(
        !text.contains("me@pc") && text.contains("name = \"nas\""),
        "{text}"
    );
    assert!(text.starts_with("# my settings\n[web]") && text.contains("[pricing.opus]"));
    let _ = std::fs::remove_dir_all(&home);
}

/// `hive web --bind 127.0.0.1` answers on loopback and not on this machine's LAN address.
#[test]
fn web_bind_loopback_is_not_reachable_on_the_lan_address() {
    // This machine's outward-facing address (a UDP "connect" sends nothing).
    let lan = std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:80").map(|_| s))
        .and_then(|s| s.local_addr())
        .map(|a| a.ip());
    let Ok(lan) = lan else {
        eprintln!("skipped: no outward route to learn a LAN address from");
        return;
    };
    if lan.is_loopback() || lan.is_unspecified() {
        eprintln!("skipped: no non-loopback address");
        return;
    }
    let home = PathBuf::from(format!("/tmp/hive-bind-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let port = free_port();
    let mut child = hive_cmd()
        .args(["web", "--port", &port.to_string(), "--bind", "127.0.0.1"])
        .env("HOME", &home)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let up = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        std::net::TcpStream::connect(("127.0.0.1", port)).is_ok()
    });
    let on_lan = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::new(lan, port),
        Duration::from_secs(2),
    );
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&home);
    assert!(up, "reachable on loopback");
    assert!(on_lan.is_err(), "must not answer on {lan}:{port}");
}

/// What a refresh of `hive web` costs in tmux processes: one listing, and nothing per
/// session or per window. A `tmux` first on PATH notes how it was called.
#[test]
fn a_refresh_lists_tmux_once_whatever_the_number_of_windows() {
    let Some(real) = std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join("tmux"))
            .find(|t| t.is_file())
    }) else {
        assert!(std::env::var_os("CI").is_none(), "tmux is missing in CI");
        eprintln!("skipped: needs tmux");
        return;
    };
    let root = std::fs::canonicalize("/tmp")
        .unwrap()
        .join(format!("hive-spawns-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    // Before the home, so that it is dropped after it: the server goes first.
    let _cleanup = RemoveDir(root.clone());
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = root.join("calls");
    let script = |name: &str, text: String| {
        std::fs::write(bin.join(name), text).unwrap();
        let ok = Command::new("chmod").arg("+x").arg(bin.join(name)).status();
        assert!(ok.unwrap().success());
    };
    script(
        "tmux",
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
            log.display(),
            real.display()
        ),
    );
    script(
        "claude",
        "#!/bin/sh\nmkdir -p \"$HOME/.claude/sessions\"\n\
         printf '{\"pid\":%s,\"sessionId\":\"%s\",\"status\":\"idle\"}' $$ \"$2\" \
         > \"$HOME/.claude/sessions/$$.json\"\nsleep 600\n"
            .to_string(),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut h = Home::new(&root, "h", &path);
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    for s in 0..3 {
        for w in 0..3 {
            let id = format!("00000000-0000-4000-8000-0000000000{s}{w}");
            h.run_claude(&format!("📊 [p] {s}"), &id, &work);
        }
    }
    h.tmux(&[
        "new-session",
        "-d",
        "-s",
        "shell",
        "-c",
        work.to_str().unwrap(),
    ]);
    h.start_web();

    let port = h.port;
    let active = wait_for("every window listed", || {
        let v = get_json(port, "/api/active");
        let all = (0..3)
            .all(|s| session(&v, &format!("📊 [p] {s}")).is_some_and(|s| window_ids(s).len() == 3));
        all.then_some(v)
    });
    // A session with no Claude is listed too, with its directory.
    let shell = session(&active, "shell").expect("the bare session is listed");
    assert!(window_ids(shell).is_empty());
    assert_eq!(shell["cwd"], work.to_str().unwrap());

    std::fs::write(&log, "").unwrap();
    let calls = wait_for("three refreshes", || {
        let calls = std::fs::read_to_string(&log).unwrap();
        (calls.matches("list-panes -a").count() >= 3).then_some(calls)
    });

    let count = |what: &str| {
        // Every call names its socket first.
        let sub = |l: &str| {
            l.split_once("/default ")
                .expect("no socket named")
                .1
                .starts_with(what)
        };
        calls.lines().filter(|l| sub(l)).count()
    };
    // `display-message` is asked once per refresh; the log may start or end inside one.
    assert!(
        count("list-panes") <= count("display-message") + 1,
        "tmux listed more than once per refresh:\n{calls}"
    );
    // The bare session's one `capture-pane` included, 9 windows in 4 sessions.
    let refreshes = count("list-panes -a");
    assert!(
        calls.lines().count() <= 7 * (refreshes + 1),
        "more tmux calls than a refresh needs:\n{calls}"
    );
}
