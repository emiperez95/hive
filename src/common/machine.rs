//! Machine power-state (sleep/wake), read from the OS on demand — no daemon.
//!
//! macOS records every sleep/wake transition in `pmset -g log`. Reading it lets the usage
//! numbers subtract time the machine was actually asleep from focus intervals, which is far
//! more accurate than the blunt interval cap alone (it catches the closed-lid overnight case
//! precisely). macOS-only; a no-op stub elsewhere (hive's launch scope is mac).
//!
//! Rendering that log takes about three seconds, so there are two ways to ask.
//! [`read_sleep_log`] waits for it: right for one `hive stats`. [`known_sleep_log`] never
//! waits: it returns the last reading and starts the next one in the background. A reading
//! therefore says how far it reaches ([`SleepLog::known_until`]). Time past that point may
//! hold a sleep nobody has subtracted yet, so a caller counts up to there and no further.

use chrono::{DateTime, Utc};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

/// One reading of the OS power log.
#[derive(Debug, Clone, PartialEq)]
pub struct SleepLog {
    /// Asleep spans, oldest first and not overlapping.
    pub spans: Vec<(DateTime<Utc>, DateTime<Utc>)>,
    /// Every sleep before this moment that the OS log still holds (it keeps about a week) is
    /// in `spans`; a later one may be missing. After a failed [`read_sleep_log`] `spans` is
    /// empty and this is when it was asked: only the interval cap applies then.
    pub known_until: DateTime<Utc>,
}

impl SleepLog {
    fn without_sleep(known_until: DateTime<Utc>) -> Self {
        Self {
            spans: Vec::new(),
            known_until,
        }
    }
}

/// Read the power log now, however long it takes. If that fails, no sleep is known and the
/// caller degrades to its interval cap.
pub fn read_sleep_log() -> SleepLog {
    let asked_at = Utc::now();
    query_os().unwrap_or_else(|| SleepLog::without_sleep(asked_at))
}

/// The last reading of the power log, without ever waiting for one. `None` until the first
/// has finished: the answer is then "not known yet", not "never slept".
///
/// An old reading is still returned, and starts the next one: see [`REFRESH_AFTER`].
pub fn known_sleep_log() -> Option<Arc<SleepLog>> {
    static KNOWN: Background<SleepLog> = Background::new();
    KNOWN.get(REFRESH_AFTER, query_os)
}

/// How long after one reading started a request may start the next. Each costs about three
/// seconds of CPU, so this is what keeps a frequent scrape from running it nonstop, also
/// while `pmset` fails.
const REFRESH_AFTER: Duration = Duration::from_secs(300);

#[cfg(target_os = "macos")]
fn query_os() -> Option<SleepLog> {
    let asked_at = Utc::now();
    let failed = match std::process::Command::new("pmset")
        .args(["-g", "log"])
        .output()
    {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            return Some(parse_sleep_log(&text, asked_at));
        }
        Ok(out) => out.status.to_string(),
        Err(e) => e.to_string(),
    };
    eprintln!("warn: could not read machine sleep from `pmset -g log`: {failed}");
    None
}

#[cfg(not(target_os = "macos"))]
fn query_os() -> Option<SleepLog> {
    Some(SleepLog::without_sleep(Utc::now()))
}

/// A value that is slow to read: [`get`](Self::get) returns the last one at once and has a
/// thread read the next. One read at a time, and a failed one keeps the last value.
struct Background<T>(Mutex<BackgroundState<T>>);

struct BackgroundState<T> {
    last: Option<Arc<T>>,
    /// When the last read started, whatever became of it. Wall time: `Instant` stands still
    /// while a Mac sleeps, and a reading from before the sleep would pass for a new one.
    started: Option<SystemTime>,
    reading: bool,
}

impl<T: Send + Sync + 'static> Background<T> {
    const fn new() -> Self {
        Self(Mutex::new(BackgroundState {
            last: None,
            started: None,
            reading: false,
        }))
    }

    fn get(
        &'static self,
        refresh_after: Duration,
        read: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Option<Arc<T>> {
        let mut state = self.lock();
        // A start in the future (the clock was set back) has no age, and counts as old.
        let recent = state
            .started
            .is_some_and(|at| at.elapsed().is_ok_and(|age| age < refresh_after));
        if !recent && !state.reading {
            state.started = Some(SystemTime::now());
            let spawned = std::thread::Builder::new().spawn(move || {
                // Cleared on a panic too, or there would never be another read.
                let _reading = Reading(self);
                if let Some(value) = read() {
                    self.lock().last = Some(Arc::new(value));
                }
            });
            state.reading = spawned.is_ok();
        }
        state.last.clone()
    }

    fn lock(&self) -> MutexGuard<'_, BackgroundState<T>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Held by the thread that reads.
struct Reading<T: Send + Sync + 'static>(&'static Background<T>);

impl<T: Send + Sync + 'static> Drop for Reading<T> {
    fn drop(&mut self) {
        self.0.lock().reading = false;
    }
}

/// Parse `pmset -g log` text, asked for at `asked_at`, into asleep spans. State machine: a
/// `Sleep` domain line begins an asleep span; the next `Wake`/`DarkWake` ends it (background
/// maintenance darkwakes are only seconds long, so their tiny awake gaps are negligible). So
/// does `Start`, which powerd logs at boot: a machine that lost power asleep logs no wake.
/// Exact domain match (splitting on the tab after the fixed-width timestamp) so lookalikes
/// like `Wake Requests` / `WakeTime` are ignored.
///
/// A last `Sleep` with no wake yet has no end to subtract, so the reading reaches only to
/// where that sleep began: its wake may simply not be written yet.
#[cfg(any(target_os = "macos", test))]
fn parse_sleep_log(text: &str, asked_at: DateTime<Utc>) -> SleepLog {
    let mut spans = Vec::new();
    let mut asleep_since: Option<DateTime<Utc>> = None;
    for line in text.lines() {
        let Some((ts, domain)) = parse_line(line) else {
            continue;
        };
        match domain {
            "Sleep" => {
                if asleep_since.is_none() {
                    asleep_since = Some(ts);
                }
            }
            "Wake" | "DarkWake" | "Start" => {
                if let Some(start) = asleep_since.take() {
                    if ts > start {
                        spans.push((start, ts));
                    }
                }
            }
            _ => {}
        }
    }
    // Already in order and apart, unless the clock was set back in the middle of the log.
    spans.sort_unstable();
    spans.dedup_by(|next, kept| {
        let overlap = next.0 <= kept.1;
        if overlap {
            kept.1 = kept.1.max(next.1);
        }
        overlap
    });
    SleepLog {
        spans,
        known_until: asleep_since.map_or(asked_at, |start| start.min(asked_at)),
    }
}

/// Parse one pmset log line → (UTC timestamp, domain). The line is
/// `YYYY-MM-DD HH:MM:SS ±HHMM <Domain padded>\t<details>`; the domain is the field between the
/// 25-char timestamp and the first tab. `None` for non-timestamped / tab-less lines.
#[cfg(any(target_os = "macos", test))]
fn parse_line(line: &str) -> Option<(DateTime<Utc>, &str)> {
    let tab = line.find('\t')?;
    let (stamp, domain) = line[..tab].split_at_checked(25)?;
    let ts = DateTime::parse_from_str(stamp, "%Y-%m-%d %H:%M:%S %z")
        .ok()?
        .with_timezone(&Utc);
    Some((ts, domain.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn parses_sleep_spans_and_ignores_lookalikes() {
        // Real pmset shape: tab between the padded domain and the details.
        let log = "\
2026-07-02 09:00:00 -0300 Wake                \tDarkWake to FullWake due to UserActivity
2026-07-02 09:20:00 -0300 Sleep               \tEntering Sleep state due to 'Maintenance Sleep'
2026-07-02 09:20:05 -0300 Wake Requests       \t[process=dasd ...]
2026-07-02 09:20:10 -0300 WakeTime            \tWakeTime metadata
2026-07-02 09:50:00 -0300 DarkWake            \tDarkWake from Deep Idle
2026-07-02 10:00:00 -0300 Sleep               \tEntering Sleep state
2026-07-02 10:30:00 -0300 Wake                \tFullWake due to UserActivity
not a log line
";
        let read = parse_sleep_log(log, ts("2026-07-02T11:00:00-03:00"));
        assert_eq!(read.known_until, ts("2026-07-02T11:00:00-03:00"));
        let spans = read.spans;
        // Two spans: 09:20→09:50 (30m, ended by DarkWake) and 10:00→10:30 (30m). The
        // `Wake Requests` / `WakeTime` lines in between must NOT end the first span early.
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].0, ts("2026-07-02T09:20:00-03:00"));
        assert_eq!(spans[0].1, ts("2026-07-02T09:50:00-03:00"));
        assert_eq!(spans[1].0, ts("2026-07-02T10:00:00-03:00"));
        assert_eq!(spans[1].1, ts("2026-07-02T10:30:00-03:00"));
    }

    /// The reading right after a wake can miss that wake. Counting past the sleep's start
    /// would count the sleep, and the next reading would take it back.
    #[test]
    fn a_sleep_without_its_wake_bounds_what_is_known() {
        let log = "\
2026-07-01 22:00:00 -0300 Sleep               \tsleep
2026-07-01 22:30:00 -0300 Wake                \twake
2026-07-01 23:00:00 -0300 Sleep               \tsleep
";
        let read = parse_sleep_log(log, ts("2026-07-02T08:00:00-03:00"));
        assert_eq!(read.spans.len(), 1);
        assert_eq!(read.known_until, ts("2026-07-01T23:00:00-03:00"));
    }

    #[test]
    fn a_line_with_wide_characters_at_the_cut_is_skipped() {
        // Byte 25 is inside the `é`.
        let log = format!("{}é more text\tdetails\n", "x".repeat(24));
        let at = ts("2026-07-02T08:00:00-03:00");
        assert_eq!(parse_sleep_log(&log, at), SleepLog::without_sleep(at));
    }

    #[test]
    fn a_boot_ends_a_sleep_that_lost_power() {
        let log = "\
2026-07-01 23:00:00 -0300 Sleep               \tsleep
2026-07-02 07:00:00 -0300 Start               \tpowerd process is started
";
        let at = ts("2026-07-02T08:00:00-03:00");
        let read = parse_sleep_log(log, at);
        let boot = ts("2026-07-02T07:00:00-03:00");
        assert_eq!(read.spans, [(ts("2026-07-01T23:00:00-03:00"), boot)]);
        assert_eq!(read.known_until, at);
    }

    #[test]
    fn spans_stay_sorted_and_apart_when_the_clock_is_set_back() {
        let log = "\
2026-07-02 10:00:00 -0300 Sleep               \tsleep
2026-07-02 11:00:00 -0300 Wake                \twake
2026-07-02 09:00:00 -0300 Sleep               \tsleep
2026-07-02 09:10:00 -0300 Wake                \twake
2026-07-02 09:50:00 -0300 Sleep               \tsleep
2026-07-02 10:20:00 -0300 Wake                \twake
";
        let at = |time: &str| ts(&format!("2026-07-02T{time}:00-03:00"));
        assert_eq!(
            parse_sleep_log(log, at("12:00")).spans,
            [(at("09:00"), at("09:10")), (at("09:50"), at("11:00"))]
        );
    }

    /// Wait until the background read has ended.
    fn settle<T: Send + Sync>(cell: &'static Background<T>) {
        let start = std::time::Instant::now();
        while cell.lock().reading {
            assert!(start.elapsed() < Duration::from_secs(10), "still reading");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn background_get_never_waits_and_reads_once_at_a_time() {
        use std::sync::mpsc::channel;
        static CELL: Background<u32> = Background::new();
        const FRESH: Duration = Duration::from_secs(3600);
        let no_read = || -> Option<u32> { panic!("a second read started") };

        // The read is held open, so a `get` that waited for it would hang here.
        let (finish, held) = channel::<Option<u32>>();
        assert_eq!(CELL.get(FRESH, move || held.recv().unwrap()), None);
        assert_eq!(CELL.get(FRESH, no_read), None);
        finish.send(Some(1)).unwrap();
        settle(&CELL);
        assert_eq!(CELL.get(FRESH, no_read).as_deref(), Some(&1));

        // Stale: the old value is served while the next read is still running.
        let (finish, held) = channel::<Option<u32>>();
        let stale = CELL.get(Duration::ZERO, move || held.recv().unwrap());
        assert_eq!(stale.as_deref(), Some(&1));
        assert_eq!(CELL.get(Duration::ZERO, no_read).as_deref(), Some(&1));
        finish.send(Some(2)).unwrap();
        settle(&CELL);
        assert_eq!(CELL.get(FRESH, no_read).as_deref(), Some(&2));

        // A failed read keeps the last value, and is not tried again at once.
        CELL.get(Duration::ZERO, || None);
        settle(&CELL);
        assert_eq!(CELL.get(FRESH, no_read).as_deref(), Some(&2));

        // So does one that panics, and it does not stop the next.
        CELL.get(Duration::ZERO, || panic!("a read that panics, on purpose"));
        settle(&CELL);
        CELL.get(Duration::ZERO, || Some(3));
        settle(&CELL);
        assert_eq!(CELL.get(FRESH, no_read).as_deref(), Some(&3));

        // The clock was set back: the last start is in the future, and says nothing.
        CELL.lock().started = Some(SystemTime::now() + FRESH);
        CELL.get(FRESH, || Some(4));
        settle(&CELL);
        assert_eq!(CELL.get(FRESH, no_read).as_deref(), Some(&4));
    }
}
