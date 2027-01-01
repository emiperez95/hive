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
//! - A manager that waits for a child which sleeps without a report is told, once for each time
//!   it goes to sleep: else both would sleep for ever ([`gone_quiet`]). One whose wait is met is
//!   woken here too, in case that failed.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::common::asleep::{self, Because, Stays};
use crate::common::cache_warmth::Warmth;
use crate::common::claude_sessions;
use crate::common::config::{AutoSleep, HiveConfig, SleepConfig};
use crate::common::conversations::gather_conversations;
use crate::common::frozen::FrozenState;
use crate::common::registry::{Conversation, ConversationRegistry, ConversationSidecar};
use crate::common::reports::{self, short, Inbox, Report, Standing};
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

/// Is `c` left alone right now: [`due`], and on no screen?
pub fn left_alone(c: &Conversation, min_idle: Duration) -> Result<()> {
    let started = started().get(c.id.as_str()).copied();
    due(c, started, min_idle, Utc::now()).map_err(|why| anyhow!(why))?;
    off_screen(c)
}

/// The conversations here that are in front of a person right now.
pub fn on_screens(reg: &ConversationRegistry) -> HashSet<String> {
    let clients = crate::common::tmux::list_clients();
    let all = reg.conversations.values().filter(|c| !c.is_remote());
    all.filter(|c| on_screen(c, &clients))
        .map(|c| c.id.as_str().to_string())
        .collect()
}

/// An error when `c` is in front of a person, or that can't be told.
pub fn off_screen(c: &Conversation) -> Result<()> {
    if on_screen(c, &crate::common::tmux::list_clients_checked()?) {
        bail!("it is on a screen");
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

/// When the Claude of each conversation started. A record stays when its process is killed, so
/// there can be several: the latest is the one that runs, or was put there after it.
fn started() -> HashMap<String, i64> {
    latest(claude_sessions::load_all())
}

fn latest(records: Vec<claude_sessions::ClaudeSession>) -> HashMap<String, i64> {
    let mut all = HashMap::new();
    for r in records {
        if let (Some(id), Some(at)) = (r.session_id, r.started_at) {
            let known = all.entry(id).or_insert(at);
            *known = at.max(*known);
        }
    }
    all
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
fn reason(e: &anyhow::Error) -> String {
    match e.downcast_ref::<Stays>() {
        Some(s) => s.why.clone(),
        None => e.to_string(),
    }
}

/// What automatic sleep would do with each conversation right now, for `hive sleep --dry-run`:
/// a line on it, and why it stays awake (`None`: it would sleep). `shown`: who was on a screen a
/// moment ago, and how many seconds ago. Only `hive web` knows ([`Screens`]); `None`: nobody
/// could be asked.
pub fn dry_run(
    min_idle: Duration,
    shown: Option<&HashMap<String, u64>>,
) -> Vec<(String, Option<String>)> {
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
                .and_then(|()| match shown.and_then(|s| s.get(id)) {
                    Some(ago) => Err(format!("it was on your screen {}m ago", ago / 60)),
                    None => Ok(()),
                })
                .and_then(|()| asleep::check(id, &reg).map_err(|e| reason(&e)));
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
    /// It was on a screen since that look: something may have been typed.
    shown: bool,
    /// What the lists say of it, when something holds it back.
    kept: Option<Kept>,
}

struct Kept {
    why: String,
    draft: bool,
    work: bool,
    at_ms: i64,
}

/// Why a conversation that is due stays awake, for the dashboard's clients (`WindowView`).
/// As it was at the last look, which is up to [`AGAIN`] old, or older while it is on a screen.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeptAwake {
    /// "unsent draft". Never what the draft says.
    pub why: String,
    /// When that was seen (epoch ms).
    pub seen_ms: i64,
    /// A message was typed and not sent, and nobody looked at the conversation since: the mark
    /// on its row.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub draft: bool,
    /// It has something running or pending that goes on without a person: background work, a
    /// wakeup, a session cron, a Monitor.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub work: bool,
}

/// What the lists say for the refusal `e`: nothing for one that is in use after all. `draft`
/// looks at the input box, which is the last thing checked: another reason may have come first.
fn worth_saying(e: &anyhow::Error, draft: impl FnOnce() -> bool) -> Option<(String, bool)> {
    let s = e.downcast_ref::<Stays>()?;
    match s.because {
        Because::InUse => None,
        Because::Draft if s.why == crate::common::input_box::STASHED => {
            Some(("stashed draft (Ctrl+S)".into(), true))
        }
        Because::Draft => Some(("unsent draft".into(), true)),
        Because::Work | Because::Held => {
            let why = s.why.trim_end_matches(", and it would end");
            Some(match draft() {
                true => (format!("{why}; unsent draft"), true),
                false => (why.to_string(), false),
            })
        }
    }
}

/// Is the refusal `e` about something that goes on in it?
fn has_work(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Stays>()
        .is_some_and(|s| s.because == Because::Work)
}

/// What the passes share with the refresh loop.
#[derive(Default)]
struct Memory {
    /// When each conversation was last on a screen.
    shown: HashMap<String, Instant>,
    seen: HashMap<String, Seen>,
    /// When a waiting manager was last tried to be woken.
    woken: HashMap<String, Instant>,
    /// What went wrong, each written down once.
    problems: HashSet<String>,
}

impl Memory {
    fn just_shown(&self, id: &str, now: Instant) -> bool {
        self.shown
            .get(id)
            .is_some_and(|t| now.duration_since(*t) < SHOWN)
    }
}

/// Held by the data thread of `hive web`.
#[derive(Default)]
pub struct Watch {
    last: Option<Instant>,
    memory: Arc<Mutex<Memory>>,
    running: Arc<AtomicBool>,
}

/// Who was on a screen in the last [`SHOWN`], for a request handler of `hive web`.
#[derive(Clone)]
pub struct Screens(Arc<Mutex<Memory>>);

impl Screens {
    /// Conversation id → seconds ago.
    pub fn ago(&self) -> HashMap<String, u64> {
        let (memory, now) = (lock(&self.0), Instant::now());
        let ago = |t: &Instant| now.duration_since(*t);
        let recent = memory.shown.iter().filter(|(_, t)| ago(t) < SHOWN);
        recent
            .map(|(id, t)| (id.clone(), ago(t).as_secs()))
            .collect()
    }
}

fn lock(memory: &Mutex<Memory>) -> std::sync::MutexGuard<'_, Memory> {
    memory.lock().unwrap_or_else(|e| e.into_inner())
}

impl Watch {
    /// Called on every refresh. Costs nothing but the look at the screens, except once a minute.
    pub fn tick(&mut self, reg: &ConversationRegistry, clients: &[ClientInfo]) {
        let now = Instant::now();
        self.look(reg, clients, now);
        if !self.minute_passed(now) || self.running.load(Ordering::Acquire) {
            return;
        }
        // Read each time, so that turning it off needs no restart. One caught in an edit: later.
        let Some(sleep) = HiveConfig::load_quiet().map(|c| c.sleep) else {
            problem(
                &self.memory,
                "config.toml can't be read, so nothing is done",
            );
            return;
        };
        if let Some(p) = &sleep.problem {
            problem(&self.memory, &format!("off: in config.toml, {p}"));
        }
        if self.turned_off(&sleep) {
            return;
        }
        let due = self.due_now(reg, &sleep, &started(), now, Utc::now());
        let (memory, running) = (Arc::clone(&self.memory), Arc::clone(&self.running));
        running.store(true, Ordering::Release);
        std::thread::spawn(move || {
            // Also when a pass panics: the next one must not wait for it for ever.
            let _done = Done(running);
            pass(due, &sleep, &memory);
        });
    }

    /// Is it off? Then what was seen is over too: nothing holds back what nobody would end.
    fn turned_off(&self, sleep: &SleepConfig) -> bool {
        let off = sleep.auto == AutoSleep::Off;
        if off {
            lock(&self.memory).seen.clear();
        }
        off
    }

    /// Note who is on a screen.
    fn look(&mut self, reg: &ConversationRegistry, clients: &[ClientInfo], now: Instant) {
        let mut memory = lock(&self.memory);
        let here: HashSet<&str> = awake_here(reg).map(|c| c.id.as_str()).collect();
        // Also one that sleeps: its view is read, and what closes windows must know.
        for c in reg.conversations.values().filter(|c| !c.is_remote()) {
            let id = c.id.as_str();
            if on_screen(c, clients) {
                memory.shown.insert(id.to_string(), now);
                if let Some(s) = memory.seen.get_mut(id) {
                    s.shown = true;
                }
            }
        }
        // Asleep, frozen or closed since: another Claude may run it when it is back.
        for (id, s) in memory.seen.iter_mut() {
            if !here.contains(id.as_str()) {
                s.kept = None;
            }
        }
    }

    pub fn screens(&self) -> Screens {
        Screens(Arc::clone(&self.memory))
    }

    /// What holds back each conversation that is due, by id: what the passes found, as long as
    /// it was not used since. Reads nothing.
    pub fn kept_awake(&self, reg: &ConversationRegistry) -> HashMap<String, KeptAwake> {
        let memory = lock(&self.memory);
        let idle = |c: &Conversation| {
            let status = c.status.as_ref().map(|s| &s.status);
            status == Some(&SessionStatus::Waiting) && !c.pinned
        };
        awake_here(reg)
            .filter(|c| idle(c))
            .filter_map(|c| {
                let id = c.id.as_str();
                let s = memory.seen.get(id)?;
                let k = s.kept.as_ref().filter(|_| s.used == c.last_activity)?;
                let kept = KeptAwake {
                    why: k.why.clone(),
                    seen_ms: k.at_ms,
                    draft: k.draft && !s.shown,
                    work: k.work,
                };
                Some((id.to_string(), kept))
            })
            .collect()
    }

    fn minute_passed(&mut self, now: Instant) -> bool {
        let passed = self.last.is_none_or(|t| now.duration_since(t) >= EVERY);
        if passed {
            self.last = Some(now);
        }
        passed
    }

    /// The conversations for a pass that starts now.
    fn due_now(
        &self,
        reg: &ConversationRegistry,
        sleep: &SleepConfig,
        started: &HashMap<String, i64>,
        now: Instant,
        clock: DateTime<Utc>,
    ) -> Vec<Conversation> {
        let mut memory = lock(&self.memory);
        memory.shown.retain(|_, t| now.duration_since(*t) < SHOWN);
        memory
            .seen
            .retain(|id, _| reg.conversations.contains_key(id));
        let due = awake_here(reg)
            .filter(|c| !memory.just_shown(c.id.as_str(), now))
            .filter(|c| {
                let started = started.get(c.id.as_str()).copied();
                due(c, started, sleep.min_idle(), clock).is_ok()
            })
            .cloned()
            .collect();
        pick(due, &memory.seen, sleep.auto == AutoSleep::On, now)
    }
}

struct Done(Arc<AtomicBool>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The ones to look at in this pass: the longest unused first, and none again that was looked at
/// a moment ago. One that only the log says would sleep is not looked at again until it is used or
/// was on a screen: a message may have been typed there, and that changes nothing else.
fn pick(
    mut due: Vec<Conversation>,
    seen: &HashMap<String, Seen>,
    act: bool,
    now: Instant,
) -> Vec<Conversation> {
    due.retain(|c| {
        seen.get(c.id.as_str()).is_none_or(|s| {
            let same = s.used == c.last_activity;
            !same || (now.duration_since(s.at) >= AGAIN && (act || s.shown || s.said != WOULD))
        })
    });
    due.sort_by(|a, b| a.last_activity.cmp(&b.last_activity));
    due.truncate(AT_ONCE);
    due
}

const WOULD: &str = "would sleep";

fn pass(due: Vec<Conversation>, sleep: &SleepConfig, memory: &Mutex<Memory>) {
    let act = sleep.auto == AutoSleep::On;
    let reg = (!act && !due.is_empty()).then(gather_conversations);
    for c in due {
        let id = c.id.as_str();
        let (at, at_ms) = (Instant::now(), Utc::now().timestamp_millis());
        let did = match &reg {
            Some(reg) => asleep::check(id, reg).map(|()| WOULD),
            // The list is a moment old, and the ones before it took their time.
            None => asleep::put_to_sleep_if(id, |c| still_due(c, sleep, memory)).map(|()| "sleeps"),
        };
        let (said, held) = match did {
            Ok(did) => (did.to_string(), None),
            Err(e) => (
                format!("stays awake ({})", reason(&e)),
                worth_saying(&e, || asleep::holds_draft(&c)).map(|(why, draft)| Kept {
                    why,
                    draft,
                    work: has_work(&e),
                    at_ms,
                }),
            ),
        };
        let before = {
            let mut memory = lock(memory);
            let shown = memory.shown.get(id).is_some_and(|t| *t >= at);
            let seen = Seen {
                used: c.last_activity.clone(),
                at: Instant::now(),
                said: said.clone(),
                kept: held,
                shown,
            };
            memory.seen.insert(id.to_string(), seen)
        };
        if before.is_none_or(|b| b.said != said || b.used != c.last_activity) {
            log(&format!("{} {said}: {}", short(id), describe(&c)));
        }
    }
    if act {
        if let Err(e) = tell_waiting_managers(memory) {
            problem(memory, &format!("waiting managers can't be told: {e}"));
        }
    }
}

/// Nobody used it, pinned it or looked at it since the pass began.
fn still_due(c: &Conversation, sleep: &SleepConfig, memory: &Mutex<Memory>) -> Result<()> {
    let id = c.id.as_str();
    left_alone(c, sleep.min_idle())?;
    if lock(memory).just_shown(id, Instant::now()) {
        bail!("it is on a screen");
    }
    Ok(())
}

/// One line in `cache/auto-sleep.log`. Best effort: it is there to be read, nothing reads it.
fn log(line: &str) {
    crate::common::persistence::append_log("auto-sleep.log", line);
}

/// [`log`], once: what is wrong now is wrong in the next pass too.
fn problem(memory: &Mutex<Memory>, what: &str) {
    if lock(memory).problems.insert(what.to_string()) {
        log(what);
    }
}

// ── A child that sleeps without a report ────────────────────────────────────

/// Since when conversation `id`, spawned by another, sleeps with no report to come: it has not
/// reported, waits for nothing itself, and nothing it spawned will wake it.
pub fn gone_quiet(
    id: &str,
    sidecar: &ConversationSidecar,
    reg: &ConversationRegistry,
    frozen: &FrozenState,
) -> Option<String> {
    let o = sidecar.conversations.get(id)?;
    let waits = o.wait.as_ref().is_some_and(|w| w.armed);
    let over = o.reported_at.is_some() || o.ended_at.is_some();
    if over || waits || hears_from_children(id, sidecar, reg, frozen, reports::MAX_DEPTH) {
        return None;
    }
    Some(o.asleep.as_ref()?.at.clone())
}

/// Has `id` a child that can still report by itself? Not one that is quiet too.
fn hears_from_children(
    id: &str,
    sidecar: &ConversationSidecar,
    reg: &ConversationRegistry,
    frozen: &FrozenState,
    depth: usize,
) -> bool {
    let kids = reports::children_of(id, sidecar, reg, frozen);
    kids.iter()
        .filter(|k| k.standing == Standing::Out)
        .any(|k| {
            let Some(o) = sidecar.conversations.get(&k.id) else {
                return false;
            };
            o.asleep.is_none()
                || o.wait.as_ref().is_some_and(|w| w.armed)
                || (depth > 0 && hears_from_children(&k.id, sidecar, reg, frozen, depth - 1))
        })
}

/// What a pass does for managers that stopped for a `hive wait`.
#[derive(Debug, Default, PartialEq)]
struct Waiting {
    /// `(manager, child)`: this child went quiet, and its manager was not told yet.
    tell: Vec<(String, String)>,
    /// Managers that sleep although their wait is met: whoever should have woken them failed.
    wake: Vec<String>,
}

/// `entries`: the inbox of a manager. `there`: since when a child on another machine is quiet
/// (manager, remote, child).
fn waiting(
    sidecar: &ConversationSidecar,
    reg: &ConversationRegistry,
    frozen: &FrozenState,
    entries: &dyn Fn(&str) -> Vec<Report>,
    there: &dyn Fn(&str, &str, &str) -> Option<String>,
) -> Waiting {
    let all = &sidecar.conversations;
    let mut out = Waiting::default();
    for (manager, o) in all {
        let Some(wait) = o.wait.as_ref().filter(|w| w.armed) else {
            continue;
        };
        let a = reports::assess(manager, wait, sidecar, reg, frozen);
        if a.met {
            if o.asleep.is_some() {
                out.wake.push(manager.clone());
            }
            continue;
        }
        let told = entries(manager);
        for c in a.out() {
            let since = match all.get(&c.id).and_then(|o| o.remote.as_deref()) {
                Some(remote) => there(manager, remote, &c.id),
                None => gone_quiet(&c.id, sidecar, reg, frozen),
            };
            // Its question is in the inbox: the manager knows.
            let Some(since) = since.filter(|_| !a.asks.contains_key(&c.id)) else {
                continue;
            };
            // Both times are RFC3339 in UTC, written by hive.
            let known = |r: &Report| r.is_quiet() && r.child == c.id && r.at >= since;
            if !told.iter().any(known) {
                out.tell.push((manager.clone(), c.id.clone()));
            }
        }
    }
    out.tell.sort();
    out.wake.sort();
    out
}

fn tell_waiting_managers(memory: &Mutex<Memory>) -> Result<()> {
    // The gather is for them only.
    let any = |s: &ConversationSidecar| {
        let mut all = s.conversations.values();
        all.any(|o| o.wait.as_ref().is_some_and(|w| w.armed))
    };
    if !any(&ConversationSidecar::load_strict()?) {
        return Ok(());
    }
    let reg = gather_conversations();
    // After the gather, and strict: a child is only quiet when that was read.
    let (sidecar, frozen) = (
        ConversationSidecar::load_strict()?,
        FrozenState::load_strict()?,
    );
    let entries = |id: &str| {
        let lines = Inbox::of(id).map(|i| i.load()).unwrap_or_default();
        lines.into_iter().flatten().collect()
    };
    let mut todo = waiting(
        &sidecar,
        &reg,
        &frozen,
        &entries,
        &crate::common::relay::quiet_there,
    );
    for (manager, child) in todo.tell {
        if reports::file_quiet(&child)? {
            log(&format!(
                "{} is told that {} sleeps without a report",
                short(&manager),
                short(&child)
            ));
            todo.wake.push(manager);
        }
    }
    todo.wake.sort();
    todo.wake.dedup();
    for manager in todo.wake {
        // One that failed is tried again, but not every minute: its window says why.
        let now = Instant::now();
        let tried = lock(memory).woken.get(&manager).copied();
        if tried.is_some_and(|t| now.duration_since(t) < AGAIN) {
            continue;
        }
        reports::spawn_detached(&["deliver", &manager])?;
        lock(memory).woken.insert(manager, now);
    }
    Ok(())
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
            HashMap::from([(
                format!("c{id}"),
                Seen {
                    used,
                    at,
                    said,
                    shown: false,
                    kept: None,
                },
            )])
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
        // The log says it once, and looks again where someone was since.
        let said = seen(6, WOULD);
        assert_eq!(ids(pick(all.clone(), &said, false, at + AGAIN))[0], "c5");
        assert_eq!(
            ids(pick(all.clone(), &said, true, at + AGAIN))[0],
            "c6",
            "turned on"
        );
        let mut looked_at = said;
        looked_at.get_mut("c6").unwrap().shown = true;
        assert_eq!(ids(pick(all.clone(), &looked_at, false, soon))[0], "c5");
        assert_eq!(
            ids(pick(all.clone(), &looked_at, false, at + AGAIN))[0],
            "c6"
        );
        let mut used = all.clone();
        used[6].last_activity = Some("2026-12-31T03:30:00Z".into());
        assert_eq!(ids(pick(used, &draft, true, soon))[0], "c6");
    }

    #[test]
    fn of_two_records_of_one_conversation_the_later_start_counts() {
        let r = |at: i64| -> claude_sessions::ClaudeSession {
            serde_json::from_value(json!({"pid": 1, "sessionId": "a", "startedAt": at})).unwrap()
        };
        assert_eq!(latest(vec![r(5), r(9)])["a"], 9);
        assert_eq!(latest(vec![r(9), r(5)])["a"], 9);
    }

    #[test]
    fn one_that_was_on_a_screen_is_left_alone_for_ten_minutes() {
        let mut w = Watch::default();
        let mut reg = ConversationRegistry::default();
        reg.conversations.insert("a".into(), idle("a"));
        let started = HashMap::from([("a".to_string(), ms("08:00"))]);
        let on = SleepConfig {
            auto: AutoSleep::On,
            ..Default::default()
        };
        let due = |w: &Watch, at: Instant| w.due_now(&reg, &on, &started, at, now()).len();
        let t = Instant::now();
        assert_eq!(due(&w, t), 1);
        let looks = ClientInfo {
            tty: "t".into(),
            session: "s".into(),
            window_index: "1".into(),
            activity: 0,
            control: false,
            pane_id: "%7".into(),
        };
        w.look(&reg, &[looks], t);
        // It looked away at once.
        w.look(&reg, &[], t + Duration::from_secs(1));
        assert_eq!(due(&w, t + Duration::from_secs(9 * 60)), 0);
        assert_eq!(due(&w, t + Duration::from_secs(11 * 60)), 1);
        // A pass a minute.
        assert!(w.minute_passed(t) && !w.minute_passed(t + Duration::from_secs(59)));
        assert!(w.minute_passed(t + Duration::from_secs(60)));
    }

    /// Its view is read too, and what closes the window of a greeting asks for it.
    #[test]
    fn one_that_sleeps_is_remembered_when_it_was_on_a_screen() {
        let mut w = Watch::default();
        let mut reg = ConversationRegistry::default();
        let mut c = idle("a");
        c.asleep = Some(String::new());
        reg.conversations.insert("a".into(), c);
        let looks = ClientInfo {
            tty: "t".into(),
            session: "s".into(),
            window_index: "1".into(),
            activity: 0,
            control: false,
            pane_id: "%7".into(),
        };
        w.look(&reg, &[looks], Instant::now());
        w.look(&reg, &[], Instant::now());
        assert!(w.screens().ago().contains_key("a"));
        assert!(w.kept_awake(&reg).is_empty());
    }

    fn refused(because: Because, why: &str) -> anyhow::Error {
        asleep::Stays::new("a", because, why).into()
    }

    #[test]
    fn the_lists_say_what_is_in_the_way_and_nothing_of_one_in_use() {
        let says = |e: &anyhow::Error, draft: bool| worth_saying(e, || draft);
        let some = |why: &str, draft| Some((why.to_string(), draft));
        let held = |why: &str| refused(Because::Held, why);
        use crate::common::input_box::{DRAFT, STASHED};
        assert_eq!(
            says(&refused(Because::Draft, DRAFT), false),
            some("unsent draft", true)
        );
        assert_eq!(
            says(&refused(Because::Draft, STASHED), false),
            some("stashed draft (Ctrl+S)", true)
        );
        let wakeup = refused(Because::Work, "a wakeup is scheduled, and it would end");
        assert_eq!(says(&wakeup, false), some("a wakeup is scheduled", false));
        // The box is the last thing checked: what came before must not hide a draft.
        assert_eq!(
            says(&wakeup, true),
            some("a wakeup is scheduled; unsent draft", true)
        );
        assert_eq!(
            says(&held("its screen can't be read"), false),
            some("its screen can't be read", false)
        );
        // It was used or looked at between the list and the look.
        assert_eq!(says(&refused(Because::InUse, "it is working"), true), None);
        assert_eq!(says(&anyhow!("it is on a screen"), true), None);
        assert!(has_work(&wakeup));
        assert!(!has_work(&held("its screen can't be read")));
        assert!(!has_work(&refused(Because::Draft, DRAFT)));
    }

    /// A watch that found a draft in `a` at `t`.
    fn found_a_draft(t: Instant) -> (Watch, ConversationRegistry) {
        let w = Watch::default();
        let mut reg = ConversationRegistry::default();
        reg.conversations.insert("a".into(), idle("a"));
        let kept = Kept {
            why: "unsent draft".into(),
            draft: true,
            work: true,
            at_ms: 7,
        };
        let seen = Seen {
            used: idle("a").last_activity,
            at: t,
            said: String::new(),
            shown: false,
            kept: Some(kept),
        };
        lock(&w.memory).seen.insert("a".into(), seen);
        (w, reg)
    }

    #[test]
    fn the_reason_goes_once_it_is_used_and_the_mark_once_it_is_looked_at() {
        let t = Instant::now();
        let looks = ClientInfo {
            tty: "t".into(),
            session: "s".into(),
            window_index: "1".into(),
            activity: 0,
            control: false,
            pane_id: "%7".into(),
        };
        let (mut w, mut reg) = found_a_draft(t);
        w.look(&reg, &[], t);
        let kept = w.kept_awake(&reg).remove("a").unwrap();
        assert_eq!(
            (&*kept.why, kept.seen_ms, kept.draft, kept.work),
            ("unsent draft", 7, true, true)
        );
        // Looked at: the draft is in front of them, and the details say why it stays awake.
        w.look(&reg, &[looks], t);
        w.look(&reg, &[], t + Duration::from_secs(1));
        let kept = w.kept_awake(&reg).remove("a").unwrap();
        assert_eq!(
            (&*kept.why, kept.draft, kept.work),
            ("unsent draft", false, true)
        );

        let change = |f: &dyn Fn(&mut Conversation)| {
            let (w, mut reg) = found_a_draft(t);
            f(reg.conversations.get_mut("a").unwrap());
            w.kept_awake(&reg).len()
        };
        assert_eq!(change(&|_| {}), 1);
        let used = Some("2026-12-31T12:00:00Z".to_string());
        assert_eq!(change(&|c| c.last_activity = used.clone()), 0);
        assert_eq!(change(&|c| c.pinned = true), 0);
        let works = |c: &mut Conversation| {
            c.status.as_mut().unwrap().status = SessionStatus::Working;
        };
        assert_eq!(change(&works), 0);

        // Turned off, while the dashboard runs.
        let set = |auto| SleepConfig {
            auto,
            ..Default::default()
        };
        let (on, _) = found_a_draft(t);
        assert!(!on.turned_off(&set(AutoSleep::Log)) && !on.kept_awake(&reg).is_empty());
        assert!(on.turned_off(&set(AutoSleep::Off)) && on.kept_awake(&reg).is_empty());

        // It slept or was closed, and is back with another Claude: what was seen is over.
        reg.conversations.get_mut("a").unwrap().asleep = Some(String::new());
        w.look(&reg, &[], t);
        reg.conversations.get_mut("a").unwrap().asleep = None;
        w.look(&reg, &[], t);
        assert!(w.kept_awake(&reg).is_empty());
    }

    #[test]
    fn who_was_on_a_screen_is_told_for_ten_minutes() {
        let w = Watch::default();
        let ago = |m: u64| Instant::now().checked_sub(Duration::from_secs(m * 60));
        let mut shown = lock(&w.memory);
        for (id, at) in [("now", ago(0)), ("nine", ago(9)), ("eleven", ago(11))] {
            // A machine that has just started has no such moment.
            let Some(at) = at else { return };
            shown.shown.insert(id.into(), at);
        }
        drop(shown);
        let told = w.screens().ago();
        assert_eq!(told.len(), 2);
        assert_eq!((told["now"], told["nine"] / 60), (0, 9));
    }

    /// `m` waits for `c`, which sleeps since 11:00; `f` changes that.
    fn waits(f: &dyn Fn(&mut serde_json::Value)) -> Waiting {
        let mut all = json!({
            "m": {"wait": {"mode": "all", "at": "x", "armed": true},
                  "asleep": {"at": "2026-12-31T10:00:00+00:00"}},
            "c": {"reports_to": "m", "asleep": {"at": "2026-12-31T11:00:00+00:00"}},
        });
        f(&mut all);
        let told = all.as_object_mut().unwrap().remove("told");
        let told = told.map(|at| -> Report {
            serde_json::from_value(json!({"from": "c", "at": at, "body": "", "ended": "asleep"}))
                .unwrap()
        });
        let sidecar: ConversationSidecar =
            serde_json::from_value(json!({"conversations": all})).unwrap();
        waiting(
            &sidecar,
            &ConversationRegistry::default(),
            &FrozenState::default(),
            &|_| told.clone().into_iter().collect(),
            &|_, remote, id| {
                (remote == "mini" && id == "c").then(|| "2026-12-31T11:00:00+00:00".into())
            },
        )
    }

    #[test]
    fn a_waiting_manager_is_told_of_a_child_that_no_report_will_come_from() {
        let yes = Waiting {
            tell: vec![("m".into(), "c".into())],
            wake: vec![],
        };
        let no = Waiting::default();
        assert_eq!(waits(&|_| {}), yes);
        // Once for each time it goes to sleep.
        assert_eq!(
            waits(&|v| v["told"] = json!("2026-12-31T11:01:00+00:00")),
            no
        );
        assert_eq!(
            waits(&|v| v["told"] = json!("2026-12-31T09:00:00+00:00")),
            yes
        );
        // On another machine, which says so through the relay.
        let there = |remote: &'static str| {
            waits(&move |v| v["c"] = json!({"reports_to": "m", "remote": remote}))
        };
        assert_eq!(there("mini"), yes);
        assert_eq!(there("other"), no);

        // Nobody waits, or not for children.
        assert_eq!(waits(&|v| v["m"]["wait"]["armed"] = json!(false)), no);
        assert_eq!(waits(&|v| v["m"]["wait"]["mode"] = json!("reply")), no);
        // It runs, or waits itself.
        assert_eq!(
            waits(&|v| {
                v["c"]["asleep"] = json!(null);
                v["c"]["spawned_at"] = json!(Utc::now().to_rfc3339());
            }),
            no
        );
        let itself = json!({"mode": "reply", "at": "x", "armed": true, "msg": "m_12345678"});
        assert_eq!(waits(&|v| v["c"]["wait"] = itself.clone()), no);
    }

    #[test]
    fn a_child_with_a_child_that_still_works_is_not_quiet() {
        let with = |g: serde_json::Value| {
            waits(&move |v| {
                v["g"] = g.clone();
                v["g"]["reports_to"] = json!("c");
            })
        };
        let now = Utc::now().to_rfc3339();
        assert_eq!(with(json!({"spawned_at": now})), Waiting::default());
        // One that is as quiet wakes nobody.
        let quiet = with(json!({"asleep": {"at": "2026-12-31T11:00:00+00:00"}}));
        assert_eq!(quiet.tell, [("m".to_string(), "c".to_string())]);
        assert_eq!(with(json!({"reported_at": now})).tell.len(), 1);
    }

    #[test]
    fn a_manager_that_still_sleeps_though_its_wait_is_met_is_woken() {
        let met = waits(&|v| v["c"]["reported_at"] = json!("2026-12-31T11:30:00+00:00"));
        assert_eq!((met.wake, met.tell), (vec!["m".to_string()], vec![]));
        // Frozen for its wait by an older hive: not this one's to wake.
        let frozen = waits(&|v| {
            v["c"]["reported_at"] = json!("2026-12-31T11:30:00+00:00");
            v["m"]["asleep"] = json!(null);
        });
        assert_eq!(frozen, Waiting::default());
    }
}
