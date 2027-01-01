//! Which idle conversations wait for a timer: a wakeup or `/loop`, a session cron, a Monitor.
//! The Recent view lists those as active, and its row says which.
//!
//! - **`hive web` looks when a turn ends**, on a thread of its own, one conversation at a time
//!   ([`Watch`]). Finding a timer takes the whole transcript (`run_work`), so a file is read again
//!   only after it changed, and the refresh loop uses what was found.
//! - **A time that passes needs no look.** A wakeup that fired starts a turn, which changes the
//!   file. One whose time passed without a turn is left out from then on ([`LATE_MS`]).
//! - **Only what is certainly on.** Keeping a Claude awake is another question, with the opposite
//!   answer in doubt: that is `run_work::alive`, and nothing here changes it.
//! - What was found belongs to one process: another Claude that runs the conversation later is
//!   looked at anew.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeZone};

use crate::common::auto_sleep::{awake_here, Done};
use crate::common::debug::debug_log;
use crate::common::registry::{Conversation, ConversationRegistry};
use crate::common::run_work::{self, Kind, Stamps, Timer};
use crate::ipc::messages::SessionStatus;

/// A timer is listed until so long after its time: the turn it starts is not there at once.
const LATE_MS: i64 = 60_000;
/// Are the files still the same? Asked this often for one that seems unchanged.
const AGAIN: Duration = Duration::from_secs(10);
/// One that could not be read is tried again after this.
const RETRY: Duration = Duration::from_secs(60);

/// What moves when a turn ends: when its status changed, and its last use.
type Turn = (Option<i64>, Option<String>);

/// What was found about one conversation.
#[derive(Clone)]
struct Look {
    /// When the Claude it was found for started.
    started_ms: i64,
    turn: Turn,
    at: Instant,
    transcript: Option<PathBuf>,
    /// The files as they were read. `None`: they could not be.
    stamps: Option<Stamps>,
    timers: Vec<Timer>,
}

struct Job {
    id: String,
    started_ms: i64,
    turn: Turn,
}

type Looks = Arc<Mutex<HashMap<String, Look>>>;

/// Held by the data thread of `hive web`.
#[derive(Default)]
pub struct Watch {
    looks: Looks,
    running: Arc<AtomicBool>,
}

fn lock(looks: &Looks) -> MutexGuard<'_, HashMap<String, Look>> {
    looks.lock().unwrap_or_else(|e| e.into_inner())
}

/// The idle conversations here whose Claude is known, with when it started.
fn idle(reg: &ConversationRegistry) -> impl Iterator<Item = (&Conversation, i64)> {
    awake_here(reg)
        .filter(|c| c.status.as_ref().map(|s| &s.status) == Some(&SessionStatus::Waiting))
        .filter_map(|c| Some((c, c.claude_started_ms?)))
}

impl Watch {
    /// Called on every refresh. Reads no file itself.
    pub fn tick(&self, reg: &ConversationRegistry) {
        let jobs = self.due(reg, Instant::now());
        if jobs.is_empty() || self.running.swap(true, Ordering::AcqRel) {
            return;
        }
        let (looks, running) = (Arc::clone(&self.looks), Done(Arc::clone(&self.running)));
        std::thread::spawn(move || {
            // Also when a look panics: the next ones must not wait for it for ever.
            let _running = running;
            for job in jobs {
                look(job, &looks, crate::common::jsonl::transcripts_of);
            }
        });
    }

    /// The conversations to look at now. What was found for one that is gone, or that another
    /// Claude runs by now, is dropped.
    fn due(&self, reg: &ConversationRegistry, now: Instant) -> Vec<Job> {
        let mut looks = lock(&self.looks);
        let here: HashMap<&str, Option<i64>> = awake_here(reg)
            .map(|c| (c.id.as_str(), c.claude_started_ms))
            .collect();
        looks.retain(|id, l| here.get(id.as_str()) == Some(&Some(l.started_ms)));
        idle(reg)
            .filter_map(|(c, started_ms)| {
                let id = c.id.as_str();
                let turn = (c.status_since_ms, c.last_activity.clone());
                let due = looks.get(id).is_none_or(|l| {
                    let wait = if l.stamps.is_some() { AGAIN } else { RETRY };
                    l.turn != turn || now.duration_since(l.at) >= wait
                });
                due.then(|| Job {
                    id: id.to_string(),
                    started_ms,
                    turn,
                })
            })
            .collect()
    }

    /// The idle conversations that wait for a timer, by id, and what is on, in words.
    pub fn waiting<Tz: TimeZone>(
        &self,
        reg: &ConversationRegistry,
        now: &DateTime<Tz>,
    ) -> HashMap<String, Vec<String>>
    where
        Tz::Offset: std::fmt::Display,
    {
        let looks = lock(&self.looks);
        idle(reg)
            .filter_map(|(c, started_ms)| {
                let look = looks.get(c.id.as_str())?;
                // Idle since after its time: the turn that it started is over.
                let fired = |t: &Timer| {
                    t.kind == Kind::Once && c.status_since_ms.is_some_and(|s| s >= t.until_ms)
                };
                let on: Vec<Timer> = look.timers.iter().filter(|t| !fired(t)).cloned().collect();
                let said = describe(&on, now);
                let on = look.started_ms == started_ms && !said.is_empty();
                on.then(|| (c.id.as_str().to_string(), said))
            })
            .collect()
    }
}

/// Look at one conversation, and read its files if they changed. `copies`: its transcripts, by id.
/// What was found before stays in `looks` meanwhile, or its row would come and go.
fn look(job: Job, looks: &Looks, copies: impl Fn(&str) -> Vec<PathBuf>) {
    let before = lock(looks).get(&job.id).cloned();
    let before = before.filter(|l| l.started_ms == job.started_ms);
    // Which copy is written to can change with a turn, and only then.
    let transcript = before
        .as_ref()
        .filter(|l| l.turn == job.turn)
        .and_then(|l| l.transcript.clone())
        .or_else(|| newest(copies(&job.id)));
    let before = before.filter(|l| l.transcript == transcript);
    let stamps = before.as_ref().and_then(|l| l.stamps.clone());
    let same = before.filter(|l| l.stamps.as_ref().is_some_and(Stamps::still_true));
    let (stamps, timers) = match (same, &transcript) {
        (Some(l), _) => (l.stamps, l.timers),
        // Not written yet: that comes with its first prompt.
        (None, None) => (None, Vec::new()),
        (None, Some(t)) => match run_work::timers(t, job.started_ms, stamps.as_ref()) {
            Ok((timers, stamps)) => (Some(stamps), timers),
            Err(e) => {
                debug_log(&format!("timers of {}: {}: {e}", job.id, t.display()));
                (None, Vec::new())
            }
        },
    };
    let look = Look {
        started_ms: job.started_ms,
        turn: job.turn,
        at: Instant::now(),
        transcript,
        stamps,
        timers,
    };
    lock(looks).insert(job.id, look);
}

/// A fork into another profile leaves a copy behind: the one that is written to is the newest.
fn newest(copies: Vec<PathBuf>) -> Option<PathBuf> {
    let changed = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    copies.into_iter().max_by_key(|p| changed(p))
}

/// What is still on, in words: `wakes at 15:40` first, the next one before the others, then
/// `runs every hour at :23`, then `Monitor on: the deploy`.
fn describe<Tz: TimeZone>(timers: &[Timer], now: &DateTime<Tz>) -> Vec<String>
where
    Tz::Offset: std::fmt::Display,
{
    let now_ms = now.timestamp_millis();
    let mut on: Vec<&Timer> = timers
        .iter()
        .filter(|t| t.until_ms + LATE_MS > now_ms)
        .collect();
    on.sort_by_key(|t| (&t.kind, t.until_ms));
    on.into_iter()
        .filter_map(|t| {
            Some(match &t.kind {
                Kind::Once => {
                    let at = now.timezone().timestamp_millis_opt(t.until_ms).single()?;
                    match at.date_naive() == now.date_naive() {
                        true => at.format("wakes at %H:%M").to_string(),
                        false => at.format("wakes on %b %-d at %H:%M").to_string(),
                    }
                }
                Kind::Repeats(None) => "runs on a schedule".to_string(),
                Kind::Repeats(Some(schedule)) => format!("runs {}", mid_sentence(schedule)),
                Kind::Watches(what) if what.is_empty() => "Monitor on".to_string(),
                Kind::Watches(what) => format!("Monitor on: {what}"),
            })
        })
        .collect()
}

/// `Every hour` as it reads after another word.
fn mid_sentence(s: &str) -> String {
    let mut all = s.chars();
    match all.next() {
        Some(first) => first.to_lowercase().chain(all).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const MIN: i64 = 60_000;

    /// Noon, and a time so many minutes from it.
    fn noon() -> DateTime<chrono::FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-31T12:00:00-03:00").unwrap()
    }
    fn ms(min: i64) -> i64 {
        noon().timestamp_millis() + min * MIN
    }

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Dir {
            let d = std::env::temp_dir().join(format!("hive-timers-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
        fn file(&self) -> PathBuf {
            self.0.join("a.jsonl")
        }
        /// The result of a call, and the call, made so many minutes from noon.
        fn add(&self, min: i64, tool: &str, result: Value) {
            use std::io::Write;
            let at = DateTime::from_timestamp_millis(ms(min))
                .unwrap()
                .to_rfc3339();
            let id = format!("{tool}{min}");
            let lines = [
                json!({"type": "assistant", "timestamp": at, "message": {"content": [
                    {"type": "tool_use", "id": id, "name": tool, "input": {"description": "the deploy"}}]}}),
                json!({"type": "user", "timestamp": at, "toolUseResult": result, "message": {"content": [
                    {"type": "tool_result", "tool_use_id": id, "content": "ok"}]}}),
            ];
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.file())
                .unwrap();
            for l in lines {
                writeln!(f, "{l}").unwrap();
            }
        }
        fn wakeup(&self, min: i64, at: i64) {
            self.add(min, "ScheduleWakeup", json!({"scheduledFor": ms(at)}));
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `a`, idle in a window, its Claude started an hour before noon.
    fn reg() -> ConversationRegistry {
        let mut c: Conversation = serde_json::from_value(json!({
            "id": "a", "cwd": "/x", "lifecycle": "Live",
            "status": {"status": "Waiting", "needs_attention": false},
            "placement": {"session_name": "s", "window_index": "1", "window_name": "w",
                          "pane_id": "%7"},
        }))
        .unwrap();
        c.claude_started_ms = Some(ms(-60));
        let mut reg = ConversationRegistry::default();
        reg.conversations.insert("a".into(), c);
        reg
    }

    fn change(reg: &mut ConversationRegistry, f: impl FnOnce(&mut Conversation)) {
        f(reg.conversations.get_mut("a").unwrap());
    }

    /// What the thread does in one go. How many it looked at.
    fn pass(w: &Watch, reg: &ConversationRegistry, d: &Dir, now: Instant) -> usize {
        let jobs = w.due(reg, now);
        let n = jobs.len();
        for job in jobs {
            look(job, &w.looks, |_| vec![d.file()]);
        }
        n
    }

    fn said(w: &Watch, reg: &ConversationRegistry, min: i64) -> Vec<String> {
        let now = noon() + chrono::Duration::minutes(min);
        w.waiting(reg, &now).remove("a").unwrap_or_default()
    }

    #[test]
    fn a_wakeup_is_listed_until_its_time_passed_or_it_is_called_off() {
        let (d, w, mut reg) = (Dir::new("wakeup"), Watch::default(), reg());
        let t = Instant::now();
        d.wakeup(0, 20);
        assert!(said(&w, &reg, 0).is_empty(), "nobody looked yet");
        pass(&w, &reg, &d, t);
        assert_eq!(said(&w, &reg, 0), ["wakes at 12:20"]);
        assert_eq!(said(&w, &reg, 20), ["wakes at 12:20"], "about to start");
        // No turn began, and the file is the same: nobody has to look.
        assert!(said(&w, &reg, 21).is_empty());
        // Its turn took less than a minute, and the file is not read again yet.
        change(&mut reg, |c| c.status_since_ms = Some(ms(20) + 30_000));
        let now = noon() + chrono::Duration::seconds(20 * 60 + 31);
        assert!(w.waiting(&reg, &now).is_empty());
        // Called off in a turn.
        d.add(5, "ScheduleWakeup", json!({"stopped": true}));
        change(&mut reg, |c| c.status_since_ms = Some(ms(5)));
        assert_eq!(pass(&w, &reg, &d, t), 1, "its turn ended");
        assert!(said(&w, &reg, 6).is_empty());
    }

    #[test]
    fn a_file_is_read_again_only_after_it_changed() {
        let (d, w, mut reg) = (Dir::new("same"), Watch::default(), reg());
        let t = Instant::now();
        d.wakeup(0, 20);
        pass(&w, &reg, &d, t);
        assert_eq!(pass(&w, &reg, &d, t), 0);
        // Another time of the same length, and the file's own time put back: who reads it sees it.
        let old = std::fs::metadata(d.file()).unwrap().modified().unwrap();
        let text = std::fs::read_to_string(d.file()).unwrap();
        let other = text.replace(&ms(20).to_string(), &ms(40).to_string());
        assert_eq!(other.len(), text.len());
        std::fs::write(d.file(), other).unwrap();
        let f = std::fs::File::options()
            .append(true)
            .open(d.file())
            .unwrap();
        f.set_modified(old).unwrap();
        change(&mut reg, |c| c.last_activity = Some("later".into()));
        assert_eq!(pass(&w, &reg, &d, t), 1, "looked at");
        assert_eq!(said(&w, &reg, 0), ["wakes at 12:20"], "and not read");
        // Also when nothing else told of the change, though not at once.
        f.set_modified(old + Duration::from_secs(1)).unwrap();
        let soon = Instant::now() + AGAIN;
        assert_eq!(pass(&w, &reg, &d, soon), 1);
        assert_eq!(said(&w, &reg, 0), ["wakes at 12:40"]);
    }

    #[test]
    fn what_was_found_stays_while_it_is_looked_at_again() {
        let (d, w, mut reg) = (Dir::new("during"), Watch::default(), reg());
        d.wakeup(0, 20);
        pass(&w, &reg, &d, Instant::now());
        change(&mut reg, |c| c.last_activity = Some("later".into()));
        let jobs = w.due(&reg, Instant::now());
        assert_eq!(jobs.len(), 1);
        for job in jobs {
            let during = |_: &str| {
                assert_eq!(said(&w, &reg, 0), ["wakes at 12:20"]);
                vec![d.file()]
            };
            look(job, &w.looks, during);
        }
        assert_eq!(said(&w, &reg, 0), ["wakes at 12:20"]);
    }

    #[test]
    fn of_two_copies_the_one_that_is_written_to_counts_from_the_next_turn_on() {
        let (one, two) = (Dir::new("copy1"), Dir::new("copy2"));
        one.wakeup(0, 20);
        two.wakeup(0, 40);
        let set = |d: &Dir, min: u64| {
            let f = std::fs::File::options().append(true).open(d.file());
            let at = std::time::UNIX_EPOCH + Duration::from_secs(min * 60);
            f.unwrap().set_modified(at).unwrap();
        };
        let (w, mut reg) = (Watch::default(), reg());
        let mut next = |turn: i64, turned: bool| {
            change(&mut reg, |c| c.status_since_ms = Some(turn));
            for job in w.due(&reg, Instant::now()) {
                let mut both = vec![one.file(), two.file()];
                if turned {
                    both.reverse();
                }
                look(job, &w.looks, |_| both.clone());
            }
            said(&w, &reg, 0)
        };
        for turned in [false, true] {
            set(&one, 9);
            set(&two, 5);
            assert_eq!(next(turned as i64 * 2, turned), ["wakes at 12:20"]);
            set(&two, 10);
            assert_eq!(next(turned as i64 * 2 + 1, turned), ["wakes at 12:40"]);
        }
    }

    #[test]
    fn another_claude_that_runs_it_does_not_inherit_its_timers() {
        let (d, w, mut reg) = (Dir::new("restart"), Watch::default(), reg());
        d.wakeup(0, 20);
        pass(&w, &reg, &d, Instant::now());
        assert!(!said(&w, &reg, 1).is_empty());
        change(&mut reg, |c| c.claude_started_ms = Some(ms(1)));
        assert!(said(&w, &reg, 2).is_empty(), "before anyone looked");
        assert_eq!(pass(&w, &reg, &d, Instant::now()), 1);
        assert!(said(&w, &reg, 2).is_empty());
        // Nor is there one while it is not known which Claude runs it.
        change(&mut reg, |c| c.claude_started_ms = None);
        assert_eq!(pass(&w, &reg, &d, Instant::now()), 0);
        assert!(lock(&w.looks).is_empty());
    }

    #[test]
    fn only_an_idle_one_here_is_looked_at_and_what_cannot_be_read_says_nothing() {
        let (d, w) = (Dir::new("who"), Watch::default());
        d.wakeup(0, 20);
        let t = Instant::now();
        let looked = |f: &dyn Fn(&mut Conversation)| {
            let mut reg = reg();
            change(&mut reg, f);
            let w = Watch::default();
            (pass(&w, &reg, &d, t), said(&w, &reg, 0).len())
        };
        let status = |s: SessionStatus| {
            move |c: &mut Conversation| c.status.as_mut().unwrap().status = s.clone()
        };
        assert_eq!(looked(&|_| {}), (1, 1));
        assert_eq!(looked(&|c| c.pinned = true), (1, 1));
        assert_eq!(looked(&status(SessionStatus::Working)), (0, 0));
        assert_eq!(looked(&status(SessionStatus::PlanReview)), (0, 0));
        assert_eq!(looked(&|c| c.host = Some("mini".into())), (0, 0));
        assert_eq!(looked(&|c| c.asleep = Some(String::new())), (0, 0));
        assert_eq!(looked(&|c| c.placement = None), (0, 0));

        // No file, and then one: not tried every second.
        let gone = Dir::new("gone");
        let reg = reg();
        assert_eq!(pass(&w, &reg, &gone, t), 1);
        gone.wakeup(0, 20);
        assert_eq!(pass(&w, &reg, &gone, t + AGAIN), 0);
        assert!(said(&w, &reg, 0).is_empty());
        assert_eq!(pass(&w, &reg, &gone, Instant::now() + RETRY), 1);
        assert_eq!(said(&w, &reg, 0), ["wakes at 12:20"]);
    }

    #[test]
    fn what_is_on_is_told_in_claudes_words_the_next_wakeup_first() {
        let t = |kind, min| Timer {
            kind,
            until_ms: ms(min),
        };
        let every = |s: &str| Kind::Repeats(Some(s.into()));
        let told = |timers: &[Timer]| describe(timers, &noon());
        let all = [
            t(Kind::Watches("CI".into()), 9),
            t(Kind::Watches(String::new()), 9),
            t(every("Every hour at :23"), 999),
            t(every("27 2 * * *"), 999),
            t(Kind::Repeats(None), 999),
            t(Kind::Once, 24 * 60),
            t(Kind::Once, 220),
            t(Kind::Once, -2),
        ];
        assert_eq!(
            told(&all),
            [
                "wakes at 15:40",
                "wakes on Jan 1 at 12:00",
                "runs on a schedule",
                "runs 27 2 * * *",
                "runs every hour at :23",
                "Monitor on",
                "Monitor on: CI",
            ]
        );
        assert!(told(&[]).is_empty());
    }
}
