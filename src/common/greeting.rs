//! The daily greeting, as far as it is a matter of time and of record: when one is due, and
//! what is written down about it (`cache/greetings.json`). Opening one is `cli/greeting.rs`.
//!
//! - **A day is a local calendar day**, and nothing is made up for one that was missed: only
//!   today is ever asked about.
//! - **A try is written down before the start**, and its outcome after it. What is between the
//!   two is settled by whether its Claude is there, so a hive that ends in the middle neither
//!   loses a greeting nor opens a second one.
//! - **One lock** ([`lock`]) is held from the look at the file to the outcome. Without it nothing
//!   is started: two `hive web` at once must not open two.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Days, NaiveDate, NaiveTime, SecondsFormat, TimeZone, Utc};
use serde::{Deserialize, Serialize};

/// The pause after each failed try. One more than there are of them is the last of the day.
const PAUSES: [Duration; 2] = [Duration::from_secs(5 * 60), Duration::from_secs(15 * 60)];

/// How many tries are kept for each project: what the windows of earlier ones are found by.
const KEPT: usize = 60;

/// What the title of `day`'s conversation is. ISO, so that they sort.
pub fn title(day: NaiveDate) -> String {
    format!("Greeting {day}")
}

/// A conversation that was started, or was about to be.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

    /// The conversations opened before `today`'s, for their windows.
    pub fn earlier(&self, today: NaiveDate) -> impl Iterator<Item = &Try> {
        self.tries.iter().filter(move |t| t.opened && t.day < today)
    }

    pub fn begin(&mut self, day: NaiveDate, id: &str, now: DateTime<Utc>) {
        self.tries.push(Try {
            day,
            id: id.to_string(),
            at: now.to_rfc3339_opts(SecondsFormat::Secs, true),
            opened: false,
            failed: None,
        });
        let over = self.tries.len().saturating_sub(KEPT);
        self.tries.drain(..over);
    }

    pub fn settle(&mut self, id: &str, outcome: std::result::Result<(), String>) {
        if let Some(t) = self.tries.iter_mut().find(|t| t.id == id) {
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
    /// The last try failed, and the next one comes in so many minutes.
    Pause {
        minutes: i64,
        why: String,
    },
    GaveUp {
        tries: usize,
        why: String,
    },
}

/// Where the greeting of `now`'s day stands, for one that opens from `after` on.
pub fn standing<Tz: TimeZone>(record: &Record, after: NaiveTime, now: &DateTime<Tz>) -> Standing {
    let today = now.naive_local().date();
    if let Some(t) = record.opened(today) {
        return Standing::Opened(t.clone());
    }
    let tries: Vec<&Try> = record.of_day(today).collect();
    if tries.iter().any(|t| t.failed.is_none()) {
        return Standing::Unsettled;
    }
    // By the clock on the wall, so an hour that is skipped or comes twice makes no difference.
    if now.naive_local().time() < after {
        return Standing::Early;
    }
    let Some(last) = tries.last() else {
        return Standing::Due;
    };
    let why = last.failed.clone().unwrap_or_default();
    let Some(pause) = PAUSES.get(tries.len() - 1) else {
        return Standing::GaveUp {
            tries: tries.len(),
            why,
        };
    };
    // A time that can't be read, or that is ahead of a clock set back, holds nothing up.
    let ago = DateTime::parse_from_rfc3339(&last.at)
        .map(|at| now.clone().signed_duration_since(at).num_seconds())
        .unwrap_or(-1);
    let left = pause.as_secs() as i64 - ago;
    if ago >= 0 && left > 0 {
        return Standing::Pause {
            minutes: (left + 59) / 60,
            why,
        };
    }
    Standing::Due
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
        let pause = |minutes| Standing::Pause {
            minutes,
            why: "no claude".into(),
        };
        assert_eq!(stands(&first, "2027-01-02T05:00:00Z"), pause(5));
        assert_eq!(stands(&first, "2027-01-02T05:04:01Z"), pause(1));
        assert_eq!(stands(&first, "2027-01-02T05:05:00Z"), Standing::Due);
        let second = tried("2027-01-02", "2027-01-02T05:05:00Z", &[no(), no()]);
        assert_eq!(stands(&second, "2027-01-02T05:10:00Z"), pause(10));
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
        let more = text.replacen("{\"tries\"", "{\"new\":1,\"tries\"", 1);
        assert!(serde_json::from_str::<Greetings>(&more).is_ok());
        assert_eq!(title(day("2027-01-02")), "Greeting 2027-01-02");
    }
}
