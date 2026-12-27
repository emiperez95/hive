//! `hive web` does nothing for another website: a page open in the person's browser can send
//! it requests, and without the check in `serve/guard.rs` they were carried out. The real
//! server, a private `$HOME`, and a fake `tmux` that fails, so no tmux server is involved.

mod support;

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct World {
    root: PathBuf,
    port: u16,
    web: Option<support::Group>,
}

impl World {
    fn new() -> World {
        let root = std::env::temp_dir().join(format!("hive-sites-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "home/.hive/cache"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        // This Mac's own name, the same on every machine that runs the test.
        for (name, script) in [
            ("tmux", "#!/bin/sh\nexit 1\n"),
            ("scutil", "#!/bin/sh\necho testmac\n"),
            ("hostname", "#!/bin/sh\necho testmac\n"),
        ] {
            let path = root.join("bin").join(name);
            std::fs::write(&path, script).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut c = support::hive_cmd();
        c.args(["web", "--bind", "127.0.0.1", "--port", &port.to_string()])
            .env("HOME", root.join("home"))
            .env(
                "PATH",
                format!("{}/bin:{}", root.display(), std::env::var("PATH").unwrap()),
            );
        let web = Some(support::Group::start(&mut c));
        let w = World { root, port, web };
        let start = Instant::now();
        while w.ask("GET", "/api/config", &w.own(), "") != 200 {
            assert!(start.elapsed() < Duration::from_secs(30), "no answer");
            std::thread::sleep(Duration::from_millis(50));
        }
        w
    }

    /// The headers of a client at `localhost` that is no browser.
    fn own(&self) -> String {
        format!("Host: localhost:{}\r\n", self.port)
    }

    /// The status of the answer; 0 when there is none.
    fn ask(&self, method: &str, path: &str, headers: &str, body: &str) -> u16 {
        let Ok(mut s) = std::net::TcpStream::connect(("127.0.0.1", self.port)) else {
            return 0;
        };
        s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        let len = body.len();
        let _ = write!(
            s,
            "{method} {path} HTTP/1.0\r\n{headers}Content-Length: {len}\r\n\r\n{body}"
        );
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out)
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or(0)
    }

    /// Whether a `POST` with these headers was carried out: it mutes every sound.
    fn acts(&self, headers: &str) -> bool {
        let flag = || {
            std::fs::read_dir(self.root.join("home/.hive/cache"))
                .unwrap()
                .flatten()
                .map(|f| f.file_name().to_string_lossy().into_owned())
                .any(|n| n.contains("mute"))
        };
        let before = flag();
        let code = self.ask("POST", "/api/toggle-mute", headers, "{}");
        let acted = flag() != before;
        assert_eq!(acted, code == 200, "{code} for {headers}");
        acted
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.web.take(); // ends it, before its directory goes
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn another_website_is_refused_and_every_client_still_works() {
    let w = World::new();
    let p = w.port;

    // A page of another site, open in the browser: a "simple" request, sent without asking.
    let evil = format!(
        "Host: 127.0.0.1:{p}\r\nOrigin: https://evil.example\r\nContent-Type: text/plain\r\n"
    );
    assert!(!w.acts(&evil), "a cross-site POST was carried out");
    // DNS rebinding: its name now leads here, so to the browser it is the same site.
    let rebound = format!("Host: evil.example:{p}\r\nOrigin: http://evil.example:{p}\r\n");
    assert!(!w.acts(&rebound), "a rebound name was let in");

    // Every path is behind the check, one that does not exist included.
    for path in [
        "/",
        "/board",
        "/board-common.js",
        "/tasks",
        "/tasks/hive",
        "/metrics",
        "/api/active",
        "/api/registry",
        "/hls/x/playlist.m3u8",
        "/nothing",
    ] {
        assert_eq!(w.ask("GET", path, &rebound, ""), 403, "{path}");
        assert_eq!(w.ask("GET", path, &evil, ""), 403, "{path}");
    }

    // A refused upload that stops half-way holds up nobody.
    let mut stuck = std::net::TcpStream::connect(("127.0.0.1", p)).unwrap();
    write!(
        stuck,
        "POST /api/send HTTP/1.1\r\n{evil}Content-Length: 100000000\r\n\r\nhalf"
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(w.ask("GET", "/api/config", &w.own(), ""), 200);
    drop(stuck);

    // It runs a model, and a `GET` from another site can look like one of ours.
    let branch = "/api/todo-branch?session=x&text=y";
    assert_eq!(w.ask("GET", branch, &w.own(), ""), 404);
    let todo = r#"{"session":"x","text":"y"}"#;
    assert_eq!(w.ask("POST", "/api/todo-branch", &w.own(), todo), 200);

    // The addresses a person opens. The LAN gate passes the bytes on as they are, so the
    // name in the address bar arrives here, from a browser with its Origin, from the iPhone
    // app's own calls, `curl` and other hives without one.
    for host in ["localhost", "127.0.0.1", "testmac.local", "10.18.0.7"] {
        let host = format!("{host}:{p}");
        assert!(w.acts(&format!("Host: {host}\r\nOrigin: http://{host}\r\n")));
        assert!(w.acts(&format!("Host: {host}\r\n")), "{host}");
        assert_eq!(w.ask("GET", "/", &format!("Host: {host}\r\n"), ""), 200);
    }
    // Another machine's hive, as it writes its requests: the host without the port.
    assert!(w.acts("Host: 10.18.1.1\r\nContent-Type: application/json\r\n"));
    // Prometheus in Docker.
    let docker = format!("Host: host.docker.internal:{p}\r\n");
    assert_eq!(w.ask("GET", "/metrics", &docker, ""), 200);
    // A link to hive in another app or site.
    let link = format!(
        "Host: localhost:{p}\r\nSec-Fetch-Site: cross-site\r\nSec-Fetch-Mode: navigate\r\n\
         Sec-Fetch-Dest: document\r\n"
    );
    assert_eq!(w.ask("GET", "/board", &link, ""), 200);
    assert_eq!(w.ask("GET", "/api/active", &link, ""), 403);
}
