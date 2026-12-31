//! Automatic sleep: a conversation that nobody uses is put to sleep (`asleep`) once its prompt
//! cache has expired. `[sleep]` in `config.toml` turns it on; without that nothing happens.
//!
//! - **Why the cache**: while it is warm the next message is cheap and Claude is likely to be
//!   used again. Once it has expired the whole conversation is read again either way, so
//!   sleeping costs no tokens.
//! - **[`due`] is about use, [`asleep::check`] about loss.** The first is cheap and says who
//!   may be left alone; the second reads the screen and the transcript, and is the same rule as
//!   for `hive sleep` by hand.
//! - **`hive web` runs it**, the one process that is always there: a look at who is on screen
//!   every second, and a pass once a minute on a thread of its own, a few conversations each.
//! - **`auto = "log"` does nothing but write** to `cache/auto-sleep.log` what it would do.
//! - A manager that waits for a child which sleeps without a report is told, once: else both
//!   would sleep for ever ([`quiet_children`]).

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::common::asleep;
use crate::common::cache_warmth::Warmth;
use crate::common::claude_sessions;
use crate::common::config::{AutoSleep, HiveConfig};
use crate::common::conversations::gather_conversations;
use crate::common::frozen::FrozenState;
use crate::common::registry::{Conversation, ConversationRegistry, ConversationSidecar};
use crate::common::reports::{self, short, Inbox, Standing};
use crate::common::tmux::ClientInfo;
use crate::ipc::messages::SessionStatus;

const EVERY: Duration = Duration::from_secs(60);
/// One that was on a screen this recently is still being used.
const SHOWN: Duration = Duration::from_secs(10 * 60);
/// One that stayed awake is looked at again after this: the look reads its transcript.
const AGAIN: Duration = Duration::from_secs(10 * 60);
/// So many are put to sleep in one pass, one after the other.
const AT_ONCE: usize = 5;

// ── Who is due ──────────────────────────────────────────────────────────────

/// Is `c` left alone long enough? `started_ms`: when its Claude started, which a wake, a thaw
/// and a resume renew: one just loaded has a cold cache too. An error says why not yet.
pub fn due(
    c: &Conversation,
    started_ms: Option<i64>,
    min_idle: Duration,
    now: DateTime<Utc>,
) -> Result<(), String> {
    match c.status.as_ref().map(|s| &s.status) {
        Some(SessionStatus::Waiting) => {}
        Some(s) if s.blocks_human() => return Err("it waits for you".into()),
        Some(_) => return Err("it is working".into()),
        None => return Err("what it is doing is not known".into()),
    }
    if c.pinned {
        return Err("it is pinned".into());
    }
    let cache = c.cache.ok_or("when its cache expires is not known")?;
    if cache.warmth(now) != Warmth::Cold {
        let left = cache.secs_left(now).div_ceil(60);
        return Err(format!("its cache is warm for {left}m more"));
    }
    let used = c.last_activity.as_deref();
    let used = used
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .ok_or("when it was last used is not known")?;
    let started = started_ms.ok_or("when its Claude started is not known")?;
    for (what, at) in [
        ("it was used", used.timestamp_millis()),
        ("its Claude was loaded", started),
    ] {
        let ago = (now.timestamp_millis() - at).max(0) as u128;
        if ago < min_idle.as_millis() {
            return Err(format!("{what} {}m ago", ago / 60_000));
        }
    }
    Ok(())
}

/// The conversations here with a Claude in a window: the ones there is something to say about.
fn awake_here(reg: &ConversationRegistry) -> impl Iterator<Item = &Conversation> {
    reg.conversations.values().filter(|c| {
        !c.is_remote() && c.placement.is_some() && !c.is_asleep() && c.in_foreman().is_none()
    })
}

/// Is `c` in front of a person? By its window, and by its pane for a session that only shows
/// the windows of another one (another machine looking in).
fn on_screen(c: &Conversation, clients: &[ClientInfo]) -> bool {
    let Some(p) = &c.placement else { return false };
    clients.iter().filter(|k| !k.control).any(|k| {
        (k.session == p.session_name && k.window_index == p.window_index)
            || (!k.pane_id.is_empty() && p.pane_id.as_deref() == Some(k.pane_id.as_str()))
    })
}

fn started() -> HashMap<String, i64> {
    let all = claude_sessions::load_all();
    all.into_iter()
        .filter_map(|r| Some((r.session_id?, r.started_at?)))
        .collect()
}

/// `hive/feature "Title" · 201 MB · last used 3h ago`
fn describe(c: &Conversation) -> String {
    let place = c.parent.as_deref().unwrap_or("(no project)");
    let title = c.title.as_deref().unwrap_or("(untitled)");
    let used = c.last_activity.as_deref().unwrap_or_default();
    let used = crate::common::frozen::relative_time(used);
    let mb = c.mem_kb / 1024;
    format!("{place} \"{title}\" · {mb} MB · last used {}", used.trim())
}

/// A reason without the words that `asleep` starts it with.
fn reason(id: &str, e: &anyhow::Error) -> String {
    let e = e.to_string();
    let start = format!("{} stays awake: ", short(id));
    e.strip_prefix(&start).unwrap_or(&e).to_string()
}

/// What automatic sleep would do with each conversation right now, for `hive sleep --dry-run`:
/// a line on it, and why it stays awake (`None`: it would sleep).
pub fn dry_run(min_idle: Duration) -> Vec<(String, Option<String>)> {
    let mut sys = sysinfo::System::new_all();
    let reg = crate::common::conversations::gather_conversations_stats(&mut sys);
    let (started, clients) = (started(), crate::common::tmux::list_clients());
    let now = Utc::now();
    let mut all: Vec<_> = awake_here(&reg)
        .map(|c| {
            let id = c.id.as_str();
            let why = due(c, started.get(id).copied(), min_idle, now)
                .and_then(|()| match on_screen(c, &clients) {
                    true => Err("it is on your screen".to_string()),
                    false => Ok(()),
                })
                .and_then(|()| asleep::check(id, &reg).map_err(|e| reason(id, &e)));
            (format!("{}  {}", short(id), describe(c)), why.err())
        })
        .collect();
    all.sort_by_key(|(line, why)| (why.is_some(), line.clone()));
    all
}

// ── The passes ──────────────────────────────────────────────────────────────

/// What was found about one conversation, so that it is not looked at every minute.
struct Seen {
    /// Its last use then: used since, it is a new case.
    used: Option<String>,
    at: Instant,
    said: String,
}

/// Held by the data thread of `hive web`.
#[derive(Default)]
pub struct Watch {
    shown: HashMap<String, Instant>,
    last: Option<Instant>,
    seen: Arc<Mutex<HashMap<String, Seen>>>,
    running: Arc<AtomicBool>,
}

impl Watch {
    /// Called on every refresh. Costs nothing but the look at the screens, except once a minute.
    pub fn tick(&mut self, reg: &ConversationRegistry, clients: &[ClientInfo]) {
        let now = Instant::now();
        for c in awake_here(reg).filter(|c| on_screen(c, clients)) {
            self.shown.insert(c.id.as_str().to_string(), now);
        }
        if self.last.is_some_and(|t| now.duration_since(t) < EVERY) {
            return;
        }
        self.last = Some(now);
        // Read each time, so that turning it off needs no restart. One caught in an edit: later.
        let Some(sleep) = HiveConfig::load_quiet().map(|c| c.sleep) else {
            return;
        };
        if sleep.auto == AutoSleep::Off || self.running.load(Ordering::Acquire) {
            return;
        }
        self.shown.retain(|_, t| now.duration_since(*t) < SHOWN);
        let started = started();
        let due: Vec<Conversation> = awake_here(reg)
            .filter(|c| !self.shown.contains_key(c.id.as_str()))
            .filter(|c| {
                let started = started.get(c.id.as_str()).copied();
                due(c, started, sleep.min_idle(), Utc::now()).is_ok()
            })
            .cloned()
            .collect();
        let act = sleep.auto == AutoSleep::On;
        let due = {
            let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
            seen.retain(|id, _| reg.conversations.contains_key(id));
            pick(due, &seen, act, now)
        };
        let (seen, running) = (Arc::clone(&self.seen), Arc::clone(&self.running));
        running.store(true, Ordering::Release);
        std::thread::spawn(move || {
            // Also when a pass panics: the next one must not wait for it for ever.
            let _done = Done(running);
            pass(due, act, &seen);
        });
    }
}

struct Done(Arc<AtomicBool>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The ones to look at in this pass: the longest unused first, and none again that was looked at
/// a moment ago. One that the log says would sleep is not written there again until it is used.
fn pick(
    mut due: Vec<Conversation>,
    seen: &HashMap<String, Seen>,
    act: bool,
    now: Instant,
) -> Vec<Conversation> {
    due.retain(|c| {
        seen.get(c.id.as_str()).is_none_or(|s| {
            let same = s.used == c.last_activity;
            !same || (now.duration_since(s.at) >= AGAIN && (act || s.said != WOULD))
        })
    });
    due.sort_by(|a, b| a.last_activity.cmp(&b.last_activity));
    due.truncate(AT_ONCE);
    due
}

const WOULD: &str = "would sleep";

fn pass(due: Vec<Conversation>, act: bool, seen: &Mutex<HashMap<String, Seen>>) {
    let reg = (!act && !due.is_empty()).then(gather_conversations);
    for c in due {
        let id = c.id.as_str();
        let did = match &reg {
            Some(reg) => asleep::check(id, reg).map(|()| WOULD),
            // Someone may have turned to it since.
            None if on_screen(&c, &crate::common::tmux::list_clients()) => continue,
            None => asleep::put_to_sleep(id).map(|()| "sleeps"),
        };
        let said = match did {
            Ok(did) => did.to_string(),
            Err(e) => format!("stays awake ({})", reason(id, &e)),
        };
        let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        let before = seen.insert(
            id.to_string(),
            Seen {
                used: c.last_activity.clone(),
                at: Instant::now(),
                said: said.clone(),
            },
        );
        let news = before.is_none_or(|b| b.said != said || b.used != c.last_activity);
        drop(seen);
        if news {
            log(&format!("{} {said}: {}", short(id), describe(&c)));
        }
    }
    if act {
        tell_waiting_managers();
    }
}

/// One line in `cache/auto-sleep.log`. Best effort: it is there to be read, nothing reads it.
fn log(line: &str) {
    use std::io::Write;
    let path = crate::common::persistence::cache_dir().map(|d| d.join("auto-sleep.log"));
    let file = path.and_then(|p| {
        let mut o = std::fs::OpenOptions::new();
        o.append(true).create(true).open(p).ok()
    });
    if let Some(mut f) = file {
        let now = chrono::Local::now().format("%F %T");
        let _ = f.write_all(format!("{now} {line}\n").as_bytes());
    }
}

// ── A child that sleeps without a report ────────────────────────────────────

/// `(manager, child)`: the manager stopped until its children are done, and this one sleeps
/// without having reported, asks nothing and waits for nothing. No report will come by itself.
fn quiet_children(
    sidecar: &ConversationSidecar,
    reg: &ConversationRegistry,
    frozen: &FrozenState,
) -> Vec<(String, String)> {
    let all = &sidecar.conversations;
    let mut out = Vec::new();
    for (manager, o) in all {
        let Some(wait) = o.wait.as_ref().filter(|w| w.armed) else {
            continue;
        };
        if wait.mode == reports::WaitMode::Reply {
            continue;
        }
        let a = reports::assess(manager, wait, sidecar, reg, frozen);
        if a.met {
            continue;
        }
        let told: HashSet<(String, String)> = Inbox::of(manager)
            .map(|i| i.load())
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .filter(|r| r.is_quiet())
            .map(|r| (r.child, r.at))
            .collect();
        for c in a.out() {
            let Some(o) = all.get(&c.id) else { continue };
            let Some(since) = o.asleep.as_ref().map(|s| s.at.as_str()) else {
                continue;
            };
            let has_children_out = || {
                reports::children_of(&c.id, sidecar, reg, frozen)
                    .iter()
                    .any(|k| k.standing == Standing::Out)
            };
            // Both times are RFC3339 in UTC, written by hive.
            let known = told
                .iter()
                .any(|(id, at)| *id == c.id && at.as_str() >= since);
            if !known && o.wait.is_none() && !a.asks.contains_key(&c.id) && !has_children_out() {
                out.push((manager.clone(), c.id.clone()));
            }
        }
    }
    out.sort();
    out
}

fn tell_waiting_managers() {
    // Any manager waiting? The gather is for them only.
    let waits = |s: &ConversationSidecar| {
        let mut all = s.conversations.values();
        all.any(|o| o.wait.as_ref().is_some_and(|w| w.armed))
    };
    if !ConversationSidecar::load_strict().is_ok_and(|s| waits(&s)) {
        return;
    }
    let reg = gather_conversations();
    // After the gather, and strict: a child is only quiet when that was read.
    let (Ok(sidecar), Ok(frozen)) = (
        ConversationSidecar::load_strict(),
        FrozenState::load_strict(),
    ) else {
        return;
    };
    for (manager, child) in quiet_children(&sidecar, &reg, &frozen) {
        if reports::file_quiet(&child) {
            log(&format!(
                "{} is told that {} sleeps without a report",
                short(&manager),
                short(&child)
            ));
            let _ = reports::spawn_detached(&["deliver", &manager]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const HOUR: Duration = Duration::from_secs(3600);

    fn now() -> DateTime<Utc> {
        "2026-12-31T12:00:00Z".parse().unwrap()
    }

    fn ms(at: &str) -> i64 {
        format!("2026-12-31T{at}:00Z")
            .parse::<DateTime<Utc>>()
            .unwrap()
            .timestamp_millis()
    }

    /// Idle since 9:00 in its window, with a cache that lasted until 10:00.
    fn idle(id: &str) -> Conversation {
        serde_json::from_value(json!({
            "id": id, "cwd": "/x", "lifecycle": "Live",
            "status": {"status": "Waiting", "needs_attention": false},
            "last_activity": "2026-12-31T09:00:00Z",
            "cache": {"expires_ms": ms("10:00"), "ttl_secs": 3600, "tokens": 9},
            "placement": {"session_name": "s", "window_index": "1", "window_name": "w",
                          "pane_id": "%7"},
        }))
        .unwrap()
    }

    fn why(c: &Conversation, started: &str) -> String {
        due(c, Some(ms(started)), HOUR, now())
            .err()
            .unwrap_or_default()
    }

    #[test]
    fn it_is_due_once_its_cache_is_cold_and_nobody_used_it_for_an_hour() {
        assert_eq!(why(&idle("a"), "08:00"), "");
        let mut warm = idle("a");
        warm.cache.as_mut().unwrap().expires_ms = ms("12:05");
        assert_eq!(why(&warm, "08:00"), "its cache is warm for 5m more");
        // A cache of five minutes is cold long before anyone is done.
        let mut short = idle("a");
        short.last_activity = Some("2026-12-31T11:40:00Z".into());
        assert_eq!(why(&short, "08:00"), "it was used 20m ago");
        // Just woken, to look at it: its cache is as cold as before.
        assert_eq!(why(&idle("a"), "11:50"), "its Claude was loaded 10m ago");
    }

    #[test]
    fn what_is_pinned_busy_or_not_known_is_not_due() {
        let with = |f: &dyn Fn(&mut Conversation)| {
            let mut c = idle("a");
            f(&mut c);
            why(&c, "08:00")
        };
        assert_eq!(with(&|c| c.pinned = true), "it is pinned");
        let status = |s: SessionStatus| {
            with(&move |c: &mut Conversation| c.status.as_mut().unwrap().status = s.clone())
        };
        assert_eq!(status(SessionStatus::Working), "it is working");
        assert_eq!(status(SessionStatus::PlanReview), "it waits for you");
        assert!(with(&|c| c.status = None).contains("not known"));
        assert!(with(&|c| c.cache = None).contains("not known"));
        assert!(with(&|c| c.last_activity = None).contains("not known"));
        assert!(due(&idle("a"), None, HOUR, now()).is_err());
    }

    #[test]
    fn one_on_a_screen_is_told_by_its_window_or_its_pane() {
        let client = |session: &str, index: &str, pane: &str, control| ClientInfo {
            tty: "t".into(),
            session: session.into(),
            window_index: index.into(),
            activity: 0,
            control,
            pane_id: pane.into(),
        };
        let c = idle("a");
        assert!(on_screen(&c, &[client("s", "1", "%9", false)]));
        // Another machine looks in through a session of its own.
        assert!(on_screen(&c, &[client("__hive_view_1", "4", "%7", false)]));
        assert!(!on_screen(&c, &[client("s", "2", "%8", false)]));
        assert!(!on_screen(&c, &[client("s", "1", "%7", true)]), "a program");
    }

    #[test]
    fn a_pass_takes_the_longest_unused_and_none_that_was_just_looked_at() {
        let at = Instant::now();
        let mut all: Vec<Conversation> = (0..7).map(|i| idle(&format!("c{i}"))).collect();
        for (i, c) in all.iter_mut().enumerate() {
            c.last_activity = Some(format!("2026-12-31T0{}:00:00Z", 9 - i));
        }
        let ids = |v: Vec<Conversation>| -> Vec<String> {
            v.iter().map(|c| c.id.as_str().to_string()).collect()
        };
        let seen = |id: usize, said: &str| {
            let used = all[id].last_activity.clone();
            let said = said.to_string();
            HashMap::from([(format!("c{id}"), Seen { used, at, said })])
        };
        let none = HashMap::new();
        assert_eq!(
            ids(pick(all.clone(), &none, true, at)),
            ["c6", "c5", "c4", "c3", "c2"]
        );
        // It holds a draft: again in ten minutes, or once it was used.
        let draft = seen(6, "stays awake (its input box holds a draft)");
        let soon = at + Duration::from_secs(60);
        assert_eq!(ids(pick(all.clone(), &draft, true, soon))[0], "c5");
        assert_eq!(ids(pick(all.clone(), &draft, true, at + AGAIN))[0], "c6");
        // The log says it once.
        let said = seen(6, WOULD);
        assert_eq!(ids(pick(all.clone(), &said, false, at + AGAIN))[0], "c5");
        assert_eq!(
            ids(pick(all.clone(), &said, true, at + AGAIN))[0],
            "c6",
            "turned on"
        );
        let mut used = all.clone();
        used[6].last_activity = Some("2026-12-31T03:30:00Z".into());
        assert_eq!(ids(pick(used, &draft, true, soon))[0], "c6");
    }
}
