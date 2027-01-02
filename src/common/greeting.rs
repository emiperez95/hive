//! The daily greeting, as far as it is a matter of time and of record: when one is due, and
//! what is written down about it (`cache/greetings.json`). Opening one is `cli/greeting.rs`.
//!
//! - **A day is a local calendar day**, and nothing is made up for one that was missed: only
//!   today is ever asked about.
//! - **A try is written down before the start**, and its outcome after it. What is between the
//!   two is settled by whether its Claude is there, so a hive that ends in the middle neither
//!   loses a greeting nor opens a second one.
//! - **Opened is not done.** How its first turn went is read off its transcript ([`judge`]), and
//!   the next look finds that again when an older hive saved the file and dropped it. Not how
//!   often it started over (`again`): that count then begins anew.
//! - **One lock** ([`lock`]) is held from the look at the file to the outcome. Without it nothing
//!   is started: two `hive web` at once must not open two.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Days, NaiveDate, NaiveTime, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The pause after each failed try. One more than there are of them is the last of the day.
const PAUSES: [Duration; 2] = [Duration::from_secs(5 * 60), Duration::from_secs(15 * 60)];
/// The same after a usage limit or a login that expired: soon changes nothing. Together as long
/// as the window of a usage limit.
const SLOW_PAUSES: [Duration; 2] = [
    Duration::from_secs(60 * 60),
    Duration::from_secs(4 * 60 * 60),
];
/// How many runs a day hive starts by itself, as [`standing`] has it. A person can add more.
pub const MOST: usize = PAUSES.len() + 1;
/// A Claude that is idle without an answer for this long has ended its turn, and is not about to
/// begin it.
const QUIET: Duration = Duration::from_secs(2 * 60);

/// How many tries are kept for each project: what the windows of earlier ones are found by.
const KEPT: usize = 60;

/// What the title of `day`'s conversation is. ISO, so that they sort.
pub fn title(day: NaiveDate) -> String {
    format!("Greeting {day}")
}

/// A conversation that was started, or was about to be.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Try {
    pub day: NaiveDate,
    /// The conversation's id, minted before the start.
    pub id: String,
    /// When (RFC3339, UTC).
    pub at: String,
    /// Its Claude was seen running.
    #[serde(default)]
    pub opened: bool,
    /// Why it did not start. With neither, nobody has settled it yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
    /// When hive had it start over, in the same conversation (RFC3339, UTC).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub again: Vec<String>,
    /// It gave an answer, or a person wrote in it: hive does nothing more for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub done: bool,
    /// Its last run ended without an answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broke: Option<Broke>,
}

/// A run that ended without an answer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Broke {
    #[serde(default)]
    pub why: String,
    /// What the pause before the next one counts from. Absent: the start of this one, as when the
    /// computer slept, which is over by the time anybody looks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// A usage limit, or a login that expired.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub slow: bool,
}

impl Try {
    /// When its last run began.
    pub fn began(&self) -> &str {
        self.again.last().unwrap_or(&self.at)
    }

    /// Write down what a look at it found. True: that is new.
    pub fn note(&mut self, run: &Run) -> bool {
        let (done, broke) = match run {
            Run::Works => (false, None),
            // What hive wrote down when it could not tell it says more.
            Run::Untold if self.broke.is_some() => return false,
            Run::Untold => {
                let why = "hive ended before it could tell it to start over".into();
                (
                    false,
                    Some(Broke {
                        why,
                        ..Broke::default()
                    }),
                )
            }
            Run::Done => (true, None),
            Run::Broke(b) => (false, Some(b.clone())),
        };
        let new = (self.done, &self.broke) != (done, &broke);
        (self.done, self.broke) = (done, broke);
        new
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Oldest first.
    #[serde(default)]
    pub tries: Vec<Try>,
    /// What a person was last told about a day without a greeting: the day, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub told: Option<String>,
}

/// `greetings.json`: a record for each project.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Greetings {
    #[serde(default)]
    pub projects: BTreeMap<String, Record>,
}

/// Held by whoever opens a greeting, or changes the file. Freed with its holder.
pub struct Lock(#[allow(dead_code)] std::fs::File);

const LOCK: &str = "greetings.lock";

/// The lock, or `None` when another hive still has it after `max`. An error: nobody can take it.
pub fn lock(max: Duration) -> Result<Option<Lock>> {
    use crate::common::persistence::{cache_dir, lock_cache_file};
    if let Some(lock) = lock_cache_file(LOCK, max) {
        return Ok(Some(Lock(lock)));
    }
    // Held, or can it not even be opened?
    let path = cache_dir()
        .map(|d| d.join(LOCK))
        .ok_or_else(|| anyhow!("Cannot determine cache directory"))?;
    std::fs::File::open(&path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    Ok(None)
}

impl Greetings {
    fn file() -> Option<std::path::PathBuf> {
        crate::common::persistence::cache_dir().map(|d| d.join("greetings.json"))
    }

    /// Strict, also to show: a file that can't be read must not look like a day without one.
    pub fn load() -> Result<Self> {
        crate::common::persistence::read_json_to_change(Self::file())
    }

    /// The lock is asked for, so that nobody saves without it.
    pub fn save(&self, _held: &Lock) -> Result<()> {
        let path = Self::file().ok_or_else(|| anyhow!("Cannot determine cache directory"))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// To look at. Nothing on record is an empty one.
    pub fn of(&self, project: &str) -> Record {
        self.projects.get(project).cloned().unwrap_or_default()
    }

    /// To change.
    pub fn of_mut(&mut self, project: &str) -> &mut Record {
        self.projects.entry(project.to_string()).or_default()
    }
}

impl Record {
    /// The tries that count for `today`. Also tomorrow's: who flies west has had that day's
    /// greeting already. Not one from further ahead, which a wrong clock left behind.
    pub fn of_day(&self, today: NaiveDate) -> impl Iterator<Item = &Try> {
        let tomorrow = today.checked_add_days(Days::new(1));
        self.tries
            .iter()
            .filter(move |t| t.day == today || Some(t.day) == tomorrow)
    }

    /// The greeting that counts for `today`, when there is one.
    pub fn opened(&self, today: NaiveDate) -> Option<&Try> {
        self.of_day(today).filter(|t| t.opened).last()
    }

    /// The greeting of `today` whose last run ended without an answer.
    pub fn broken(&self, today: NaiveDate) -> Option<&Try> {
        self.opened(today).filter(|t| !t.done && t.broke.is_some())
    }

    pub fn find_mut(&mut self, id: &str) -> Option<&mut Try> {
        self.tries.iter_mut().find(|t| t.id == id)
    }

    /// How many runs `today` had, also those that did not start.
    pub fn runs(&self, today: NaiveDate) -> usize {
        self.of_day(today).map(|t| 1 + t.again.len()).sum()
    }

    /// The conversations opened before `today`'s, for their windows.
    pub fn earlier(&self, today: NaiveDate) -> impl Iterator<Item = &Try> {
        self.tries.iter().filter(move |t| t.opened && t.day < today)
    }

    pub fn begin(&mut self, day: NaiveDate, id: &str, now: DateTime<Utc>) {
        self.tries.push(Try {
            day,
            id: id.to_string(),
            at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
            ..Try::default()
        });
        let over = self.tries.len().saturating_sub(KEPT);
        self.tries.drain(..over);
    }

    pub fn settle(&mut self, id: &str, outcome: std::result::Result<(), String>) {
        if let Some(t) = self.find_mut(id) {
            t.opened = outcome.is_ok();
            t.failed = outcome.err();
        }
    }

    /// Settle today's tries by whether their Claude is `there`: one that nobody settled, as its
    /// hive ended first, and one that was given up and started after all. True: one changed.
    pub fn look_again(&mut self, today: NaiveDate, there: impl Fn(&Try) -> bool) -> bool {
        let open: Vec<Try> = self.of_day(today).filter(|t| !t.opened).cloned().collect();
        let mut changed = false;
        for t in open {
            let outcome = match there(&t) {
                true => Ok(()),
                false if t.failed.is_some() => continue,
                false => Err("hive ended while it was starting".to_string()),
            };
            self.settle(&t.id, outcome);
            changed = true;
        }
        changed
    }
}

/// Where today's greeting stands.
#[derive(Debug, Clone, PartialEq)]
pub enum Standing {
    /// Before the hour: nothing opens, whatever the day before was like.
    Early,
    Due,
    Opened(Try),
    /// A try that is not settled: it is starting, or its hive ended.
    Unsettled,
    /// The last try failed, and the next one comes in so many minutes, `at` that time.
    Pause {
        minutes: i64,
        at: NaiveTime,
        why: String,
        /// Nothing that passes soon: a usage limit, or a login that expired.
        slow: bool,
    },
    GaveUp {
        tries: usize,
        why: String,
    },
}

/// Where the greeting of `now`'s day stands, for one that opens from `after` on.
pub fn standing<Tz: TimeZone>(record: &Record, after: NaiveTime, now: &DateTime<Tz>) -> Standing {
    let today = now.naive_local().date();
    let broken = record.broken(today);
    if let (Some(t), None) = (record.opened(today), broken) {
        return Standing::Opened(t.clone());
    }
    let unsettled = |t: &Try| !t.opened && t.failed.is_none();
    if record.of_day(today).any(unsettled) {
        return Standing::Unsettled;
    }
    // By the clock on the wall, so an hour that is skipped or comes twice makes no difference.
    if now.naive_local().time() < after {
        return Standing::Early;
    }
    let Some(last) = record.of_day(today).last() else {
        return Standing::Due;
    };
    let broke = last.broke.clone().unwrap_or_default();
    let why = last.failed.clone().unwrap_or(broke.why);
    let pauses = if broke.slow { SLOW_PAUSES } else { PAUSES };
    let tries = record.runs(today);
    let Some(pause) = pauses.get(tries - 1) else {
        return Standing::GaveUp { tries, why };
    };
    // A time that can't be read, or that is ahead of a clock set back, holds nothing up.
    let since = broke.at.as_deref().unwrap_or(last.began());
    let Ok(since) = DateTime::parse_from_rfc3339(since) else {
        return Standing::Due;
    };
    let ago = now.clone().signed_duration_since(since).num_seconds();
    let left = pause.as_secs() as i64 - ago;
    if ago >= 0 && left > 0 {
        return Standing::Pause {
            minutes: (left + 59) / 60,
            at: (since.with_timezone(&now.timezone()) + *pause)
                .naive_local()
                .time(),
            why,
            slow: broke.slow,
        };
    }
    Standing::Due
}

// ── How a run went ──────────────────────────────────────────────────────────

/// How the last run of a greeting stands.
#[derive(Debug, Clone, PartialEq)]
pub enum Run {
    /// It is at work, or that can't be told.
    Works,
    /// It gave an answer, or a person wrote in it.
    Done,
    Broke(Broke),
    /// It was to start over, and nothing of that is in its transcript: the error at its end is
    /// that of the run before.
    Untold,
}

/// What its Claude does now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Live {
    Gone,
    Idle,
    /// Also one that waits for a person, or for work in the background.
    Works,
    Unknown,
}

/// The last thing in a transcript that says how the turn went.
enum Last {
    /// Something in the middle of a turn, or nothing.
    Open,
    Answer,
    Error(Broke),
    /// An error of the run before the last one.
    Before,
    /// A person pressed Esc, or its window was closed while it worked.
    Stopped,
}

/// How a greeting went, by the lines of its transcript from the first one on, what its Claude
/// does, and how long ago the transcript changed. `began`: when its last run did, by the record.
/// hive's own messages all start with `[hive`.
pub fn judge(
    lines: impl Iterator<Item = Value>,
    live: Live,
    unchanged: Duration,
    began: &str,
) -> Run {
    let time = |t: &str| DateTime::parse_from_rfc3339(t).ok();
    let began = time(began);
    let before = |v: &Value| v["timestamp"].as_str().and_then(time) < began;
    let mut last = Last::Open;
    let mut answered = false;
    // A slash command may start a turn (`/brief`) or not (`/login`).
    let mut commanded = false;
    for v in lines {
        if v["isSidechain"] == true || v["isMeta"] == true || v["isCompactSummary"] == true {
            continue;
        }
        let asked = match v["type"].as_str() {
            Some("assistant") => {
                // What Claude puts in by itself when a broken turn is loaded again.
                let error = v["isApiErrorMessage"] == true;
                if v["message"]["model"] == "<synthetic>" && !error {
                    continue;
                }
                if commanded && !error {
                    return Run::Done;
                }
                last = match text_of(&v["message"]["content"]) {
                    _ if error && before(&v) => Last::Before,
                    Some(said) if error => Last::Error(error_of(&v, &said)),
                    None if error => Last::Error(error_of(&v, "an error")),
                    Some(_) if v["message"]["stop_reason"] != "tool_use" => Last::Answer,
                    _ => Last::Open,
                };
                answered |= matches!(last, Last::Answer);
                continue;
            }
            Some("user") => {
                let content = &v["message"]["content"];
                let parts = content.as_array().map(Vec::as_slice).unwrap_or_default();
                if parts.iter().any(|b| b["type"] == "tool_result") {
                    last = Last::Open;
                    continue;
                }
                text_of(content).unwrap_or_default()
            }
            // Typed while a turn ran.
            Some("attachment") if v["attachment"]["type"] == "queued_command" => {
                if v["attachment"]["commandMode"] == "task-notification" {
                    continue;
                }
                text_of(&v["attachment"]["prompt"]).unwrap_or_default()
            }
            _ => continue,
        };
        let asked = asked.trim_start();
        let by = v["origin"]["kind"].as_str().unwrap_or("human");
        if asked.starts_with("<command-") {
            commanded = true;
        } else if asked.starts_with("<local-command-") {
            // What a command said.
        } else if asked.starts_with("[Request interrupted") {
            last = Last::Stopped;
        } else if by != "human" || asked.starts_with("<task-notification>") {
            // Something in the background ended, and Claude goes on. An error from here on counts:
            // what it said before may have been that it waits for this.
            last = Last::Open;
        } else if !asked.starts_with("[hive") || matches!(last, Last::Answer) {
            return Run::Done;
        } else {
            (last, commanded) = (Last::Open, false);
        }
    }
    let broke = |why: &str| {
        Run::Broke(Broke {
            why: why.into(),
            ..Broke::default()
        })
    };
    match (last, live) {
        (_, Live::Works) => Run::Works,
        (Last::Answer, _) => Run::Done,
        (Last::Error(b), _) => Run::Broke(b),
        (Last::Before, _) => Run::Untold,
        (Last::Open, Live::Gone | Live::Idle) if answered => Run::Done,
        (Last::Stopped, live) if live != Live::Gone => Run::Done,
        (Last::Open | Last::Stopped, Live::Gone) => broke("its Claude ended without an answer"),
        (Last::Open, Live::Idle) if unchanged >= QUIET => broke("its turn ended without an answer"),
        (Last::Open | Last::Stopped, _) => Run::Works,
    }
}

/// The text of a message, when there is any.
fn text_of(content: &Value) -> Option<String> {
    let text = match content.as_array() {
        Some(parts) => {
            let texts = parts.iter().filter_map(|b| b["text"].as_str());
            texts.collect::<Vec<_>>().join(" ")
        }
        None => content.as_str()?.to_string(),
    };
    Some(text).filter(|t| !t.trim().is_empty())
}

fn error_of(v: &Value, said: &str) -> Broke {
    let words: Vec<&str> = said.split_whitespace().collect();
    let slept = v["apiError"] == "computer_slept" || said.contains("computer went to sleep");
    let at = v["timestamp"].as_str().filter(|_| !slept);
    Broke {
        why: words.join(" ").chars().take(200).collect(),
        at: at.map(str::to_string),
        slow: matches!(
            v["error"].as_str(),
            Some("rate_limit" | "authentication_failed" | "billing_error")
        ),
    }
}

/// Why nothing is opened by itself yet, when this machine was restarted and its windows are not
/// back: `open-windows.json` is then the list of what to reopen, and a Claude started on its own
/// would replace it. `open`: some conversation has a window here. `listed`: how many are in that
/// list.
pub fn held_after_reboot(open: bool, listed: Result<usize>) -> Option<String> {
    if open {
        return None;
    }
    match listed {
        Ok(0) => None,
        Ok(n) => Some(format!(
            "no conversation is open here, and {n} can be reopened (`R` in hive): it waits until \
             one is open, or that list would be lost"
        )),
        Err(e) => Some(format!("what was open before can't be read: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t: &str) -> DateTime<chrono::FixedOffset> {
        DateTime::parse_from_rfc3339(t).unwrap()
    }

    fn day(d: &str) -> NaiveDate {
        d.parse().unwrap()
    }

    fn five() -> NaiveTime {
        "05:00:00".parse().unwrap()
    }

    fn stands(r: &Record, now: &str) -> Standing {
        standing(r, five(), &at(now))
    }

    /// A try of `d` for each outcome, all at `when`.
    fn tried(d: &str, when: &str, outcomes: &[Option<Result<(), &str>>]) -> Record {
        let mut r = Record::default();
        for (i, o) in outcomes.iter().enumerate() {
            let id = format!("{d}-{i}");
            r.begin(day(d), &id, at(when).to_utc());
            if let Some(o) = o {
                let o = o.as_ref().map(|_| ()).map_err(|e| e.to_string());
                r.settle(&id, o);
            }
        }
        r
    }

    fn opened(d: &str) -> Record {
        tried(d, &format!("{d}T05:00:10Z"), &[Some(Ok(()))])
    }

    #[test]
    fn it_is_due_from_five_on_and_before_that_it_is_still_yesterday() {
        let none = Record::default();
        assert_eq!(stands(&none, "2027-01-02T04:59:59-03:00"), Standing::Early);
        assert_eq!(stands(&none, "2027-01-02T05:00:00-03:00"), Standing::Due);
        // Hours late is fine, until the day is over.
        assert_eq!(stands(&none, "2027-01-02T23:59:59-03:00"), Standing::Due);
        assert_eq!(stands(&none, "2027-01-03T00:00:00-03:00"), Standing::Early);
        // By the local clock: this is 08:30 in UTC.
        assert_eq!(stands(&none, "2027-01-02T04:30:00-04:00"), Standing::Early);
    }

    #[test]
    fn it_opens_once_a_day_and_a_missed_week_is_not_made_up() {
        let mut r = opened("2027-01-02");
        let had = |r: &Record, now: &str| matches!(stands(r, now), Standing::Opened(_));
        assert!(had(&r, "2027-01-02T05:01:00Z"));
        assert!(had(&r, "2027-01-02T23:59:00Z"));
        assert_eq!(stands(&r, "2027-01-03T00:01:00Z"), Standing::Early);
        assert_eq!(stands(&r, "2027-01-03T05:00:00Z"), Standing::Due);
        // A week later: one is due, and once it is there none of the days between is.
        assert_eq!(stands(&r, "2027-01-10T11:00:00Z"), Standing::Due);
        r.begin(
            day("2027-01-10"),
            "new",
            at("2027-01-10T11:00:00Z").to_utc(),
        );
        r.settle("new", Ok(()));
        assert!(had(&r, "2027-01-10T11:01:00Z"));
        // One that was opened by hand before five is the day's.
        let early = tried("2027-01-02", "2027-01-02T01:00:00Z", &[Some(Ok(()))]);
        assert!(had(&early, "2027-01-02T01:05:00Z") && had(&early, "2027-01-02T05:00:00Z"));
    }

    #[test]
    fn an_hour_that_is_skipped_or_comes_twice_opens_one() {
        let half_past_two: NaiveTime = "02:30:00".parse().unwrap();
        let at_night = |r: &Record, now: &str| standing(r, half_past_two, &at(now));
        let none = Record::default();
        // 01:59 is followed by 03:00: 02:30 never comes, and is over.
        assert_eq!(
            at_night(&none, "2027-03-28T01:59:00+01:00"),
            Standing::Early
        );
        assert_eq!(at_night(&none, "2027-03-28T03:00:00+02:00"), Standing::Due);
        // 02:59 is followed by 02:00.
        let r = tried("2027-10-31", "2027-10-31T00:30:00Z", &[Some(Ok(()))]);
        for now in ["2027-10-31T02:31:00+02:00", "2027-10-31T02:31:00+01:00"] {
            assert!(matches!(at_night(&r, now), Standing::Opened(_)), "{now}");
        }
    }

    #[test]
    fn a_journey_west_opens_no_second_one_and_a_wrong_clock_stops_nothing() {
        let r = opened("2027-01-02");
        // Over the date line: it is the 1st again.
        assert!(matches!(
            stands(&r, "2027-01-01T12:00:00-10:00"),
            Standing::Opened(_)
        ));
        // The clock once said 2030.
        assert_eq!(
            stands(&opened("2030-05-01"), "2027-01-02T06:00:00Z"),
            Standing::Due
        );
    }

    #[test]
    fn a_failed_start_is_tried_again_after_a_pause_and_then_no_more_that_day() {
        let no = || Some(Err("no claude"));
        let first = tried("2027-01-02", "2027-01-02T05:00:00Z", &[no()]);
        let pause = |minutes, at: &str| Standing::Pause {
            minutes,
            at: at.parse().unwrap(),
            why: "no claude".into(),
            slow: false,
        };
        assert_eq!(stands(&first, "2027-01-02T05:00:00Z"), pause(5, "05:05:00"));
        assert_eq!(stands(&first, "2027-01-02T05:04:01Z"), pause(1, "05:05:00"));
        assert_eq!(stands(&first, "2027-01-02T05:05:00Z"), Standing::Due);
        let second = tried("2027-01-02", "2027-01-02T05:05:00Z", &[no(), no()]);
        assert_eq!(
            stands(&second, "2027-01-02T05:10:00Z"),
            pause(10, "05:20:00")
        );
        assert_eq!(stands(&second, "2027-01-02T05:20:00Z"), Standing::Due);
        let third = tried("2027-01-02", "2027-01-02T05:20:00Z", &[no(), no(), no()]);
        let over = Standing::GaveUp {
            tries: 3,
            why: "no claude".into(),
        };
        assert_eq!(stands(&third, "2027-01-02T05:21:00Z"), over);
        assert_eq!(stands(&third, "2027-01-02T23:59:00Z"), over);
        // The next day is a new one.
        assert_eq!(stands(&third, "2027-01-03T05:00:00Z"), Standing::Due);
        // The clock was set back meanwhile.
        assert_eq!(stands(&second, "2027-01-02T05:01:00Z"), Standing::Due);
    }

    /// [`opened`], and its run ended without an answer.
    fn broken(d: &str, broke: Broke) -> Record {
        let mut r = opened(d);
        assert!(r.tries[0].note(&Run::Broke(broke)));
        r
    }

    #[test]
    fn a_run_without_an_answer_is_due_again_and_counts_with_the_starts() {
        let slept = Broke {
            why: "slept".into(),
            ..Broke::default()
        };
        let mut r = broken("2027-01-02", slept.clone());
        // The pause counts from its start, which is long ago once the Mac is awake.
        let pause = |s: Standing| matches!(s, Standing::Pause { slow: false, .. });
        assert!(pause(stands(&r, "2027-01-02T05:03:00Z")));
        assert_eq!(stands(&r, "2027-01-02T07:56:00Z"), Standing::Due);
        // At work again, in the same conversation.
        r.tries[0].again.push("2027-01-02T07:56:00Z".into());
        r.tries[0].note(&Run::Works);
        let had = |r: &Record, now: &str| matches!(stands(r, now), Standing::Opened(_));
        assert!(had(&r, "2027-01-02T07:57:00Z"));
        r.tries[0].note(&Run::Broke(slept.clone()));
        assert!(pause(stands(&r, "2027-01-02T08:10:00Z")));
        assert_eq!(stands(&r, "2027-01-02T08:11:00Z"), Standing::Due);
        // The third one is a conversation of its own, and the last.
        let d = day("2027-01-02");
        r.begin(d, "new", at("2027-01-02T08:11:00Z").to_utc());
        r.settle("new", Ok(()));
        assert!(had(&r, "2027-01-02T08:12:00Z"));
        r.tries[1].note(&Run::Broke(slept.clone()));
        let over = Standing::GaveUp {
            tries: MOST,
            why: "slept".into(),
        };
        assert_eq!(stands(&r, "2027-01-02T23:00:00Z"), over);
        // Midnight: nothing is made up, and the next day has its three.
        assert_eq!(stands(&r, "2027-01-03T00:01:00Z"), Standing::Early);
        assert_eq!(stands(&r, "2027-01-03T05:00:00Z"), Standing::Due);
        assert!(r.broken(day("2027-01-03")).is_none() && r.broken(d).is_some());
        // An answer ends it, whatever came before.
        r.tries[1].note(&Run::Done);
        assert!(had(&r, "2027-01-02T23:00:00Z"));
    }

    #[test]
    fn the_pause_counts_from_the_error_and_a_limit_has_a_long_one() {
        let late = |slow| {
            let b = Broke {
                why: "no".into(),
                at: Some("2027-01-02T05:30:00Z".into()),
                slow,
            };
            broken("2027-01-02", b)
        };
        assert_eq!(
            stands(&late(false), "2027-01-02T05:31:00Z"),
            Standing::Pause {
                minutes: 4,
                at: "05:35:00".parse().unwrap(),
                why: "no".into(),
                slow: false,
            }
        );
        let Standing::Pause { minutes, slow, .. } = stands(&late(true), "2027-01-02T05:40:00Z")
        else {
            panic!("no pause");
        };
        assert!(minutes == 50 && slow);
        assert_eq!(stands(&late(true), "2027-01-02T06:30:00Z"), Standing::Due);
    }

    #[test]
    fn a_run_is_judged_by_its_transcript_and_its_claude() {
        use serde_json::json;
        let user = |t: &str| json!({"type": "user", "message": {"content": t}});
        let hive = || user("[hive greeting] Today is");
        let parts = |kind: &str, stop: &str| json!({"type": "assistant", "message": {"stop_reason": stop, "content": [{"type": kind, "text": "Hi"}]}});
        let answer = || parts("text", "end_turn");
        let tool = || json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}});
        let result = || json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": "x"}]}});
        let error = |kind: &str, api: &str, said: &str| {
            json!({"type": "assistant", "timestamp": "2027-01-02T08:19:33Z", "error": kind,
            "apiError": api, "isApiErrorMessage": true, "message": {"model": "<synthetic>",
            "stop_reason": "stop_sequence", "content": [{"type": "text", "text": said}]}})
        };
        let slept = || error("server_error", "computer_slept", "API Error: Your computer");
        let long = Duration::from_secs(600);
        let run = |lines: &[Value], live| judge(lines.iter().cloned(), live, long, "");
        let why = |r: Run| match r {
            Run::Broke(b) => b.why,
            other => format!("{other:?}"),
        };

        assert_eq!(run(&[hive(), answer()], Live::Idle), Run::Done);
        // Closed after its answer, and while its last words are written.
        assert_eq!(run(&[hive(), answer()], Live::Gone), Run::Done);
        assert_eq!(run(&[hive(), answer()], Live::Works), Run::Works);
        // Words before a tool call are no answer.
        let words = [hive(), parts("text", "tool_use")];
        assert_eq!(
            why(run(&words, Live::Gone)),
            "its Claude ended without an answer"
        );
        for open in [&[][..], &[hive()], &[hive(), tool(), result()]] {
            assert!(why(run(open, Live::Gone)).contains("without an answer"));
            assert!(why(run(open, Live::Idle)).contains("its turn ended"));
            assert_eq!(run(open, Live::Unknown), Run::Works);
            // It may be about to begin.
            let just_now = judge(open.iter().cloned(), Live::Idle, Duration::ZERO, "");
            assert_eq!(just_now, Run::Works);
        }
        // As on 2 January 2027: an `end_turn` that only holds thoughts, then the error.
        let thoughts = json!({"type": "assistant", "message": {"stop_reason": "end_turn",
            "content": [{"type": "thinking", "thinking": "hm"}]}});
        let Run::Broke(b) = run(&[hive(), tool(), result(), thoughts, slept()], Live::Idle) else {
            panic!("not broken");
        };
        assert_eq!((b.at, b.slow), (None, false));
        // Half an answer and an error is none, and what Claude adds on a wake changes nothing.
        let half = [hive(), answer(), slept()];
        let none = json!({"type": "assistant", "message": {"model": "<synthetic>",
            "content": [{"type": "text", "text": "No response requested."}]}});
        for more in [&half[..], &[hive(), slept(), none]] {
            assert!(why(run(more, Live::Gone)).contains("Your computer"));
        }
        let Run::Broke(b) = run(
            &[hive(), error("rate_limit", "", "You've hit\nyour limit")],
            Live::Idle,
        ) else {
            panic!("not broken");
        };
        assert!(b.slow && b.at.is_some() && b.why == "You've hit your limit");
        let login_over = [hive(), error("authentication_failed", "", "Login expired")];
        assert!(matches!(run(&login_over, Live::Idle), Run::Broke(b) if b.slow));
        // An error from before the run that is asked about says nothing of that one.
        let since = |began: &str| {
            let lines = [hive(), slept()];
            judge(lines.into_iter(), Live::Idle, long, began)
        };
        assert!(why(since("2027-01-02T08:08:52Z")).contains("Your computer"));
        assert_eq!(since("2027-01-02T10:56:00Z"), Run::Untold);
        let mut t = Try::default();
        assert!(t.note(&Run::Untold) && t.broke.is_some() && !t.note(&Run::Untold));
        // Started over by hive.
        assert_eq!(run(&[hive(), slept(), hive()], Live::Works), Run::Works);
        assert_eq!(
            run(&[hive(), slept(), hive(), answer()], Live::Idle),
            Run::Done
        );
        assert!(why(run(&[hive(), slept(), hive(), slept()], Live::Idle)).contains("API Error"));

        // Once it answered or a person wrote, an error changes nothing any more.
        let mut queued = json!({"type": "attachment", "attachment": {"type": "queued_command",
            "commandMode": "prompt", "prompt": "and the weather?"}});
        for person in [user("go on"), queued.clone()] {
            assert_eq!(
                run(&[hive(), slept(), person, slept()], Live::Gone),
                Run::Done
            );
        }
        assert_eq!(
            run(&[hive(), answer(), hive(), slept()], Live::Idle),
            Run::Done
        );
        // Not a person: the notice of background work, and a message from hive.
        queued["attachment"]["commandMode"] = json!("task-notification");
        let mut notice = user("anything");
        notice["origin"] = json!({"kind": "task-notification"});
        let msg = user("[hive msg] from hive (no reply needed)");
        for other in [queued, notice, msg] {
            assert!(why(run(&[hive(), slept(), other, slept()], Live::Idle)).contains("API"));
        }
        // It answered, and was closed when something in the background had just ended.
        let mut notice = user("x");
        notice["origin"] = json!({"kind": "task-notification"});
        assert_eq!(run(&[hive(), answer(), notice], Live::Gone), Run::Done);
        // A login or an exit is no message; a command that Claude answers is one.
        let login = user("<command-name>/login</command-name>");
        let said = user("<local-command-stdout>Login successful</local-command-stdout>");
        assert!(why(run(&[hive(), slept(), login.clone(), said], Live::Idle)).contains("API"));
        assert_eq!(
            run(&[hive(), slept(), login, answer(), slept()], Live::Idle),
            Run::Done
        );
        // Stopped by a person who is still there, and by a window that closed.
        let esc = user("[Request interrupted by user]");
        assert_eq!(run(&[hive(), esc.clone()], Live::Idle), Run::Done);
        assert!(why(run(&[hive(), esc], Live::Gone)).contains("without an answer"));
    }

    #[test]
    fn a_start_that_nobody_settled_is_settled_by_its_claude() {
        let today = day("2027-01-02");
        let begun = tried("2027-01-02", "2027-01-02T05:00:00Z", &[None]);
        assert_eq!(stands(&begun, "2027-01-02T09:00:00Z"), Standing::Unsettled);
        let mut there = begun.clone();
        assert!(there.look_again(today, |t| t.id == "2027-01-02-0"));
        assert!(there.opened(today).is_some());
        let mut gone = begun;
        assert!(gone.look_again(today, |_| false));
        assert_eq!(stands(&gone, "2027-01-02T09:00:00Z"), Standing::Due);
        // Once settled, a look changes nothing, unless its Claude came up after all.
        assert!(!gone.look_again(today, |_| false));
        assert!(gone.look_again(today, |_| true));
        assert!(gone.opened(today).is_some_and(|t| t.failed.is_none()));
    }

    #[test]
    fn earlier_ones_are_those_that_opened_before_today() {
        let mut r = tried(
            "2027-01-01",
            "2027-01-01T05:00:00Z",
            &[Some(Err("x")), Some(Ok(()))],
        );
        r.begin(
            day("2027-01-02"),
            "now",
            at("2027-01-02T05:00:00Z").to_utc(),
        );
        r.settle("now", Ok(()));
        let ids: Vec<&str> = r.earlier(day("2027-01-02")).map(|t| &*t.id).collect();
        assert_eq!(ids, ["2027-01-01-1"]);
        for i in 0..KEPT {
            r.begin(day("2027-01-02"), &i.to_string(), Utc::now());
        }
        assert_eq!((r.tries.len(), &*r.tries[0].id), (KEPT, "0"));
    }

    #[test]
    fn after_a_reboot_it_waits_until_something_is_open() {
        assert!(held_after_reboot(false, Ok(3)).unwrap().contains("`R`"));
        assert_eq!(held_after_reboot(true, Ok(3)), None);
        assert_eq!(held_after_reboot(false, Ok(0)), None, "nothing to lose");
        assert!(held_after_reboot(false, Err(anyhow!("line 3")))
            .unwrap()
            .contains("line 3"));
    }

    #[test]
    fn the_file_is_read_back_and_one_of_a_later_build_too() {
        let mut g = Greetings::default();
        *g.of_mut("secretary") = opened("2027-01-02");
        let text = serde_json::to_string(&g).unwrap();
        let back: Greetings = serde_json::from_str(&text).unwrap();
        assert_eq!(back.projects, g.projects);
        // As an older hive wrote it, and as this one does.
        assert!(!text.contains("done") && !text.contains("again") && !text.contains("broke"));
        let b = broken("2027-01-02", Broke::default());
        let text = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<Record>(&text).unwrap(), b);
        assert!(text.contains("\"opened\":true"), "its Claude did run");
        let text = serde_json::to_string(&g).unwrap();
        let more = text.replacen("{\"tries\"", "{\"new\":1,\"tries\"", 1);
        assert!(serde_json::from_str::<Greetings>(&more).is_ok());
        assert_eq!(title(day("2027-01-02")), "Greeting 2027-01-02");
    }
}
