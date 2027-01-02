//! `hive web` answers while the OS power log is still being read: `/metrics` and `/api/stats`
//! leave out what they don't know yet, and add it once the reading is there. A private `$HOME`
//! and a fake `pmset` that waits to be released. `tmux` is a fake that fails, so no tmux
//! server is involved.
#![cfg(target_os = "macos")]

mod support;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct World {
    root: PathBuf,
    port: u16,
    web: Child,
}

impl World {
    fn new() -> World {
        let root = std::env::temp_dir().join(format!("hive-metrics-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "home/.hive/cache", "tmux"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        // One hour on A, half of it asleep.
        std::fs::write(
            root.join("home/.hive/cache/activity.jsonl"),
            r#"{"ts":"2026-07-02T10:00:00+00:00","event":"focus","session":"A"}
{"ts":"2026-07-02T11:00:00+00:00","event":"blur"}
"#,
        )
        .unwrap();
        let pmset = format!(
            "#!/bin/sh\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n\
             printf '2026-07-02 10:10:00 +0000 Sleep               \\tsleep\\n'\n\
             printf '2026-07-02 10:40:00 +0000 Wake                \\twake\\n'\n",
            root.join("released").display()
        );
        for (name, script) in [("pmset", pmset.as_str()), ("tmux", "#!/bin/sh\nexit 1\n")] {
            let path = root.join("bin").join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut web = Command::new(env!("CARGO_BIN_EXE_hive"));
        web.args(["web", "--bind", "127.0.0.1", "--port", &port.to_string()])
            .env("HOME", root.join("home"))
            .env("TMUX_TMPDIR", root.join("tmux"))
            .env(
                "PATH",
                format!("{}/bin:{}", root.display(), std::env::var("PATH").unwrap()),
            )
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CLAUDE_PID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let web = support::isolated(web).spawn().unwrap();
        World { root, port, web }
    }

    fn get(&self, path: &str) -> String {
        let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", self.port)) else {
            return String::new();
        };
        s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        let _ = write!(s, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n");
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out)
            .split_once("\r\n\r\n")
            .map(|x| x.1.to_string())
            .unwrap_or_default()
    }

    /// Poll `path` until its answer passes `ok`, for up to 30 s.
    fn wait_for(&self, path: &str, ok: impl Fn(&str) -> bool) -> String {
        let start = Instant::now();
        loop {
            let body = self.get(path);
            if ok(&body) {
                return body;
            }
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "{path} still answers: {body}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        // Releases a `pmset` that is still waiting, so it does not outlive the test.
        let _ = std::fs::write(self.root.join("released"), "");
        let _ = self.web.kill();
        let _ = self.web.wait();
        std::thread::sleep(Duration::from_millis(100));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn requests_do_not_wait_for_the_power_log() {
    let w = World::new();
    w.wait_for("/api/config", |b| !b.is_empty());

    // `pmset` is held, so anything that waited for it would time out here.
    let first = w.get("/metrics");
    assert!(first.contains("hive_focus_switches_total 1\n"), "{first}");
    assert!(!first.contains("hive_active_seconds_total"), "{first}");
    let stats: serde_json::Value = serde_json::from_str(&w.get("/api/stats?days=36500")).unwrap();
    assert_eq!(stats["switches"], 1);
    assert!(stats["time_until"].is_null(), "{stats}");
    assert_eq!(stats["active_total_secs"], 0);
    assert!(!w.get("/api/config").is_empty());

    std::fs::write(w.root.join("released"), "").unwrap();
    w.wait_for("/metrics", |b| {
        b.contains("hive_active_seconds_total{session=\"A\"} 1800\n")
    });
    let stats: serde_json::Value = serde_json::from_str(&w.get("/api/stats?days=36500")).unwrap();
    assert!(stats["time_until"].is_string(), "{stats}");
    assert_eq!(stats["active_total_secs"], 1800);
}
