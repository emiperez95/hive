//! A child that is finished: it reported, nothing came to it since, and it sleeps. Lists fold
//! such rows away under the conversation that started them (`serve::server::mark_finished`,
//! the one place that decides it), and one of `hive ask` closes after a day.
//!
//! - **The end of a report's turn puts it to sleep** ([`sleep_after_report`]), in its window: it
//!   can be needed again, and until then it only costs memory. A message wakes it.
//! - **"Nothing since" is read from what is there**, its inbox and its transcript, and not kept
//!   on record: so it holds for a child that an older hive started, and one that was typed to
//!   in a terminal. In doubt something came: then its row stays.
//! - A wake alone changes nothing. A turn does, until the next report.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::auto_sleep::{self, Done, Screens};
use crate::common::registry::{
    Conversation, ConversationOverlay, ConversationRegistry, ConversationSidecar,
};
use crate::common::reports::{self, short, Inbox};
use crate::common::{asleep, close_unused, jsonl, persistence};

/// On the row of a finished child: where the fold that holds it goes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Finished {
    /// The conversation that started it: the fold stands under that one's row.
    pub manager: String,
    /// Its project, as the lists group by it, for when it has no row. `None` = not known: then
    /// the child's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

// ── Nothing since the report ────────────────────────────────────────────────

/// Has conversation `id` handed in its work, with no message and no turn since? `turns`
/// remembers what the transcripts said.
pub fn handed_in(id: &str, o: &ConversationOverlay, turns: &mut Turns) -> bool {
    // One on another machine is that machine's to tell.
    let child = o.reports_to.is_some() && o.remote.is_none();
    let Some(reported) = o.reported_at.as_deref().filter(|_| child) else {
        return false;
    };
    let Some(reported) = time(reported) else {
        return false;
    };
    let came = |r: &reports::Report| time(&r.at).is_none_or(|at| at > reported);
    let inbox = Inbox::of(id).and_then(|i| i.load_strict());
    let told = inbox.map_or(true, |all| all.iter().any(came));
    !told && !turns.since(id, reported)
}

fn time(rfc3339: &str) -> Option<DateTime<Utc>> {
    let t = DateTime::parse_from_rfc3339(rfc3339).ok()?;
    Some(t.with_timezone(&Utc))
}

/// What the transcripts said about turns after a report, so that one is read again only after
/// it changed.
#[derive(Default)]
pub struct Turns(HashMap<String, Look>);

struct Look {
    transcript: PathBuf,
    /// Its size and time then, and the report it was read for.
    of: (u64, Option<SystemTime>, DateTime<Utc>),
    began: bool,
}

impl Turns {
    /// Did a turn begin in `id` after `reported`? True when that can't be told.
    fn since(&mut self, id: &str, reported: DateTime<Utc>) -> bool {
        let stamp = |p: &Path| {
            let m = std::fs::metadata(p).ok()?;
            Some((m.len(), m.modified().ok(), reported))
        };
        let known = self.0.get(id);
        // Before the read: what is written during it is seen the next time.
        let now = known.and_then(|l| Some((l.transcript.clone(), stamp(&l.transcript)?)));
        if let (Some(l), Some((_, of))) = (known, &now) {
            if l.of == *of {
                return l.began;
            }
        }
        let found = || {
            let (path, _) = jsonl::latest_transcript(id)?;
            let of = stamp(&path)?;
            Some((path, of))
        };
        let Some((transcript, of)) = now.or_else(found) else {
            return true;
        };
        let began = turn_since(&transcript, reported);
        let look = Look {
            transcript,
            of,
            began,
        };
        self.0.insert(id.to_string(), look);
        began
    }

    /// Forget the conversations that are not in `ids`.
    pub fn keep(&mut self, ids: &HashSet<String>) {
        self.0.retain(|id, _| ids.contains(id));
    }
}

/// Reads `transcript` from its end back to `reported`, which is a few lines for a child that did
/// nothing since.
fn turn_since(transcript: &Path, reported: DateTime<Utc>) -> bool {
    let mut n = 100;
    loop {
        // The last one first.
        let lines = jsonl::read_last_lines(transcript, n);
        for line in &lines {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(at) = v["timestamp"].as_str().and_then(time) else {
                continue;
            };
            if at > reported {
                if begins_turn(&v) {
                    return true;
                }
            } else if matches!(v["type"].as_str(), Some("user" | "assistant")) {
                // Not at any other line: one can be written later than its time says.
                return false;
            }
        }
        // The whole file, or as far back as is read at all.
        if lines.len() < n {
            return true;
        }
        n *= 10;
    }
}

/// Something to work on: a prompt, whoever sent it, also one typed while a turn ran, and the
/// notice of background work that starts a turn. Not one that only joins a turn, not a tool's
/// result, and not what Claude writes for itself.
fn begins_turn(v: &Value) -> bool {
    if v["isSidechain"] == true || v["isMeta"] == true || v["isCompactSummary"] == true {
        return false;
    }
    match v["type"].as_str() {
        Some("user") => {
            let parts = v["message"]["content"].as_array();
            !parts.is_some_and(|p| p.iter().any(|b| b["type"] == "tool_result"))
        }
        Some("attachment") => {
            let a = &v["attachment"];
            a["type"] == "queued_command" && a["commandMode"] != "task-notification"
        }
        _ => false,
    }
}

// ── Asleep at the end of the report's turn ──────────────────────────────────

/// Put `id` to sleep now that the turn in which it reported is over. An error says why it stays
/// awake: then automatic sleep takes it later, like any other.
pub fn sleep_after_report(id: &str) -> Result<()> {
    asleep::put_to_sleep_if(id, |c| {
        if c.pinned {
            bail!("{} stays awake: it is pinned", short(id));
        }
        auto_sleep::off_screen(c).map_err(|e| e.context(format!("{} stays awake", short(id))))?;
        let sidecar = ConversationSidecar::load_strict()?;
        let wait = sidecar.conversations.get(id).and_then(|o| o.wait.as_ref());
        // Its own step puts it to sleep, and says what wakes it.
        if wait.is_some_and(reports::Wait::is_coming) {
            bail!("{} asked to wait, which puts it to sleep", short(id));
        }
        Ok(())
    })
}

// ── Closed after a day ──────────────────────────────────────────────────────

/// A finished child of `hive ask` closes when it was not used for this long.
const UNUSED: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the ones to close are looked for.
const EVERY: Duration = Duration::from_secs(5 * 60);
const LOG: &str = "finished.log";

/// Is `c` a child without a worktree of its own that is finished since `unused`? Its window is
/// all that closes with it: one with a worktree is the manager's to remove, after the merge.
fn may_close(
    c: &Conversation,
    o: &ConversationOverlay,
    unused: Duration,
    now: DateTime<Utc>,
    turns: &mut Turns,
) -> bool {
    let id = c.id.as_str();
    let used = c.last_activity.as_deref().and_then(time);
    let slept = c.asleep.as_deref().and_then(time);
    // A wake and the sleep after it are a use too.
    let long_ago = |t: DateTime<Utc>| (now - t).to_std().is_ok_and(|d| d >= unused);
    let here = !c.is_remote() && !c.is_frozen() && c.in_foreman().is_none();
    here && o.shared_checkout
        && used.is_some_and(long_ago)
        && slept.is_some_and(long_ago)
        && handed_in(id, o, turns)
}

/// Is something from before its report still open with `id`: a message it did not read, a reply
/// that it owes?
fn has_open_messages(id: &str, sidecar: &ConversationSidecar) -> bool {
    reports::conv_marks(id, sidecar).is_some_and(|m| m.has_open_messages())
}

/// Held by the data thread of `hive web`.
pub struct Watch {
    last: Option<Instant>,
    unused: Duration,
    screens: Screens,
    running: Arc<AtomicBool>,
    /// Why one stays, each told to the log once.
    said: Arc<Mutex<HashSet<String>>>,
}

impl Watch {
    pub fn new(screens: Screens) -> Self {
        // For the tests, which can't wait for a day.
        let secs = std::env::var("HIVE_CLOSE_FINISHED_SECS").ok();
        let secs = secs.and_then(|s| s.parse().ok());
        Watch {
            last: None,
            unused: secs.map_or(UNUSED, Duration::from_secs),
            screens,
            running: Arc::default(),
            said: Arc::default(),
        }
    }

    /// Called on every refresh; looks at one every five minutes, on a thread of its own.
    pub fn tick(&mut self, reg: &ConversationRegistry) {
        let now = Instant::now();
        let every = EVERY.min(self.unused);
        let waits = self.last.is_some_and(|t| now.duration_since(t) < every);
        if waits || self.running.load(Ordering::Acquire) {
            return;
        }
        self.last = Some(now);
        let asleep = reg.conversations.values().filter(|c| c.is_asleep());
        let asleep: Vec<Conversation> = asleep.cloned().collect();
        if asleep.is_empty() {
            return;
        }
        let (unused, screens) = (self.unused, self.screens.clone());
        let (said, running) = (Arc::clone(&self.said), Arc::clone(&self.running));
        running.store(true, Ordering::Release);
        std::thread::spawn(move || {
            let _done = Done(running);
            close_unused_ones(&asleep, unused, &screens, &said);
        });
    }
}

fn close_unused_ones(
    asleep: &[Conversation],
    unused: Duration,
    screens: &Screens,
    said: &Mutex<HashSet<String>>,
) {
    let mut turns = Turns::default();
    let mut may_go = |c: &Conversation| -> Result<bool> {
        let (sidecar, id) = (ConversationSidecar::load_strict()?, c.id.as_str());
        let o = sidecar.conversations.get(id);
        let over = o.is_some_and(|o| may_close(c, o, unused, Utc::now(), &mut turns));
        Ok(over && !has_open_messages(id, &sidecar))
    };
    let mut over = Vec::new();
    for c in asleep {
        match may_go(c) {
            Ok(true) => over.push(c),
            Ok(false) => {}
            Err(e) => return say(said, &format!("nothing is closed: {e}")),
        }
    }
    if over.is_empty() {
        return;
    }
    let shown = screens.ago().into_keys().collect();
    for c in over {
        let id = c.id.as_str();
        let place = c.parent.as_deref().unwrap_or("(no project)");
        // Anew for each: the one before it took its time.
        let reg = crate::common::conversations::gather_conversations();
        let Some(c) = reg.conversations.get(id).filter(|c| c.is_asleep()) else {
            continue;
        };
        if !may_go(c).unwrap_or(false) {
            continue;
        }
        match close_unused::close_one(c, &reg, unused, &shown) {
            Ok(()) => {
                persistence::append_log(LOG, &format!("closed {} ({place})", short(id)));
                // Filed in the very moment of the close: whoever sent it was not told of that.
                if Inbox::of(id).is_ok_and(|i| i.unannounced() > 0) {
                    let back = crate::common::conversations::bring_back(id, None);
                    let how =
                        back.map_or_else(|e| format!("not reopened: {e}"), |_| "reopened".into());
                    persistence::append_log(LOG, &format!("{} got a message: {how}", short(id)));
                }
            }
            Err(e) => say(said, &format!("{} ({place}) stays: {e}", short(id))),
        }
    }
}

fn say(said: &Mutex<HashSet<String>>, what: &str) {
    let mut said = said.lock().unwrap_or_else(|e| e.into_inner());
    if said.insert(what.to_string()) {
        persistence::append_log(LOG, what);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(s: u32) -> String {
        format!("2026-12-31T10:00:{s:02}.500Z")
    }

    /// Did a turn begin after second 10 in a transcript of `lines`?
    fn since(name: &str, lines: &[Value]) -> bool {
        let file = std::env::temp_dir().join(format!("hive-fin-{name}-{}", std::process::id()));
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&file, text).unwrap();
        let began = turn_since(&file, time(&at(10)).unwrap());
        std::fs::remove_file(&file).unwrap();
        began
    }

    fn prompt(s: u32) -> Value {
        json!({"type": "user", "timestamp": at(s), "message": {"role": "user", "content": "do it"}})
    }

    fn reply(s: u32) -> Value {
        json!({"type": "assistant", "timestamp": at(s), "message": {"role": "assistant",
            "content": [{"type": "text", "text": "done"}]}})
    }

    #[test]
    fn a_turn_after_the_report_is_told_from_the_end_of_the_reports_own() {
        let result = json!({"type": "user", "timestamp": at(11), "message": {"role": "user",
            "content": [{"type": "tool_result", "content": "Reported"}]}});
        let own = [prompt(1), reply(9), result, reply(12)];
        let with = |name: &str, more: &[Value]| since(name, &[&own[..], more].concat());
        assert!(!with("own", &[]));
        // What Claude writes by itself, and a subagent's prompt.
        let mut meta = prompt(20);
        meta["isMeta"] = json!(true);
        let mut side = prompt(20);
        side["isSidechain"] = json!(true);
        let mut compact = prompt(20);
        compact["isCompactSummary"] = json!(true);
        let title = json!({"type": "ai-title", "aiTitle": "t"});
        let late = json!({"type": "system", "timestamp": at(2)});
        assert!(!with("meta", &[meta, side, compact, title]));
        assert!(with("more", &[prompt(20), reply(21)]));
        // A line that is written later than it says does not end the search.
        assert!(with("late", &[prompt(20), late]));
        let queued = |mode: &str| {
            json!({"type": "attachment", "timestamp": at(11),
                "attachment": {"type": "queued_command", "commandMode": mode, "prompt": "and"}})
        };
        assert!(with("typed", &[queued("prompt")]));
        assert!(!with("task", &[queued("task-notification")]));
        // The same notice after the turn is a turn of its own.
        let mut notice = prompt(20);
        notice["turnOrigin"] = json!("task_notification");
        assert!(with("notice", &[notice]));
    }

    #[test]
    fn it_reads_back_to_the_report_however_much_was_written_since_and_in_doubt_says_yes() {
        let long: Vec<Value> = (0..250).map(|_| reply(30)).collect();
        assert!(!since(
            "long",
            &[&[prompt(1), reply(9)], &long[..]].concat()
        ));
        assert!(since(
            "turn",
            &[&[prompt(1), reply(9), prompt(11)], &long[..]].concat()
        ));
        // Nothing in it is as old as the report: it can't be told.
        assert!(since("young", &[reply(30)]));
        assert!(since("empty", &[]));
        assert!(turn_since(Path::new("/nowhere.jsonl"), Utc::now()));
    }

    #[test]
    fn only_an_asked_child_that_was_long_unused_closes() {
        let id = "00000000-0000-4000-8000-0000000000f2";
        let file = std::env::temp_dir().join(format!("hive-fin-close-{}", std::process::id()));
        std::fs::write(&file, "x").unwrap();
        let of = std::fs::metadata(&file).unwrap().modified().ok();
        let now = time("2027-01-02T10:00:00Z").unwrap();
        let ago = |h: i64| Some((now - chrono::TimeDelta::hours(h)).to_rfc3339());
        let may = |change: &dyn Fn(&mut Conversation, &mut ConversationOverlay)| {
            let mut c: Conversation = serde_json::from_value(json!({
                "id": id, "cwd": "/p", "lifecycle": "Live",
                "last_activity": ago(24), "asleep": ago(24),
            }))
            .unwrap();
            let mut o = ConversationOverlay {
                reports_to: Some("m".into()),
                reported_at: ago(25),
                shared_checkout: true,
                ..Default::default()
            };
            change(&mut c, &mut o);
            let look = Look {
                transcript: file.clone(),
                of: (1, of, time(&ago(25).unwrap()).unwrap()),
                began: false,
            };
            let mut turns = Turns(HashMap::from([(id.to_string(), look)]));
            may_close(&c, &o, UNUSED, now, &mut turns)
        };
        assert!(may(&|_, _| {}), "exactly a day");
        assert!(!may(&|c, _| c.last_activity = ago(23)));
        assert!(!may(&|c, _| c.last_activity = None));
        assert!(!may(&|c, _| c.asleep = ago(23)), "woken and asleep again");
        assert!(!may(&|c, _| c.asleep = Some(String::new())), "not known");
        assert!(!may(&|c, _| c.asleep = ago(-1)), "the clock was set back");
        assert!(!may(&|c, _| c.host = Some("mini".into())));
        assert!(!may(&|c, _| c.foreman = Some("lane".into())));
        assert!(!may(&|_, o| o.shared_checkout = false), "it has a worktree");
        assert!(!may(&|_, o| o.reported_at = None));
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn only_a_child_that_reported_here_has_handed_in() {
        let mut turns = Turns::default();
        let id = "00000000-0000-4000-8000-0000000000f1";
        let o = ConversationOverlay {
            reports_to: Some("m".into()),
            reported_at: Some(at(10)),
            ..Default::default()
        };
        // No transcript: in doubt something came.
        assert!(!handed_in(id, &o, &mut turns));
        let reported = time(&at(10)).unwrap();
        let file = std::env::temp_dir().join(format!("hive-fin-memo-{}", std::process::id()));
        std::fs::write(&file, "x").unwrap();
        let of = (
            1,
            std::fs::metadata(&file).unwrap().modified().ok(),
            reported,
        );
        let look = |began| Look {
            transcript: file.clone(),
            of,
            began,
        };
        // Unchanged, it is not read again.
        turns.0.insert(id.into(), look(false));
        assert!(handed_in(id, &o, &mut turns));
        for change in [
            |o: &mut ConversationOverlay| o.reports_to = None,
            |o: &mut ConversationOverlay| o.reported_at = None,
            |o: &mut ConversationOverlay| o.remote = Some("mini".into()),
        ] {
            let mut o = o.clone();
            change(&mut o);
            assert!(!handed_in(id, &o, &mut turns));
        }
        turns.0.insert(id.into(), look(true));
        assert!(!handed_in(id, &o, &mut turns));
        turns.keep(&HashSet::new());
        assert!(turns.0.is_empty());
        std::fs::remove_file(&file).unwrap();
    }
}
