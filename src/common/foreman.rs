//! The conversations foreman runs. foreman (hive's planned successor) drives Claude without a
//! window, on the same transcripts. hive reads what it publishes in its state folder,
//! `~/.local/state/foreman`, and never writes there.
//!
//! - **`held.json`**: the conversations it holds now, and the pid of its daemon. A held one is
//!   listed as live, "in foreman", and hive opens no window for it and types nothing into it
//!   ([`check`]): two programs would write one transcript.
//! - **The daemon's pid alone does not say that nothing is held.** Each session has an owner that
//!   outlives a restart of the daemon, so for minutes the file can name a dead pid while Claude
//!   still runs. A listed conversation is free when the daemon is gone AND no headless Claude runs
//!   under its id. Claude's own session records can't answer that: a Claude in foreman's sandbox
//!   writes none. Its argv does.
//! - **What it ran before**, closed now. Its transcripts say `sdk-cli` like every script's
//!   `claude -p`, and nothing else in them tells the two apart, so foreman has to say which were its
//!   own ([`Foreman::ran`]).
//!
//! No foreman, or a file that can't be read, means that nothing is held. The files are read again
//! only when they changed, and the gather hands in the process list it has anyway.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};
use serde::Deserialize;

use crate::common::process::{build_cmdline_map, parse_resume_id};

/// One conversation, as foreman describes it. Fields hive doesn't know are ignored.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Entry {
    /// foreman's name for it: `bazaar/@12285b49`, or `bazaar/<lane>`.
    pub key: String,
    pub project: String,
    pub cwd: String,
}

#[derive(Debug, Default)]
struct List {
    pid: i32,
    entries: HashMap<String, Entry>,
}

/// What foreman says at this moment.
#[derive(Debug, Default)]
pub struct Foreman {
    home: PathBuf,
    held: HashMap<String, Entry>,
    /// `ran.json`: every conversation foreman ever ran.
    ran: Arc<List>,
    /// The first 8 characters of the ids foreman wrote a sandbox policy for.
    policies: Arc<HashSet<String>>,
}

fn home() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".local/state/foreman"))
}

impl Foreman {
    /// `cmdlines`: every process and its command line (`process::build_cmdline_map`).
    pub fn load(cmdlines: &HashMap<u32, String>) -> Foreman {
        let Some(home) = home() else {
            return Foreman::default();
        };
        let list = held_list(&home);
        let daemon = daemon_runs(list.pid, cmdlines);
        let held = list
            .entries
            .iter()
            .filter(|(id, _)| daemon || claude_runs(id, cmdlines))
            .map(|(id, e)| (id.clone(), e.clone()))
            .collect();
        static RAN: Cache<List> = Mutex::new(None);
        static POLICIES: Cache<HashSet<String>> = Mutex::new(None);
        Foreman {
            held,
            ran: cached(&RAN, home.join("ran.json"), read_list),
            policies: cached(&POLICIES, home.join("policy"), read_policies),
            home,
        }
    }

    pub fn held(&self) -> &HashMap<String, Entry> {
        &self.held
    }

    /// Did foreman run conversation `id`, launched in `cwd`? Asked only about a transcript with
    /// nothing but `sdk-cli` in it.
    ///
    /// `ran.json` is the answer, once foreman writes it. Until then: a lane's folder is one of
    /// foreman's own, and it keeps the sandbox policy of every session it started, named after
    /// the first 8 characters of the id. That is a by-product, not a promise.
    pub fn ran(&self, id: &str, cwd: Option<&str>) -> bool {
        self.held.contains_key(id)
            || self.ran.entries.contains_key(id)
            || cwd.is_some_and(|c| self.lane_project(c).is_some())
            || id.get(..8).is_some_and(|s| self.policies.contains(s))
    }

    /// The project of a lane by its folder, `<state>/worktrees/<project>/<lane>`: a copy of the
    /// project that is not a worktree of hive's, so no path says whose it is.
    pub fn lane_project<'a>(&self, cwd: &'a str) -> Option<&'a str> {
        let below = Path::new(cwd).strip_prefix(self.home.join("worktrees"));
        below.ok()?.iter().next()?.to_str()
    }
}

/// Fails when `dir` is in foreman's state folder. A lane's copy belongs to the lane, also while
/// the lane is closed: foreman goes on with it, lands it or deletes it.
pub fn check_folder(dir: &str) -> Result<()> {
    if home().is_some_and(|h| Path::new(dir).starts_with(h)) {
        bail!("{dir} is in foreman's own folder: hive starts nothing there");
    }
    Ok(())
}

/// Fails when foreman holds conversation `id`, and says where it is. To be asked right before
/// a window is opened for it or anything is typed into it.
pub fn check(id: &str) -> Result<()> {
    if let Some(why) = where_held(id) {
        bail!(why);
    }
    Ok(())
}

/// Where conversation `id` is while foreman holds it. The processes are only listed for one that
/// `held.json` names.
pub fn where_held(id: &str) -> Option<String> {
    let list = held_list(&home()?);
    let e = list.entries.get(id)?;
    still_held(&list, id, &build_cmdline_map()).then(|| {
        let short: String = id.chars().take(8).collect();
        format!(
            "{short} is in foreman ({}): go on with it there. hive leaves it alone until foreman closes it",
            e.key
        )
    })
}

/// Is `id`, which `list` names, held? Yes too when the processes could not be listed: the answer
/// decides whether a second Claude is started.
fn still_held(list: &List, id: &str, cmdlines: &HashMap<u32, String>) -> bool {
    cmdlines.is_empty() || daemon_runs(list.pid, cmdlines) || claude_runs(id, cmdlines)
}

/// The conversations foreman holds in `dir` or below it, by foreman's names.
pub fn held_in(dir: &Path) -> Vec<String> {
    held_where(|e| crate::common::instances::is_inside(&e.cwd, dir))
}

fn held_where(there: impl Fn(&Entry) -> bool) -> Vec<String> {
    // Nothing listed there, as nearly always: no processes to look at.
    if !home().is_some_and(|h| held_list(&h).entries.values().any(&there)) {
        return Vec::new();
    }
    let now = Foreman::load(&build_cmdline_map());
    let mut keys: Vec<String> = now
        .held
        .values()
        .filter(|e| there(e))
        .map(|e| e.key.clone())
        .collect();
    keys.sort();
    keys
}

/// `startup`, a project's startup command, for a new session in `cwd`: `claude -c` goes on with the
/// newest conversation of that directory, which may be one foreman holds. Then a fresh one starts.
pub fn without_continue(startup: &str, cwd: &str) -> String {
    use crate::common::prune::real_path;
    let here = |e: &Entry| real_path(Path::new(&e.cwd)) == real_path(Path::new(cwd));
    match fresh_start(startup) {
        Some(fresh) if !held_where(here).is_empty() => fresh,
        _ => startup.to_string(),
    }
}

/// `startup` without its `-c` / `--continue`, when it has one.
fn fresh_start(startup: &str) -> Option<String> {
    let words: Vec<&str> = startup.split_whitespace().collect();
    let fresh = if words.first().is_some_and(|w| base_name(w) == "claude") {
        let kept = words.iter().filter(|w| !["-c", "--continue"].contains(w));
        kept.copied().collect::<Vec<_>>().join(" ")
    } else {
        // A command that starts Claude somewhere in it, such as a tmux layout: `-c` can be
        // another program's there.
        startup
            .replace("claude --continue", "claude")
            .replace("claude -c", "claude")
    };
    (fresh != words.join(" ") && fresh != startup).then_some(fresh)
}

fn base_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Does process `pid` run, and is it foreman? A number can be another program's by now. Without a
/// list of processes to look in, one that runs is taken for foreman.
fn daemon_runs(pid: i32, cmdlines: &HashMap<u32, String>) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only asks whether the process exists.
    let exists = unsafe { libc::kill(pid, 0) } == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    exists
        && cmdlines.get(&(pid as u32)).is_none_or(|c| {
            // The second word too: the interpreter goes first for a script.
            let mut words = c.split_whitespace().take(2);
            words.any(|w| base_name(w) == "foreman")
        })
}

/// Does a headless Claude run conversation `id`? One in a terminal is not foreman's.
fn claude_runs(id: &str, cmdlines: &HashMap<u32, String>) -> bool {
    cmdlines.values().any(|c| {
        c.contains(id)
            && c.split_whitespace().any(|t| t == "-p" || t == "--print")
            && parse_resume_id(c).as_deref() == Some(id)
    })
}

/// What a path held when it was last read, and what the file system said about it then.
type Cache<T> = Mutex<Option<(PathBuf, Stamp, Arc<T>)>>;
type Stamp = Option<(u64, i64, i64, u64)>;

/// `read(path)`, called again only when the file or folder at `path` changed.
fn cached<T: Default>(cache: &Cache<T>, path: PathBuf, read: fn(&Path) -> T) -> Arc<T> {
    use std::os::unix::fs::MetadataExt;
    let stamp: Stamp = std::fs::metadata(&path)
        .ok()
        .map(|m| (m.ino(), m.mtime(), m.mtime_nsec(), m.size()));
    let Ok(mut last) = cache.lock() else {
        return Arc::new(read(&path));
    };
    if let Some((p, s, v)) = last.as_ref() {
        if *p == path && *s == stamp {
            return Arc::clone(v);
        }
    }
    let v = Arc::new(match stamp {
        Some(_) => read(&path),
        None => T::default(),
    });
    *last = Some((path, stamp, Arc::clone(&v)));
    v
}

fn held_list(home: &Path) -> Arc<List> {
    static HELD: Cache<List> = Mutex::new(None);
    cached(&HELD, home.join("held.json"), read_list)
}

/// An entry that is not what hive expects still counts, without its details: that it is listed is
/// what matters.
fn read_list(path: &Path) -> List {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    parse_list(&text)
}

fn parse_list(text: &str) -> List {
    let v: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let entries = v["conversations"].as_object();
    List {
        pid: v["pid"]
            .as_i64()
            .and_then(|p| i32::try_from(p).ok())
            .unwrap_or(0),
        entries: entries
            .into_iter()
            .flatten()
            .filter(|(id, _)| crate::common::registry::is_plain_id(id))
            .map(|(id, e)| {
                let e = serde_json::from_value(e.clone()).unwrap_or_default();
                (id.clone(), e)
            })
            .collect(),
    }
}

/// `policy/12285b49.json` → `12285b49`. The folder has files of other kinds too.
fn read_policies(dir: &Path) -> HashSet<String> {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    files
        .filter_map(|f| {
            let name = f.file_name().to_str()?.strip_suffix(".json")?.to_string();
            let hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
            (name.len() == 8 && name.chars().all(hex)).then_some(name)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "12285b49-64b7-4bfd-a807-85ce58e82758";

    #[test]
    fn a_list_is_read_as_far_as_it_makes_sense() {
        let l = parse_list(&format!(
            r#"{{"pid": 7, "at": 1, "new": [], "conversations": {{
                "{ID}": {{"key": "bazaar/@12285b49", "project": "bazaar", "cwd": "/p", "lane": false, "owner": 9}},
                "odd": 3, "../../x": {{}} }}}}"#
        ));
        assert_eq!(l.pid, 7);
        assert_eq!(l.entries[ID].key, "bazaar/@12285b49");
        assert_eq!(l.entries["odd"], Entry::default());
        assert_eq!(l.entries.len(), 2, "an id that is none is not taken");
        for text in ["", "x", "[]", "3", r#"{"conversations": []}"#] {
            let l = parse_list(text);
            assert!(l.pid == 0 && l.entries.is_empty(), "{text}");
        }
    }

    #[test]
    fn a_daemon_is_a_process_that_runs_and_is_foreman() {
        let me = std::process::id();
        let named = |c: &str| HashMap::from([(me, c.to_string())]);
        assert!(daemon_runs(me as i32, &named("/x/bin/foreman serve")));
        for other in [
            "/usr/bin/vim",
            "vim /p/foreman/src/main.rs",
            "claude --resume x 'fix foreman'",
        ] {
            assert!(!daemon_runs(me as i32, &named(other)), "{other}");
        }
        assert!(daemon_runs(me as i32, &HashMap::new()), "ps failed");
        assert!(!daemon_runs(0, &HashMap::new()));
        // Above every pid there can be.
        assert!(!daemon_runs(i32::MAX, &HashMap::new()));
    }

    #[test]
    fn only_a_headless_claude_of_that_id_counts_as_foremans() {
        let runs = |c: &str| claude_runs(ID, &HashMap::from([(1, c.to_string())]));
        assert!(runs(&format!(
            "claude -p --input-format stream-json --resume {ID}"
        )));
        assert!(runs(&format!("claude -p --session-id {ID} --model opus")));
        // As foreman starts it, twice in the list: the sandbox's wrapper, and Claude itself.
        let claude = format!(
            r#"claude -p --input-format stream-json --output-format stream-json --permission-prompt-tool stdio --resume {ID} --model opus --permission-mode plan --setting-sources project,local --settings {{"disableAllHooks":true}} --mcp-config /h/.local/state/foreman/policy/12285b49.mcp.json --strict-mcp-config"#
        );
        assert!(runs(&claude));
        assert!(runs(&format!(
            "/n/bin/node /h/.local/state/foreman/policy/box.mjs /n/lib/sandbox-runtime /h/.local/state/foreman/policy/12285b49.json 4777,5000 {claude}"
        )));
        // In a window, a fork of it, or something that only mentions it.
        assert!(!runs(&format!("claude --resume {ID}")));
        assert!(!runs(&format!(
            "claude -p --resume {ID} --fork-session --session-id 00000000-0000-4000-8000-000000000000"
        )));
        assert!(!runs(&format!("less -p x {ID}.jsonl")));
    }

    #[test]
    fn when_the_processes_cannot_be_listed_a_listed_one_stays_held() {
        let gone = parse_list(&format!(r#"{{"conversations": {{"{ID}": {{}}}}}}"#));
        let other = HashMap::from([(1, "/sbin/launchd".to_string())]);
        assert!(still_held(&gone, ID, &HashMap::new()));
        assert!(!still_held(&gone, ID, &other));
    }

    #[test]
    fn a_startup_command_loses_only_claudes_own_continue() {
        let fresh = |c: &str| fresh_start(c);
        assert_eq!(fresh("claude -c").as_deref(), Some("claude"));
        assert_eq!(
            fresh("claude --model opus --continue").as_deref(),
            Some("claude --model opus")
        );
        assert_eq!(
            fresh("tmux split-window -h && tmux send-keys 'top -c' Enter 'claude -c' Enter")
                .as_deref(),
            Some("tmux split-window -h && tmux send-keys 'top -c' Enter 'claude' Enter")
        );
        for same in ["claude", "nvim", "claude  --model opus", "top -c", ""] {
            assert_eq!(fresh(same), None, "{same}");
        }
    }

    #[test]
    fn a_lanes_folder_names_its_project() {
        let f = Foreman {
            home: "/s/foreman".into(),
            ..Default::default()
        };
        assert_eq!(
            f.lane_project("/s/foreman/worktrees/bazaar/tidy/src"),
            Some("bazaar")
        );
        for no in ["/s/foreman/worktrees", "/s/foreman", "/s/foreman2/x", ""] {
            assert_eq!(f.lane_project(no), None, "{no}");
        }
    }
}
