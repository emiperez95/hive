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
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// One reading of the OS power log.
#[derive(Debug, Clone, PartialEq)]
pub struct SleepLog {
    /// Asleep spans, oldest first and not overlapping.
    pub spans: Vec<(DateTime<Utc>, DateTime<Utc>)>,
    /// Every sleep before this moment is in `spans`; a later one may be missing.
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
/// A reading older than [`REFRESH_AFTER`] is still returned, and starts the next one.
pub fn known_sleep_log() -> Option<Arc<SleepLog>> {
    static KNOWN: Background<SleepLog> = Background::new();
    KNOWN.get(REFRESH_AFTER, query_os)
}

/// How old a reading gets before a request starts the next one. Each costs about three
/// seconds of CPU, so this is also what keeps a frequent scrape from running it nonstop.
const REFRESH_AFTER: Duration = Duration::from_secs(300);

#[cfg(target_os = "macos")]
fn query_os() -> Option<SleepLog> {
    let asked_at = Utc::now();
    let out = std::process::Command::new("pmset")
        .args(["-g", "log"])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    Some(parse_sleep_log(
        &String::from_utf8_lossy(&out.stdout),
        asked_at,
    ))
}

#[cfg(not(target_os = "macos"))]
fn query_os() -> Option<SleepLog> {
    Some(SleepLog::without_sleep(Utc::now()))
}

/// A value that is slow to read: [`get`](Self::get) returns the last one at once and has a
/// thread read the next. One read at a time. A failed read keeps the last value, and the
/// next `get` tries again.
struct Background<T>(Mutex<BackgroundState<T>>);

struct BackgroundState<T> {
    last: Option<(Instant, Arc<T>)>,
    reading: bool,
}

impl<T: Send + Sync + 'static> Background<T> {
    const fn new() -> Self {
        Self(Mutex::new(BackgroundState {
            last: None,
            reading: false,
        }))
    }

    fn get(
        &'static self,
        refresh_after: Duration,
        read: impl FnOnce() -> Option<T> + Send + 'static,
    ) -> Option<Arc<T>> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh = matches!(&state.last, Some((at, _)) if at.elapsed() < refresh_after);
        if !fresh && !state.reading {
            state.reading = true;
            std::thread::spawn(move || {
                let value = read();
                let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
                state.reading = false;
                if let Some(value) = value {
                    state.last = Some((Instant::now(), Arc::new(value)));
                }
            });
        }
        state.last.as_ref().map(|(_, value)| Arc::clone(value))
    }
}

/// Parse `pmset -g log` text, asked for at `asked_at`, into asleep spans. State machine: a
/// `Sleep` domain line begins an asleep span; the next `Wake`/`DarkWake` ends it (background
/// maintenance darkwakes are only seconds long, so their tiny awake gaps are negligible).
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
            "Wake" | "DarkWake" => {
                if let Some(start) = asleep_since.take() {
                    if ts > start {
                        spans.push((start, ts));
                    }
                }
            }
            _ => {}
        }
    }
    // The log is in order already, unless the clock was set back in the middle of it.
    spans.sort_unstable();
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

    /// Poll until the background read has been taken in.
    fn eventually(what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(10), "never: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn background_get_never_waits_and_reads_once_at_a_time() {
        use std::sync::mpsc::channel;
        static CELL: Background<u32> = Background::new();
        const FRESH: Duration = Duration::from_secs(3600);
        let idle = || !CELL.0.lock().unwrap().reading;
        let no_read = || -> Option<u32> { panic!("a second read started") };

        // The read is held open, so a `get` that waited for it would hang here.
        let (finish, held) = channel::<Option<u32>>();
        assert_eq!(CELL.get(FRESH, move || held.recv().unwrap()), None);
        assert_eq!(CELL.get(FRESH, no_read), None);
        finish.send(Some(1)).unwrap();
        eventually("first value", idle);
        assert_eq!(CELL.get(FRESH, no_read).as_deref(), Some(&1));

        // Stale: the old value is served while the next read is still running.
        let (finish, held) = channel::<Option<u32>>();
        let stale = CELL.get(Duration::ZERO, move || held.recv().unwrap());
        assert_eq!(stale.as_deref(), Some(&1));
        assert_eq!(CELL.get(Duration::ZERO, no_read).as_deref(), Some(&1));
        finish.send(Some(2)).unwrap();
        eventually("second value", idle);
        assert_eq!(CELL.get(FRESH, no_read).as_deref(), Some(&2));

        // A failed read keeps the last value and is tried again.
        CELL.get(Duration::ZERO, || None);
        eventually("failed read", idle);
        assert_eq!(CELL.get(FRESH, no_read).as_deref(), Some(&2));
        CELL.get(Duration::ZERO, || Some(3));
        eventually("retry", idle);
        assert_eq!(CELL.get(FRESH, no_read).as_deref(), Some(&3));
    }
}
