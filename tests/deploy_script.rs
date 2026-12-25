//! `scripts/deploy-homeserver.sh` against a stand-in server: a second `$HOME` that a fake
//! `ssh` and `scp` act on, with fake `launchctl`, `pgrep`, `ps` and `curl` first on the
//! PATH the script gives the server. Nothing here reaches a real server, this machine's
//! launchd or its tmux server (`TMUX_TMPDIR` is private, `$TMUX` removed).

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;

struct Server {
    root: PathBuf,
}

impl Server {
    fn new(tag: &str) -> Server {
        let root = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("hive-deploy-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bin", "fake", "srv/.local/bin", "srv/.claude", "tmux"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let r = root.display();
        // ssh/scp: the server's commands run in its home, with its private tmux dir.
        exe(
            &root.join("bin/ssh"),
            &format!(
                "#!/bin/sh\nfor a; do line=$a; done\n\
                 case \"$line\" in *pgrep*) [ -f '{r}/ssh-fails-on-pgrep' ] && exit 255;; esac\n\
                 exec env -u TMUX -u TMUX_PANE -u CLAUDE_CONFIG_DIR HOME='{r}/srv' \
                 TMUX_TMPDIR='{r}/tmux' sh -c \"$line\"\n"
            ),
        );
        exe(
            &root.join("bin/scp"),
            &format!(
                "#!/bin/sh\n[ -f '{r}/scp-fails' ] && exit 1\n\
                 n=$#\neval \"src=\\${{$((n - 1))}}\"\neval \"dst=\\${{$n}}\"\n\
                 cp \"$src\" '{r}/srv/'\"${{dst#*:}}\"\n"
            ),
        );
        // The server's own tools, as the script sees them there.
        exe(
            &root.join("fake/launchctl"),
            &format!(
                "#!/bin/sh\necho \"$*\" >> '{r}/launchctl.log'\n\
                 [ \"$1\" = print ] && printf '\\tstate = running\\n\\tpid = 4242\\n'\nexit 0\n"
            ),
        );
        exe(
            &root.join("fake/pgrep"),
            &format!("#!/bin/sh\n[ \"$1\" = -x ] && cat '{r}/claude-pids' 2>/dev/null\nexit 0\n"),
        );
        exe(
            &root.join("fake/ps"),
            "#!/bin/sh\necho \"  777 claude -p --verbose\"\n",
        );
        exe(&root.join("fake/curl"), "#!/bin/sh\nprintf 200\n");
        // The LaunchAgent that keeps `hive web` up there, found by what it runs.
        std::fs::create_dir_all(root.join("srv/Library/LaunchAgents")).unwrap();
        std::fs::write(
            root.join("srv/Library/LaunchAgents/com.example.hive-web.plist"),
            "<plist><dict><key>ProgramArguments</key><array>\
             <string>/Users/x/.local/bin/hive</string><string>web</string></array></dict></plist>",
        )
        .unwrap();
        std::fs::write(
            root.join("srv/.claude/settings.json"),
            r#"{"zeta": 1, "hooks": {}, "alpha": [1, 2]}"#,
        )
        .unwrap();
        Server { root }
    }

    /// The hive installed on the server before the deploy: answers `--version` only.
    fn installed(&self, version: &str) {
        exe(
            &self.root.join("srv/.local/bin/hive"),
            &format!("#!/bin/sh\necho 'hive {version}'\n"),
        );
    }

    fn deploy(&self, args: &[&str]) -> (i32, String) {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/deploy-homeserver.sh");
        let mut c = Command::new("bash");
        c.arg(script)
            .args(args)
            .env("HIVE_DEPLOY_SSH", self.root.join("bin/ssh"))
            .env("HIVE_DEPLOY_SCP", self.root.join("bin/scp"))
            .env("HIVE_DEPLOY_BINARY", env!("CARGO_BIN_EXE_hive"))
            .env(
                "HIVE_DEPLOY_REMOTE_PATH",
                format!(
                    "PATH={}:$HOME/.local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
                    self.root.join("fake").display()
                ),
            )
            .env("HIVE_DEPLOY_VERIFY_SECS", "10")
            .env("HOME", self.root.join("here"))
            .env("TMUX_TMPDIR", self.root.join("tmux"))
            .env_remove("TMUX")
            .env_remove("TMUX_PANE");
        let out = support::isolated(c).output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            ),
        )
    }

    fn version_there(&self) -> String {
        let out = Command::new(self.root.join("srv/.local/bin/hive"))
            .arg("--version")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn read(&self, f: &str) -> String {
        std::fs::read_to_string(self.root.join(f)).unwrap_or_default()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn exe(p: &Path, text: &str) {
    std::fs::write(p, text).unwrap();
    Command::new("chmod").arg("+x").arg(p).status().unwrap();
}

const NEW: &str = env!("CARGO_PKG_VERSION");

#[test]
fn a_build_made_with_the_local_profile_is_refused() {
    let s = Server::new("local");
    s.installed("0.1.100");
    let dir = s.root.join("here/.local");
    std::fs::create_dir_all(&dir).unwrap();
    // As cargo writes it; another crate's profile says nothing about hive's.
    let record = |hive: &str, other: &str| {
        let entry = |name: &str, profile: &str| {
            format!(
                r#""{name} 0.1.0 (path+file:///x/{name})":{{"version_req":null,"bins":["{name}"],"features":[],"profile":"{profile}","rustc":"rustc 1.98.1\nhost: x\n"}}"#
            )
        };
        let text = format!(
            r#"{{"installs":{{{},{}}}}}"#,
            entry("hive", hive),
            entry("other", other)
        );
        std::fs::write(dir.join(".crates2.json"), text).unwrap();
    };

    record("local", "release");
    let (code, out) = s.deploy(&[]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("--profile local build"), "{out}");
    assert_eq!(s.version_there(), "hive 0.1.100");

    record("release", "local");
    let (code, out) = s.deploy(&["--dry-run"]);
    assert_eq!(code, 0, "{out}");
}

#[test]
fn the_deploy_swaps_backs_up_restarts_and_says_how_to_roll_back() {
    let s = Server::new("ok");
    s.installed("0.1.100");
    let (code, out) = s.deploy(&[]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(s.version_there(), format!("hive {NEW}"));
    // The old binary is in the backup, and nothing was left half-copied.
    let backup = std::fs::read_dir(s.root.join("srv"))
        .unwrap()
        .flatten()
        .find(|e| e.file_name().to_string_lossy().starts_with("hive-backup-"))
        .expect("a backup dir")
        .path();
    let old = std::fs::read_to_string(backup.join("hive")).unwrap();
    assert!(old.contains("hive 0.1.100"));
    assert!(backup.join(".claude_settings.json").is_file());
    let left: Vec<_> = std::fs::read_dir(s.root.join("srv/.local/bin"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, ["hive"], "{left:?}");
    // setup ran (its hooks are in settings.json, which still parses and kept its keys).
    let settings: serde_json::Value =
        serde_json::from_str(&s.read("srv/.claude/settings.json")).unwrap();
    assert_eq!(settings["zeta"], 1);
    assert!(out.contains("settings.json changed:"), "{out}");
    let launchd = s.read("launchctl.log");
    assert!(
        launchd.contains("kickstart -k gui/") && launchd.contains("/com.example.hive-web"),
        "{launchd}"
    );
    assert!(backup
        .join("Library_LaunchAgents_com.example.hive-web.plist")
        .is_file());
    assert!(
        out.contains(&format!("verified: homeserver runs hive {NEW}")),
        "{out}"
    );
    assert!(out.contains("To roll back to 0.1.100"), "{out}");
    assert!(!out.contains("hive update"), "{out}");

    // Run again: nothing to do, unless told to finish the job again.
    let (code, out) = s.deploy(&[]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("nothing to do"), "{out}");
    let (code, out) = s.deploy(&["--force"]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("hive setup --yes") && out.contains("verified:"),
        "{out}"
    );
}

#[test]
fn a_failed_copy_changes_nothing_and_says_so() {
    let s = Server::new("cp");
    s.installed("0.1.100");
    std::fs::write(s.root.join("scp-fails"), "").unwrap();
    let (code, out) = s.deploy(&[]);
    assert_ne!(code, 0, "{out}");
    assert!(
        out.contains("copying the binary to homeserver failed"),
        "{out}"
    );
    assert!(out.contains("was not replaced (still 0.1.100)"), "{out}");
    assert_eq!(s.version_there(), "hive 0.1.100");
    assert_eq!(s.read("launchctl.log"), "");
}

#[test]
fn the_deploy_refuses_while_claude_runs_there_and_never_downgrades() {
    let s = Server::new("no");
    s.installed("0.1.100");
    std::fs::write(s.root.join("claude-pids"), "777\n").unwrap();
    let (code, out) = s.deploy(&[]);
    assert_eq!(code, 3, "{out}");
    assert!(out.contains("Claude is running on homeserver"), "{out}");
    assert_eq!(s.version_there(), "hive 0.1.100");
    assert_eq!(s.read("launchctl.log"), "");

    // ssh failing at that check is not "idle".
    std::fs::write(s.root.join("claude-pids"), "").unwrap();
    std::fs::write(s.root.join("ssh-fails-on-pgrep"), "").unwrap();
    let (code, out) = s.deploy(&[]);
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("couldn't check homeserver"), "{out}");
    assert_eq!(s.version_there(), "hive 0.1.100");
    std::fs::remove_file(s.root.join("ssh-fails-on-pgrep")).unwrap();

    std::fs::remove_file(s.root.join("claude-pids")).unwrap();
    s.installed("9.9.9");
    let (code, out) = s.deploy(&[]);
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("downgrade"), "{out}");
    assert_eq!(s.version_there(), "hive 9.9.9");

    s.installed("0.1.100");
    let (code, out) = s.deploy(&["--dry-run"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("Dry run"), "{out}");
    assert!(out.contains("LaunchAgent com.example.hive-web"), "{out}");
    assert_eq!(s.version_there(), "hive 0.1.100");

    // No LaunchAgent runs hive web there: said, and nothing is restarted.
    std::fs::remove_dir_all(s.root.join("srv/Library/LaunchAgents")).unwrap();
    let (code, out) = s.deploy(&["--dry-run"]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("no LaunchAgent runs hive web there"), "{out}");
    assert!(!out.contains("kickstart"), "{out}");
}
