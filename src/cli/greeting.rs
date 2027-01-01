//! `[greeting]` in `config.toml`: a conversation that hive opens once a day in a project, and
//! `hive greeting`, which opens it by hand or goes to it. When one is due, and what is on
//! record about it, is in `common/greeting.rs`; how it all behaves is in `docs/greeting.md`.
//!
//! - **hive only opens it.** What it is told is a file of the project ([`read_prompt`]), which is
//!   read and handed over as a prompt, never run.
//! - **`hive web` runs the passes** ([`Watch`]), once a minute on a thread of its own, as
//!   automatic sleep does.
//! - **What keeps it from being tried** (no such file, a folder Claude doesn't trust) costs no
//!   try: it opens in the minute after that is put right. A start that fails does.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use chrono::{Local, NaiveDate, Utc};

use crate::cli::sleep::{ask_web, shown_lately};
use crate::cli::spawn::{forget, start_fresh, Fresh};
use crate::common::activity::OpenWindowsState;
use crate::common::config::{GreetingConfig, HiveConfig};
use crate::common::conversations::{close_window, gather_conversations, reopen_conversation};
use crate::common::fork::{new_uuid, ForkTarget};
use crate::common::frozen::FrozenState;
use crate::common::greeting::{self, title, Greetings, Lock, Standing, Try};
use crate::common::persistence::append_log;
use crate::common::projects::ProjectRegistry;
use crate::common::registry::{Conversation, ConversationRegistry, ConversationSidecar};
use crate::common::reports::{self, short, Inbox};
use crate::common::tmux;
use crate::common::{asleep, auto_sleep};

const EVERY: Duration = Duration::from_secs(60);
/// A greeting by hand waits this long for one that is being started.
const BY_HAND_WAIT: Duration = Duration::from_secs(60);
/// A Claude without a record of its own counts as opened after this long. Longer than for a
/// wake: nobody waits, and a machine that has just woken is slow.
const STAYS: Duration = Duration::from_secs(20);
/// A longer file is no prompt: an argument has a limit too (128 KB on Linux).
const PROMPT_MAX: u64 = 100 * 1024;
/// How long the view of one that was just put to sleep may take to show up.
const VIEW_WAIT: Duration = Duration::from_secs(5);
const LOG: &str = "greeting.log";

// ── Opening one ─────────────────────────────────────────────────────────────

/// Everything a start needs, checked before anything is written down.
struct Prepared {
    dst: ForkTarget,
    startup: Option<String>,
    told: String,
    /// What can't be told for certain, for the log.
    note: Option<String>,
}

fn prepare(g: &GreetingConfig) -> Result<Prepared> {
    use crate::common::trust::{check, Trust};
    if let Some(problem) = &g.problem {
        bail!("in config.toml, {problem}");
    }
    let registry = ProjectRegistry::load_strict()?;
    let project = registry.projects.get(&g.project).ok_or_else(|| {
        anyhow!(
            "'{}' is not a registered project (`hive project list`)",
            g.project
        )
    })?;
    let dst = ForkTarget::registered(&g.project)?;
    crate::common::foreman::check_folder(&dst.cwd)?;
    let told = read_prompt(Path::new(&dst.cwd), &g.prompt_file)?;
    let profile = dst.env.iter().find(|(k, _)| k == "CLAUDE_CONFIG_DIR");
    let note = match check(Path::new(&dst.cwd), profile.map(|(_, v)| v.as_str())) {
        Trust::Trusted => None,
        Trust::Unknown(why) => Some(format!("whether Claude trusts its folder: {why}")),
        Trust::Untrusted | Trust::Home => bail!(
            "Claude was never told to trust {}, and would stop at that question: open Claude \
             there once and accept",
            dst.cwd
        ),
    };
    Ok(Prepared {
        startup: project.startup_command.clone(),
        dst,
        told,
        note,
    })
}

/// The text of `file` in the project at `root`. Nothing outside of it, also through a link.
fn read_prompt(root: &Path, file: &str) -> Result<String> {
    let real = |p: &Path| p.canonicalize().with_context(|| p.display().to_string());
    let root = real(root)?;
    let path = real(&root.join(file))?;
    if !path.starts_with(&root) {
        bail!("{file} leads out of the project, to {}", path.display());
    }
    let meta = std::fs::metadata(&path)?;
    if !meta.is_file() || meta.len() > PROMPT_MAX {
        bail!("{file} is not a text of at most {} KB", PROMPT_MAX / 1024);
    }
    let text = std::fs::read_to_string(&path).with_context(|| file.to_string())?;
    if text.trim().is_empty() {
        bail!("{file} is empty");
    }
    Ok(text.trim().to_string())
}

/// Its first message. The line before the file's text also keeps Claude from reading a text that
/// starts with `-` as an option.
fn first_message(g: &GreetingConfig, day: NaiveDate, text: &str) -> String {
    format!(
        "[hive greeting] Today is {day}. hive opened this conversation for the daily greeting; \
         no other conversation waits for it. What to do is in this project's {}:\n\n{text}",
        g.prompt_file
    )
}

/// What came of a look at one greeting.
#[derive(Debug, PartialEq)]
enum Outcome {
    /// Opened just now.
    Started(Try),
    /// Not now, or not any more today.
    Not(Standing),
    /// It is due and something has to happen first.
    Held(String),
    /// Another hive has the lock: it is starting one.
    Busy,
}

/// Who wants it opened.
enum By {
    /// A pass: when it is due, and not while it is held ([`held`]). `open`: some conversation
    /// is open here.
    Itself { open: bool },
    /// A person, now: also early, after failed tries, and when the one of today is `gone`.
    Hand { gone: Option<String> },
}

/// Open today's greeting, if it is to be opened. An error: it could not be, and why.
fn open_today(g: &GreetingConfig, by: By) -> Result<Outcome> {
    let now = Local::now();
    let today = now.date_naive();
    let wait = match by {
        By::Itself { .. } => {
            // Most passes end here: nothing is due.
            let stands = greeting::standing(&Greetings::load()?.of(&g.project), g.after, &now);
            if !matches!(stands, Standing::Due | Standing::Unsettled) {
                return Ok(Outcome::Not(stands));
            }
            Duration::ZERO
        }
        By::Hand { .. } => BY_HAND_WAIT,
    };
    let Some(lock) = greeting::lock(wait)? else {
        return Ok(Outcome::Busy);
    };
    // Again, under the lock: another hive may have been first.
    let mut all = Greetings::load()?;
    if all.of_mut(&g.project).look_again(today, runs_or_ran) {
        all.save(&lock)?;
        append_log(
            LOG,
            &format!("{}: a try that an ended hive left was settled", g.project),
        );
    }
    let stands = greeting::standing(&all.of(&g.project), g.after, &now);
    match (&by, &stands) {
        (By::Itself { open }, Standing::Due) => {
            if let Some(why) = held(*open) {
                return Ok(Outcome::Held(why));
            }
        }
        (By::Hand { gone }, Standing::Opened(t)) if gone.as_ref() == Some(&t.id) => {}
        (By::Hand { .. }, s) if !matches!(s, Standing::Opened(_)) => {}
        _ => return Ok(Outcome::Not(stands)),
    }

    let ready = prepare(g)?;
    let id = new_uuid()?;
    // On disk before anything starts: a hive that ends from here on leaves a try behind.
    all.of_mut(&g.project).begin(today, &id, Utc::now());
    all.save(&lock)?;
    let started = start(g, &ready, today, &id);
    all.of_mut(&g.project)
        .settle(&id, started.as_ref().map(|_| ()).map_err(|e| e.to_string()));
    // Not saved: the next look settles it, by whether its Claude is there.
    if let Err(e) = all.save(&lock) {
        append_log(LOG, &format!("{}: {e}", g.project));
    }
    started?;
    let note = ready.note.map(|n| format!(" (not known: {n})"));
    append_log(
        LOG,
        &format!(
            "{}: opened {} as {}{}",
            g.project,
            title(today),
            short(&id),
            note.unwrap_or_default()
        ),
    );
    let record = all.of(&g.project);
    let opened = record.tries.iter().find(|t| t.id == id).cloned();
    opened
        .map(Outcome::Started)
        .ok_or_else(|| anyhow!("{id} is not on record"))
}

/// Is the Claude of a try there? For one that was given up (`failed`) only if it runs: a Claude
/// that ended at once may have left a transcript.
fn runs_or_ran(t: &Try) -> bool {
    use crate::common::process::{build_cmdline_map, parse_resume_id};
    let ran = || crate::common::jsonl::find_jsonl_by_session_id_anywhere(&t.id).is_some();
    // One that is just starting has neither a record nor a transcript.
    let starts = || {
        let all = build_cmdline_map();
        let mine = |c: &String| parse_resume_id(c).as_deref() == Some(&t.id);
        all.values().any(|c| c.contains("claude") && mine(c))
    };
    asleep::running_claude(&t.id).is_some() || starts() || (t.failed.is_none() && ran())
}

/// Start it, and wait until its Claude runs. An error: nothing of it is left.
fn start(g: &GreetingConfig, ready: &Prepared, day: NaiveDate, id: &str) -> Result<()> {
    let pane = start_fresh(Fresh {
        id,
        project: &g.project,
        dst: &ready.dst,
        startup: ready.startup.as_deref(),
        name: &title(day),
        prompt: &first_message(g, day, &ready.told),
        model: &g.model,
        effort: g.effort,
    })?;
    let Err(e) = asleep::wait_for_claude(id, &pane, STAYS) else {
        return Ok(());
    };
    if asleep::running_claude(id).is_some() {
        return Ok(());
    }
    let said = last_lines(&pane);
    // Or a slow shell starts it after all, next to the one of the next try.
    let _ = tmux::command().args(["kill-pane", "-t", &pane]).output();
    forget(id);
    match said {
        Some(said) => bail!("{e}. Its window said: {said}"),
        None => Err(e),
    }
}

/// The end of what `pane` shows, in one short line.
fn last_lines(pane: &str) -> Option<String> {
    let out = tmux::command()
        .args(["capture-pane", "-p", "-t", pane])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let end = lines[lines.len().saturating_sub(3)..].join(" | ");
    let end: String = end.chars().filter(|c| !c.is_control()).collect();
    let skip = end.chars().count().saturating_sub(300);
    Some(end.chars().skip(skip).collect::<String>()).filter(|s| !s.is_empty())
}

// ── The ones before it ──────────────────────────────────────────────────────

/// Close the windows of the greetings before `today`'s that nobody uses: their transcripts
/// stay. `shown`: who was on a screen a moment ago.
fn close_earlier(project: &str, today: NaiveDate, min_idle: Duration, shown: &HashSet<String>) {
    let ids: Vec<String> = match Greetings::load() {
        Ok(all) => all
            .of(project)
            .earlier(today)
            .map(|t| t.id.clone())
            .collect(),
        Err(e) => {
            append_log(LOG, &format!("{project}: no earlier one is closed: {e}"));
            return;
        }
    };
    if ids.is_empty() {
        return;
    }
    let reg = gather_conversations();
    for id in ids {
        let Some(c) = reg.conversations.get(&id) else {
            continue;
        };
        let there = c.placement.is_some() || c.is_asleep();
        if !there || c.is_remote() || c.is_frozen() {
            continue;
        }
        let said = match close_one(c, &reg, min_idle, shown) {
            Ok(()) => "closed".to_string(),
            Err(e) => format!("stays open: {e}"),
        };
        append_log(LOG, &format!("{project}: earlier {} {said}", short(&id)));
    }
}

/// Close `c`, which has a window or sleeps without one. An error says why it stays.
///
/// An idle one is put to sleep first. That ends its Claude by the rules of `hive sleep`, with the
/// last look at its input box, and leaves a window in which nothing can be lost.
fn close_one(
    c: &Conversation,
    reg: &ConversationRegistry,
    min_idle: Duration,
    shown: &HashSet<String>,
) -> Result<()> {
    let id = c.id.as_str();
    if c.pinned {
        bail!("it is pinned");
    }
    let sidecar = ConversationSidecar::load_strict()?;
    let o = sidecar.conversations.get(id);
    if o.is_some_and(|o| o.wait.as_ref().is_some_and(|w| w.armed)) {
        bail!("it sleeps until another conversation answers");
    }
    let children = reports::children_of(id, &sidecar, reg, &FrozenState::load_strict()?);
    if children
        .iter()
        .any(|k| k.standing == reports::Standing::Out)
    {
        bail!("a conversation that it started is still out");
    }
    if shown.contains(id) {
        bail!("it was on a screen a moment ago");
    }
    if Inbox::of(id)?.unannounced() > 0 {
        bail!("a message for it is on its way");
    }
    // Before its Claude is ended, too: a window goes with everything that is in it.
    if let Some(p) = &c.placement {
        alone_in_window(p.pane_id.as_deref())?;
    }
    if c.is_asleep() && c.placement.is_none() {
        return asleep::close_unseen(id);
    }
    if !c.is_asleep() {
        asleep::put_to_sleep_if(id, |c| auto_sleep::left_alone(c, min_idle))?;
    }
    close_view(id)
}

/// An error when a person split the window of `pane`: what runs beside it would be killed too.
fn alone_in_window(pane: Option<&str>) -> Result<()> {
    let count = pane.and_then(|p| tmux::display_message_for_pane(p, "#{window_panes}"));
    match count.as_deref() {
        Some("1") => Ok(()),
        Some(_) => bail!("its window has another pane"),
        None => bail!("its window can't be looked at"),
    }
}

/// Close the window that shows sleeping conversation `id`.
fn close_view(id: &str) -> Result<()> {
    // No wake and no message comes in between.
    let _lock = asleep::locked(id)?;
    let since = Instant::now();
    loop {
        let reg = gather_conversations();
        let c = reg.conversations.get(id);
        let c = c.ok_or_else(|| anyhow!("its transcript is gone"))?;
        if !c.is_asleep() {
            bail!("it was woken");
        }
        if c.pinned {
            bail!("it is pinned");
        }
        if Inbox::of(id)?.unannounced() > 0 {
            bail!("a message for it is on its way");
        }
        if let Some(p) = &c.placement {
            auto_sleep::off_screen(c)?;
            alone_in_window(p.pane_id.as_deref())?;
            return close_window(id, p.pane_id.as_deref());
        }
        if since.elapsed() > VIEW_WAIT {
            bail!("it sleeps, and its window was not found");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

// ── The passes ──────────────────────────────────────────────────────────────

/// Held by the data thread of `hive web`.
pub struct Watch {
    last: Option<Instant>,
    screens: auto_sleep::Screens,
    running: Arc<AtomicBool>,
    /// What the log was told already: what is wrong now is wrong in the next pass too.
    said: Arc<Mutex<HashSet<String>>>,
}

/// Clears the mark also when a pass panics: the next one must not wait for it for ever.
struct Done(Arc<AtomicBool>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Watch {
    pub fn new(screens: auto_sleep::Screens) -> Self {
        Watch {
            last: None,
            screens,
            running: Arc::default(),
            said: Arc::default(),
        }
    }

    /// Called on every refresh; does something once a minute.
    pub fn tick(&mut self, reg: &ConversationRegistry) {
        if !self.is_time(Instant::now()) {
            return;
        }
        // Read each time, so that a change needs no restart. One caught in an edit: later.
        let Some(config) = HiveConfig::load_quiet() else {
            say(
                &self.said,
                "config.toml can't be read, so nothing is opened",
            );
            return;
        };
        if config.greetings.is_empty() {
            return;
        }
        let mut open = asleep::any_open(reg);
        let (screens, said) = (self.screens.clone(), Arc::clone(&self.said));
        let running = Arc::clone(&self.running);
        running.store(true, Ordering::Release);
        std::thread::spawn(move || {
            let _done = Done(running);
            for g in &config.greetings {
                // One that opened is open, for those after it.
                open |= pass(g, open, config.sleep.min_idle(), &screens, &said);
            }
        });
    }

    /// Once a minute, and not while a pass runs.
    fn is_time(&mut self, now: Instant) -> bool {
        let waits = self.last.is_some_and(|t| now.duration_since(t) < EVERY);
        if waits || self.running.load(Ordering::Acquire) {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// One line in the log, once as long as this hive runs.
fn say(said: &Mutex<HashSet<String>>, what: &str) -> bool {
    let new = said
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(what.to_string());
    if new {
        append_log(LOG, what);
    }
    new
}

/// A look at one greeting. True: it was opened.
fn pass(
    g: &GreetingConfig,
    open: bool,
    min_idle: Duration,
    screens: &auto_sleep::Screens,
    said: &Mutex<HashSet<String>>,
) -> bool {
    let today = Local::now().date_naive();
    if let Some(problem) = &g.problem {
        say(
            said,
            &format!("{}: off: in config.toml, {problem}", g.name()),
        );
        return false;
    }
    match open_today(g, By::Itself { open }) {
        Ok(Outcome::Started(_)) => {
            let shown = screens.ago().into_keys().collect();
            close_earlier(&g.project, today, min_idle, &shown);
            return true;
        }
        Ok(Outcome::Held(why)) => drop(say(said, &format!("{}: {today}: {why}", g.project))),
        Ok(Outcome::Not(Standing::GaveUp { tries, why })) => {
            let why = format!("it failed {tries} times and is not tried again today: {why}");
            no_greeting(g, today, &why, said);
        }
        Ok(Outcome::Not(_) | Outcome::Busy) => {}
        Err(e) => {
            // One that is tried again is not news yet.
            let stands = Greetings::load()
                .map(|all| greeting::standing(&all.of(&g.project), g.after, &Local::now()));
            match stands {
                Ok(Standing::Pause { .. }) => {
                    append_log(LOG, &format!("{}: a try failed: {e}", g.project));
                }
                // The next pass says it, with the number of tries.
                Ok(Standing::GaveUp { .. }) => {}
                _ => no_greeting(g, today, &format!("{e:#}"), said),
            }
        }
    }
    false
}

fn held(open: bool) -> Option<String> {
    let listed = || OpenWindowsState::load_strict().map(|s| s.windows.len());
    greeting::held_after_reboot(open, listed())
}

/// There is no greeting today, or not yet: say so in the log, and to the person, once for each
/// reason a day.
fn no_greeting(g: &GreetingConfig, today: NaiveDate, why: &str, said: &Mutex<HashSet<String>>) {
    let new = say(said, &format!("{}: {today}: {why}", g.project));
    if !new {
        return;
    }
    let first = || -> Result<bool> {
        let lock: Option<Lock> = greeting::lock(Duration::from_secs(5))?;
        let lock = lock.ok_or_else(|| anyhow!("busy"))?;
        let mut all = Greetings::load()?;
        let what = format!("{today}: {why}");
        let first = all.of_mut(&g.project).told.replace(what.clone()) != Some(what);
        if first {
            all.save(&lock)?;
        }
        Ok(first)
    };
    // When that can't be written down, a restart of this hive rings again.
    if first().unwrap_or(true) {
        ring(&g.project, &format!("no greeting today: {why}"));
    }
}

/// A notification, unless the project is muted.
fn ring(project: &str, text: &str) {
    use crate::common::persistence::{is_globally_muted, load_muted_projects, load_muted_sessions};
    let registry = ProjectRegistry::load();
    let config = registry.projects.get(project);
    let session = config.map(|c| ProjectRegistry::session_name(project, c));
    let session = session.unwrap_or_else(|| project.to_string());
    if crate::cli::hook::should_notify(
        is_globally_muted(),
        load_muted_projects().contains(project),
        load_muted_sessions().contains(&session),
        false,
    ) {
        crate::daemon::notifier::notify_needs_attention(&session, text);
    }
}

// ── By hand ─────────────────────────────────────────────────────────────────

const HOW: &str = "No greeting is set up. In ~/.hive/config.toml:\n\n    [greeting]\n    \
                   project = \"<a registered project>\"\n    prompt_file = \"docs/greeting.md\"\n";

/// `hive greeting`: go to today's greeting, or open it now.
pub fn run_greeting(project: Option<String>, no_switch: bool) -> Result<()> {
    let config = read_config()?;
    let g = choose(&config.greetings, project.as_deref())?;
    let today = Local::now().date_naive();
    let mut gone = None;
    if let Some(t) = Greetings::load()?.of(&g.project).opened(today) {
        if go_to(t, no_switch)? {
            return Ok(());
        }
        gone = Some(t.id.clone());
    }
    // Before a screen moves: one that a person looks at now is in use. What was on one a moment
    // ago is only in the memory of `hive web`; without an answer, only now counts.
    let mut shown = auto_sleep::on_screens(&gather_conversations());
    shown.extend(
        shown_lately(config.web.port)
            .unwrap_or_default()
            .into_keys(),
    );
    match open_today(g, By::Hand { gone })? {
        Outcome::Started(t) => {
            println!("Opened {} in '{}'", title(t.day), g.project);
            if !go_to(&t, no_switch)? {
                bail!("{} was opened, and its window is gone", title(t.day));
            }
            close_earlier(&g.project, today, config.sleep.min_idle(), &shown);
            Ok(())
        }
        // Another hive was faster.
        Outcome::Not(Standing::Opened(t)) if go_to(&t, no_switch)? => Ok(()),
        Outcome::Not(Standing::Opened(t)) => bail!(
            "another hive opened {}, and its window is gone: run this again",
            title(t.day)
        ),
        Outcome::Busy => bail!("another hive is opening it right now"),
        // A person waits for no hour, no pause and no reboot.
        Outcome::Not(_) | Outcome::Held(_) => bail!("it was not opened"),
    }
}

/// A file that can't be read must not look like one without a greeting.
fn read_config() -> Result<HiveConfig> {
    if HiveConfig::load_quiet().is_none() {
        // This one says what is wrong, and where.
        HiveConfig::load();
        bail!("~/.hive/config.toml can't be read");
    }
    Ok(HiveConfig::load())
}

fn choose<'a>(all: &'a [GreetingConfig], project: Option<&str>) -> Result<&'a GreetingConfig> {
    let names = || {
        let names: Vec<&str> = all.iter().map(|g| g.name()).collect();
        names.join(", ")
    };
    match (project, all) {
        (_, []) => bail!("{HOW}"),
        (None, [one]) => Ok(one),
        (None, _) => bail!(
            "there are several greetings, so name its project: {}",
            names()
        ),
        (Some(p), _) => all
            .iter()
            .find(|g| g.project == p)
            .ok_or_else(|| anyhow!("no greeting is set up for '{p}', only for: {}", names())),
    }
}

/// Bring the conversation of `t` to the front, in a window again when it has none, which only
/// a person who goes there gets: a window that opens becomes its session's current one. False:
/// there is no such conversation any more.
fn go_to(t: &Try, no_switch: bool) -> Result<bool> {
    let reg = gather_conversations();
    let Some(c) = reg.conversations.get(&t.id) else {
        return Ok(false);
    };
    let (session, pane) = match &c.placement {
        Some(p) => (p.session_name.clone(), p.pane_id.clone()),
        None if no_switch => {
            println!(
                "{} ({}) was closed: without --no-switch it is opened again",
                title(t.day),
                short(&t.id)
            );
            return Ok(true);
        }
        None => (reopen_conversation(c, None)?, None),
    };
    println!("{} ({}) is in '{session}'", title(t.day), short(&t.id));
    if no_switch {
        return Ok(true);
    }
    crate::common::persistence::unskip_session(&session);
    // One that was reopened is its session's current window.
    let pane = pane.unwrap_or_else(|| tmux::exact_active_pane(&session));
    if let Err(why) = crate::cli::new::show(&pane) {
        eprintln!("It runs in '{session}', but {why}");
    }
    Ok(true)
}

/// `hive greeting --dry-run`: when the next one is due, and why there is none yet.
pub fn run_dry_run(project: Option<String>) -> Result<()> {
    let config = read_config()?;
    if config.greetings.is_empty() {
        println!("{HOW}");
        return Ok(());
    }
    let chosen: Vec<&GreetingConfig> = match &project {
        Some(p) => vec![choose(&config.greetings, Some(p))?],
        None => config.greetings.iter().collect(),
    };
    let all = Greetings::load()?;
    let held = held(asleep::any_open(&gather_conversations()));
    let now = Local::now();
    for g in chosen {
        let cannot = prepare(g).err().map(|e| format!("{e:#}"));
        let stands = greeting::standing(&all.of(&g.project), g.after, &now);
        println!("{}", g.name());
        for line in explain(g, &stands, now.date_naive(), cannot, held.clone()) {
            println!("  {line}");
        }
    }
    // An older one that still runs answers without that word.
    if ask_web(config.web.port).is_none_or(|a| a["greetings"] != true) {
        println!(
            "Nothing opens by itself now: no `hive web` of this version answers on port {}.",
            config.web.port
        );
    }
    println!("What was opened or failed is in ~/.hive/cache/{LOG}.");
    Ok(())
}

/// Where one stands, in lines for a person. `cannot`: why a start would fail now.
fn explain(
    g: &GreetingConfig,
    stands: &Standing,
    today: NaiveDate,
    cannot: Option<String>,
    held: Option<String>,
) -> Vec<String> {
    if let Some(problem) = &g.problem {
        return vec![format!("off: in config.toml, {problem}")];
    }
    let at = g.after.format("%H:%M");
    let next = |day: NaiveDate| format!("the next one is due {day} at {at}");
    // One that is on record for tomorrow (a flight west) is that day's.
    let last = match stands {
        Standing::Opened(t) => t.day.max(today),
        _ => today,
    };
    let tomorrow = next(last.succ_opt().unwrap_or(last));
    let mut lines = match stands {
        Standing::Early => vec![next(today)],
        Standing::Opened(t) => vec![
            format!("{} was opened ({})", title(t.day), short(&t.id)),
            tomorrow,
        ],
        Standing::Due => vec![match (&cannot, &held) {
            (None, None) => "due now: it opens within a minute".to_string(),
            (None, Some(why)) => format!("due, but {why}"),
            (Some(_), _) => "due, but it can't be opened".to_string(),
        }],
        Standing::Unsettled => vec!["it is being opened".to_string()],
        Standing::Pause { minutes, why } => vec![
            format!("a try failed: {why}"),
            format!("the next try comes in {minutes}m"),
        ],
        Standing::GaveUp { tries, why } => vec![
            format!("it failed {tries} times today: {why}"),
            format!("not tried again by itself today (`hive greeting` does); {tomorrow}"),
        ],
    };
    if let Some(why) = cannot {
        lines.push(format!("it can't be opened as things are: {why}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_up(project: &str) -> GreetingConfig {
        let text =
            format!("[greeting]\nproject = \"{project}\"\nprompt_file = \"docs/greeting.md\"");
        let mut c: HiveConfig = toml::from_str(&text).unwrap();
        c.greetings.remove(0)
    }

    fn day(d: &str) -> NaiveDate {
        d.parse().unwrap()
    }

    #[test]
    fn a_look_comes_once_a_minute_and_never_beside_another() {
        let mut w = Watch::new(auto_sleep::Watch::default().screens());
        let t = Instant::now();
        let at = |s| t + Duration::from_secs(s);
        assert!(w.is_time(t) && !w.is_time(at(59)) && w.is_time(at(60)));
        w.running.store(true, Ordering::Release);
        assert!(!w.is_time(at(200)));
        // A pass that panics must not stop the ones after it.
        let done = Done(Arc::clone(&w.running));
        let pass = std::thread::spawn(move || {
            let _done = done;
            panic!("a pass that fails");
        });
        assert!(pass.join().is_err());
        assert!(w.is_time(at(201)));
    }

    #[test]
    fn the_log_is_told_once() {
        let said = Mutex::default();
        assert!(say(&said, "a") && !say(&said, "a") && say(&said, "b"));
    }

    #[test]
    fn the_prompt_is_a_text_of_the_project_and_nothing_else() {
        let root = std::env::temp_dir().join(format!("hive-greeting-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proj = root.join("proj");
        std::fs::create_dir_all(proj.join("docs")).unwrap();
        let put = |name: &str, text: &[u8]| std::fs::write(proj.join(name), text).unwrap();
        put("good.md", b"\n- say hello\n\n");
        put("binary", &[0xff, 0xfe, 0x00]);
        put("empty.md", b" \n");
        put("most.md", &vec![b'a'; PROMPT_MAX as usize]);
        put("long.md", &vec![b'a'; PROMPT_MAX as usize + 1]);
        std::fs::write(root.join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(root.join("secret"), proj.join("link.md")).unwrap();
        let read = |name: &str| read_prompt(&proj, name).map_err(|e| format!("{e:#}"));
        assert_eq!(read("good.md").unwrap(), "- say hello");
        assert!(read("most.md").is_ok());
        for (name, why) in [
            ("docs", "not a text"),
            ("long.md", "100 KB"),
            ("binary", "UTF-8"),
            ("empty.md", "is empty"),
            ("none.md", "none.md"),
            ("link.md", "leads out of the project"),
            ("../secret", "leads out of the project"),
        ] {
            let said = read(name).unwrap_err();
            assert!(said.contains(why), "{name}: {said}");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn its_first_message_has_the_date_and_cannot_be_taken_for_an_option() {
        let said = first_message(&set_up("p"), day("2027-01-02"), "--version");
        assert!(said.starts_with("[hive greeting] Today is 2027-01-02."));
        assert!(said.ends_with("docs/greeting.md:\n\n--version"));
    }

    #[test]
    fn of_several_one_is_named() {
        let both = [set_up("a"), set_up("b")];
        assert_eq!(choose(&both[..1], None).unwrap().project, "a");
        assert_eq!(choose(&both, Some("b")).unwrap().project, "b");
        let said = |p| choose(&both, p).unwrap_err().to_string();
        assert!(said(None).contains("a, b") && said(Some("c")).contains("'c'"));
        assert!(choose(&[], None)
            .unwrap_err()
            .to_string()
            .contains("[greeting]"));
    }

    #[test]
    fn a_dry_run_says_when_the_next_one_comes_and_why_there_is_none() {
        let today = day("2027-01-02");
        let g = set_up("p");
        let says = |s: &Standing, cannot: Option<&str>, held: Option<&str>| {
            let own = |t: &str| t.to_string();
            explain(&g, s, today, cannot.map(own), held.map(own)).join("\n")
        };
        assert!(says(&Standing::Early, None, None).contains("due 2027-01-02 at 05:00"));
        assert!(says(&Standing::Due, None, None).contains("within a minute"));
        assert!(says(&Standing::Due, None, Some("`R` first")).contains("`R` first"));
        let cannot = says(&Standing::Due, Some("no file"), Some("`R` first"));
        assert!(cannot.contains("no file") && !cannot.contains("within a minute"));
        let opened = |d: &str| {
            Standing::Opened(Try {
                day: day(d),
                id: "aaaaaaaa-0000".into(),
                at: String::new(),
                opened: true,
                failed: None,
            })
        };
        assert!(says(&opened("2027-01-02"), None, None).contains("due 2027-01-03"));
        // After a flight west.
        assert!(says(&opened("2027-01-03"), None, None).contains("due 2027-01-04"));
        let over = Standing::GaveUp {
            tries: 3,
            why: "no claude".into(),
        };
        let over = says(&over, None, None);
        assert!(over.contains("no claude") && over.contains("due 2027-01-03"));
        let mut off = g.clone();
        off.problem = Some("after = 5".into());
        let off = explain(&off, &Standing::Due, today, None, None);
        assert_eq!(off, ["off: in config.toml, after = 5"]);
    }
}
