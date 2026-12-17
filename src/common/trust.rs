//! Does Claude already trust a folder? `hive ask` starts a conversation where nobody is
//! looking, and in a folder Claude was never opened in it would sit at the trust dialog.
//!
//! Read only: accepting is the human's, and hive never writes it. Measured with Claude
//! Code 2.1.348 (an isolated `CLAUDE_CONFIG_DIR`, one launch per case):
//!
//! - The record is `projects[<real path>].hasTrustDialogAccepted` in the PROFILE's
//!   `.claude.json` (`~/.claude.json` for the default one). Accepting writes it under the
//!   repository's root (a worktree: the main checkout's), else the folder itself.
//! - A trusted folder above counts, up to and including the repository root: a repository
//!   inside a trusted plain folder is asked about. A linked worktree is also trusted when
//!   its main checkout is.
//! - A nearer `false` does not undo a trusted folder above it.
//! - The home folder's answer is never recorded: it is asked about every time.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trust {
    Trusted,
    /// Claude would open on its trust dialog.
    Untrusted,
    /// The home folder: Claude asks every time, so accepting once doesn't help.
    Home,
    /// The record could not be read, or not in a shape this build knows: why.
    Unknown(String),
}

/// `config_dir`: the profile's `CLAUDE_CONFIG_DIR`, `None` for the default profile.
pub fn check(cwd: &Path, config_dir: Option<&str>) -> Trust {
    let home = dirs::home_dir();
    let cwd = match cwd.canonicalize() {
        Ok(c) => c,
        Err(e) => return Trust::Unknown(format!("{}: {e}", cwd.display())),
    };
    let file = match (config_dir, &home) {
        (Some(d), _) => Path::new(d).join(".claude.json"),
        (None, Some(h)) => h.join(".claude.json"),
        (None, None) => return Trust::Unknown("no home directory".into()),
    };
    let t = match std::fs::read_to_string(&file) {
        Ok(text) => check_in(&cwd, &text),
        Err(e) => Trust::Unknown(e.to_string()),
    };
    // Whatever the record says short of "trusted" (which Claude honours): no answer given
    // there would be kept.
    let is_home = home
        .and_then(|h| h.canonicalize().ok())
        .is_some_and(|h| h == cwd);
    match t {
        Trust::Trusted => Trust::Trusted,
        _ if is_home => Trust::Home,
        Trust::Unknown(why) => Trust::Unknown(format!("{}: {why}", file.display())),
        t => t,
    }
}

/// `cwd`: a real path.
fn check_in(cwd: &Path, claude_json: &str) -> Trust {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(claude_json) else {
        return Trust::Unknown("not valid JSON".into());
    };
    let Some(projects) = json.get("projects").and_then(|p| p.as_object()) else {
        return Trust::Unknown("no `projects` in it".into());
    };
    // Renamed or moved by a later Claude, every folder would read as untrusted and
    // nothing could be asked anywhere.
    if !projects
        .values()
        .any(|p| p.get("hasTrustDialogAccepted").is_some())
    {
        return Trust::Unknown("it records no folder as trusted or not".into());
    }
    let accepted = |dir: &Path| {
        projects
            .get(dir.to_string_lossy().as_ref())
            .and_then(|p| p.get("hasTrustDialogAccepted"))
            .and_then(|v| v.as_bool())
            == Some(true)
    };
    for dir in cwd.ancestors() {
        if accepted(dir) {
            return Trust::Trusted;
        }
        if dir.join(".git").exists() {
            return match common_git_dir(dir) {
                None => Trust::Untrusted,
                Some(git) if git.file_name().is_some_and(|n| n == ".git") => match git.parent() {
                    Some(main) if accepted(main) => Trust::Trusted,
                    _ => Trust::Untrusted,
                },
                // Not measured: under which folder Claude records it.
                Some(_) => Trust::Unknown("a worktree of a bare repository".into()),
            };
        }
    }
    Trust::Untrusted
}

/// The repository's own git dir, for a linked worktree rooted at `root`. From its files,
/// without running git in a tree hive didn't make.
fn common_git_dir(root: &Path) -> Option<PathBuf> {
    let link = std::fs::read_to_string(root.join(".git")).ok()?;
    let gitdir = root.join(link.trim().strip_prefix("gitdir:")?.trim());
    let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    gitdir.join(common.trim()).canonicalize().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Tmp {
            let d = std::env::temp_dir().join(format!("hive-trust-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Tmp(d.canonicalize().unwrap())
        }
        fn dir(&self, p: &str) -> PathBuf {
            let d = self.0.join(p);
            std::fs::create_dir_all(&d).unwrap();
            d
        }
        fn json(&self, folders: &[(&str, bool)]) -> String {
            let projects: serde_json::Map<_, _> = folders
                .iter()
                .map(|(k, v)| {
                    (
                        self.0.join(k).to_string_lossy().into_owned(),
                        serde_json::json!({ "hasTrustDialogAccepted": v }),
                    )
                })
                .collect();
            serde_json::json!({ "projects": projects }).to_string()
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Each line is a launch that was measured.
    #[test]
    fn trust_follows_what_claude_does() {
        let t = Tmp::new("walk");
        for d in ["parent/child", "parent/no", "parent/nest/.git", "plain"] {
            t.dir(d);
        }
        t.dir("repo/.git/worktrees/wt");
        t.dir("repo/a/b");
        std::fs::write(t.0.join("repo/.git/worktrees/wt/commondir"), "../..\n").unwrap();
        t.dir("parent/wt/sub");
        let link = format!("gitdir: {}/repo/.git/worktrees/wt\n", t.0.display());
        std::fs::write(t.0.join("parent/wt/.git"), link).unwrap();
        std::os::unix::fs::symlink(t.0.join("plain"), t.0.join("link")).unwrap();

        let trusted = |cwd: &str, folders: &[(&str, bool)]| {
            let cwd = t.0.join(cwd).canonicalize().unwrap();
            let got = check_in(&cwd, &t.json(folders));
            assert!(matches!(got, Trust::Trusted | Trust::Untrusted), "{got:?}");
            got == Trust::Trusted
        };
        let parent: &[(&str, bool)] = &[("parent", true), ("parent/no", false)];
        assert!(trusted("parent", parent));
        assert!(trusted("parent/child", parent));
        assert!(
            trusted("parent/no", parent),
            "a nearer false undoes nothing"
        );
        assert!(!trusted("plain", parent));
        assert!(!trusted("parent/nest", parent), "stops at a repository");
        assert!(!trusted("parent/wt", parent), "…and at a worktree");

        let repo: &[(&str, bool)] = &[("repo", true)];
        assert!(trusted("repo/a/b", repo));
        assert!(trusted("parent/wt/sub", repo), "its main checkout counts");
        assert!(trusted("repo/a/b", &[("repo/a", true)]));
        assert!(!trusted("repo", &[("repo/a", true)]));
        assert!(!trusted("repo", &[("parent/wt", true)]), "not the reverse");

        // The real path is what is recorded.
        assert!(trusted("link", &[("plain", true)]));
        assert!(!trusted("link", &[("link", true)]));
    }

    #[test]
    fn a_record_it_cannot_read_is_unknown_never_untrusted() {
        let t = Tmp::new("unknown");
        let cwd = t.dir("x");
        for text in [
            "{bad",
            "{}",
            r#"{"projects":{}}"#,
            r#"{"projects":{"/a":{"trust":1}}}"#,
        ] {
            assert!(matches!(check_in(&cwd, text), Trust::Unknown(_)), "{text}");
        }
        let missing = t.0.join("no-profile");
        assert!(matches!(
            check(&cwd, Some(&missing.to_string_lossy())),
            Trust::Unknown(_)
        ));
        std::fs::write(t.0.join(".claude.json"), t.json(&[("y", true)])).unwrap();
        assert_eq!(check(&cwd, Some(&t.0.to_string_lossy())), Trust::Untrusted);

        t.dir("store.git/worktrees/w");
        std::fs::write(t.0.join("store.git/worktrees/w/commondir"), "../..\n").unwrap();
        let wt = t.dir("w");
        let link = format!("gitdir: {}/store.git/worktrees/w\n", t.0.display());
        std::fs::write(wt.join(".git"), link).unwrap();
        let json = t.json(&[("y", true)]);
        assert!(matches!(check_in(&wt, &json), Trust::Unknown(_)), "bare");

        // The home folder is refused with or without a readable record.
        let home = dirs::home_dir().unwrap();
        for profile in [&t.0, &missing] {
            assert_eq!(check(&home, Some(&profile.to_string_lossy())), Trust::Home);
        }
    }
}
