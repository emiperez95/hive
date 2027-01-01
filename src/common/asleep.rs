//! `hive sleep`: end an idle Claude and keep its window, which then shows a quick view of
//! the conversation (`cli/sleep_view.rs`); Enter there, or a message, loads Claude again.
//!
//! - **What says that a conversation sleeps** is its overlay (`asleep`), written before Claude
//!   is ended. Where it is shown is the pane whose process tree runs `hive sleep-view <id>`.
//!   No pane id is kept: after a reboot it would name another pane.
//! - **One lock** (`Inbox::wake_lock`) is held around going to sleep and waking, the one a
//!   freeze by `hive wait` and a message's delivery take. A wake keeps it until its Claude is
//!   seen running, so a second one finds that and starts nothing.
//! - **`hive wait` sleeps too.** Its wait then decides which messages wake it
//!   (`reports::wake_if_due`); any message wakes the others.
//! - **`respawn-pane` does both changes**, in the window: the pane, its place and its name
//!   stay. Its command ends in a shell, so a view that crashes leaves no dead tab.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};

use crate::common::claude_sessions::{self, ClaudeSessionStatus};
use crate::common::conversations::gather_conversations;
use crate::common::debug::debug_log;
use crate::common::process::{
    build_children_map, build_cmdline_map, collect_descendants, find_on_path, is_uuidish,
    parse_attach_id, parse_resume_id,
};
use crate::common::registry::{Conversation, ConversationRegistry, ConversationSidecar};
use crate::common::reports::{short, Inbox, InboxLock};
use crate::common::tmux::{self, display_message_for_pane, sh_quote};
use crate::common::{foreman, frozen, jsonl};

/// The hidden subcommand that draws the view. What a window is told by.
pub const VIEW_COMMAND: &str = "sleep-view";

/// How long a Claude may take to end, before it is told to, and then made to.
const END_WAIT: Duration = Duration::from_secs(5);
/// How long a started Claude may take to show up as a process: a shell that is slow to start.
const START_WAIT: Duration = Duration::from_secs(30);

/// A Claude without a record of its own counts as running after this long.
const STAYS: Duration = Duration::from_secs(3);

/// A sleeping conversation, on its overlay (`ConversationOverlay::asleep`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Asleep {
    /// Since when (RFC3339).
    #[serde(default)]
    pub at: String,
    /// The tmux session its window was in: where it comes back when no project claims its
    /// directory, and what ends the sleep when that session is killed.
    #[serde(default)]
    pub session_name: String,
    /// The conversation's directory: nothing that is deleted by itself may take it away.
    #[serde(default)]
    pub cwd: String,
    /// The profile it ran under (`CLAUDE_CONFIG_DIR`; none = the default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    /// The effort of its last turn. Claude brings back the model and the permission mode by
    /// itself, not this. One that hive recorded when it started the conversation goes first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

// ── The view's process ──────────────────────────────────────────────────────

/// The conversation that a process shows, from its argv: `<path>/hive sleep-view <id>`. The
/// shell around it has the same words in its own argv, and more after them. A Claude has them
/// at its end when its prompt does: then another program's name stands before that path.
pub fn view_id(cmd: &str) -> Option<String> {
    let (program, id) = cmd.rsplit_once(&format!(" {VIEW_COMMAND} "))?;
    let hive = program.rsplit('/').next() == Some("hive") && !program.contains(" /");
    (hive && is_uuidish(id)).then(|| id.to_string())
}

/// The program to run hive with. The view outlives the hive that started it: a worktree's
/// build that is deleted leaves the installed one.
pub fn hive_program() -> PathBuf {
    std::env::current_exe()
        .ok()
        .filter(|p| p.exists())
        .or_else(|| find_on_path("hive"))
        .unwrap_or_else(|| "hive".into())
}

/// What the pane runs: the view, then a word on what is left when it ended by itself, then a
/// shell. tmux gives it to the user's shell.
fn view_command(id: &str) -> String {
    let view = format!(
        "{} {VIEW_COMMAND} {}",
        sh_quote(&hive_program().to_string_lossy()),
        sh_quote(id)
    );
    format!("{view}; {view} --ended; {SHELL}")
}

/// tmux sets `$SHELL` in a pane to its `default-shell`.
const SHELL: &str = "exec \"$SHELL\" -l";

/// The command that makes a pane a plain shell again. Given in full: without one,
/// `respawn-pane` runs what the pane was started with, which is the view.
fn shell_command(pane: &str) -> String {
    display_message_for_pane(pane, "#{default-command}").unwrap_or_else(|| SHELL.into())
}

/// Has `id` no Claude to type into, because it sleeps or is just being woken? What is typed
/// then goes to the view or to a shell. Asked right before; the processes are only listed for
/// one on record.
pub fn has_no_claude(id: &str) -> bool {
    match ConversationSidecar::load_strict() {
        Ok(s) => {
            let o = s.conversations.get(id);
            o.is_some_and(|o| o.asleep.is_some()) && running_claude(id).is_none()
        }
        // No record to go by: the window itself says it.
        Err(_) => pane_of_view(id).is_ok_and(|p| p.is_some()),
    }
}

/// The process that runs `id`, by Claude's own record of it.
pub fn running_claude(id: &str) -> Option<u32> {
    let mut records = claude_sessions::load_all();
    records.retain(|r| r.session_id.as_deref() == Some(id));
    if records.is_empty() {
        return None;
    }
    // The pid of a record left behind may be another program's by now.
    let cmdlines = build_cmdline_map();
    let claude = |pid: &u32| cmdlines.get(pid).is_some_and(|c| c.contains("claude"));
    records.iter().map(|r| r.pid).find(claude)
}

/// The pane that shows the view of `id` now. An error is not "none".
fn pane_of_view(id: &str) -> Result<Option<String>> {
    let cmdlines = build_cmdline_map();
    let children = build_children_map();
    // This process is in both.
    if cmdlines.is_empty() || children.is_empty() {
        bail!("the running processes can't be listed");
    }
    let sessions = tmux::get_tmux_sessions_checked()?;
    let panes = sessions
        .iter()
        .flat_map(|s| &s.windows)
        .flat_map(|w| &w.panes);
    let mut shown = panes.filter(|p| {
        let mut pids = vec![p.pid];
        collect_descendants(&children, p.pid, &mut pids);
        pids.iter()
            .filter_map(|pid| cmdlines.get(pid))
            .any(|cmd| view_id(cmd).as_deref() == Some(id))
    });
    Ok(shown.next().map(|p| p.id.clone()))
}

// ── Going to sleep ──────────────────────────────────────────────────────────

/// A conversation that may be put to sleep, and what that needs.
struct Ready {
    pane: String,
    cwd: String,
    title: Option<String>,
    claude: u32,
    asleep: Asleep,
}

/// The lock that going to sleep and waking are done under. Without it two of them could start
/// two Claudes, so one that can't be taken stops them.
pub fn locked(id: &str) -> Result<InboxLock> {
    Inbox::of(id)?.wake_lock().ok_or_else(|| {
        anyhow!(
            "the lock of {} can't be taken (~/.hive/cache/inbox): nothing was done",
            short(id)
        )
    })
}

/// Why a conversation stays awake, as an error.
#[derive(Debug, Clone, PartialEq)]
pub struct Stays {
    id: String,
    pub because: Because,
    pub why: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Because {
    /// Something goes on in it, or comes for it right now: that is normal.
    InUse,
    /// A message was typed and not sent.
    Draft,
    /// Something it is known to have running would end: background work, a wakeup, a Monitor.
    Work,
    /// Something else would be lost, or can't be told for certain.
    Held,
}

impl Stays {
    pub fn new(id: &str, because: Because, why: impl Into<String>) -> Self {
        Stays {
            id: short(id).to_string(),
            because,
            why: why.into(),
        }
    }
}

impl std::fmt::Display for Stays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} stays awake: {}", self.id, self.why)
    }
}

impl std::error::Error for Stays {}

/// Put conversation `id` to sleep. An error says why it stays awake, and then nothing was
/// done to it.
pub fn put_to_sleep(id: &str) -> Result<()> {
    put_to_sleep_if(id, |_| Ok(()))
}

/// [`put_to_sleep`], if `still` agrees with the conversation as it is now: asked under the lock,
/// on a fresh look, after everything else.
pub fn put_to_sleep_if(id: &str, still: impl FnOnce(&Conversation) -> Result<()>) -> Result<()> {
    let _lock = locked(id)?;
    let reg = gather_conversations();
    let ready = may_sleep(id, &reg)?;
    if let Some(c) = reg.conversations.get(id) {
        still(c)?;
    }
    end_claude(id, ready, false)
}

/// [`put_to_sleep`] for a caller that holds [`locked`] and gathered under it: the end of a
/// turn that ran `hive wait`, whose wait is on record. A message does not stop this one,
/// since the wait says which of them wake it.
pub fn put_to_sleep_waiting(id: &str, reg: &ConversationRegistry) -> Result<()> {
    end_claude(id, ready(id, reg)?, true)
}

/// Could `id` be put to sleep now? An error says what is in the way. Does nothing to it.
pub fn check(id: &str, reg: &ConversationRegistry) -> Result<()> {
    may_sleep(id, reg).map(drop)
}

fn may_sleep(id: &str, reg: &ConversationRegistry) -> Result<Ready> {
    let ready = ready(id, reg)?;
    if Inbox::of(id)?.unannounced() > 0 {
        bail!(Stays::new(
            id,
            Because::InUse,
            "a message for it is on its way"
        ));
    }
    Ok(ready)
}

/// `waits`: the wait on record is what it sleeps for. Any other is left over from one before.
fn end_claude(id: &str, ready: Ready, waits: bool) -> Result<()> {
    // Before Claude goes: whatever happens from here on, the conversation is on record.
    let record = ready.asleep.clone();
    ConversationSidecar::edit(id, |o| {
        o.asleep = Some(record);
        if !waits {
            o.wait = None;
        }
    })?;
    // Again, as the last thing before: the gather above took a moment.
    let ended = still_quiet(id, &ready).and_then(|()| {
        name_window(&ready);
        respawn(
            &ready.pane,
            &ready.cwd,
            ready.asleep.config_dir.as_deref(),
            &view_command(id),
            None,
        )
        .map_err(|e| Stays::new(id, Because::Held, e.to_string()).into())
    });
    if let Err(e) = ended {
        // Left behind, the record says nothing while its Claude runs.
        let _ = forget(id);
        return Err(e);
    }
    end_process(ready.claude);
    // Its hook, on a prompt sent in that same moment, takes the record away.
    // No error: it sleeps by now, and its window says so without the record.
    let record = ready.asleep.clone();
    let kept = ConversationSidecar::edit(id, |o| {
        o.asleep.get_or_insert(record);
    });
    if let Err(e) = kept {
        debug_log(&format!("asleep {id}: not on record: {e}"));
    }
    crate::common::activity::log_window_sleep(id, &ready.asleep.session_name);
    Ok(())
}

/// Every condition for going to sleep. The reason of a refusal names what would be lost.
fn ready(id: &str, reg: &ConversationRegistry) -> Result<Ready> {
    let stays = |why: &str| anyhow::Error::from(Stays::new(id, Because::Held, why));
    let c = reg
        .conversations
        .get(id)
        .ok_or_else(|| anyhow!("no conversation '{id}' that hive can see"))?;
    if let Some(host) = &c.host {
        bail!(
            "{} runs on {host}, not here: `hive sleep` it there",
            short(id)
        );
    }
    foreman::check(id)?;
    if c.is_asleep() {
        bail!("{} is asleep already", short(id));
    }
    let p = c
        .placement
        .as_ref()
        .ok_or_else(|| anyhow!("{} isn't running in a tmux window here", short(id)))?;
    let pane = p
        .pane_id
        .clone()
        .ok_or_else(|| stays("its pane is not known"))?;
    if reg.unwritten.contains(id) {
        return Err(stays(
            "it has no transcript yet, so nothing would bring it back",
        ));
    }

    let pids = pane_pids(&pane)?;
    let cmdlines = build_cmdline_map();
    if pids
        .iter()
        .filter_map(|pid| cmdlines.get(pid))
        .any(|cmd| parse_attach_id(cmd).is_some())
    {
        return Err(stays("its window only shows a background session"));
    }
    let mut records = claude_sessions::load_all();
    records.retain(|r| pids.contains(&r.pid));
    let [record] = &records[..] else {
        return Err(stays("Claude's own record of it can't be told for certain"));
    };
    if record.session_id.as_deref() != Some(id) {
        return Err(stays("its window runs another conversation now"));
    }
    quiet(record.status).map_err(|(because, why)| Stays::new(id, because, why))?;

    let of_session = frozen::capture_config_dir(&p.session_name);
    let config_dir = frozen::transcript_profile(id, of_session.clone()).unwrap_or(of_session);
    let transcript = jsonl::transcripts_of(id)
        .into_iter()
        .find(|p| crate::common::fork::config_dir_of(p) == config_dir)
        .ok_or_else(|| stays("its transcript was not found, so nothing would bring it back"))?;
    let started = record
        .started_at
        .ok_or_else(|| stays("when its Claude started is not known, nor what it has running"))?;
    let now = chrono::Utc::now();
    match crate::common::run_work::alive(&transcript, started, now.timestamp_millis()) {
        Ok(None) => {}
        Ok(Some(found)) => {
            let why = format!("{}, and it would end", found.what);
            let because = if found.sure {
                Because::Work
            } else {
                Because::Held
            };
            return Err(Stays::new(id, because, why).into());
        }
        Err(e) => return Err(stays(&format!("what it has running can't be read: {e}"))),
    }
    let ready = Ready {
        pane,
        cwd: c.cwd.clone(),
        title: c.title.clone(),
        claude: record.pid,
        asleep: Asleep {
            at: now.to_rfc3339(),
            session_name: p.session_name.clone(),
            cwd: c.cwd.clone(),
            config_dir,
            effort: last_effort(&transcript),
        },
    };
    // tmux opens the pane in $HOME, without a word, when its directory is gone.
    if !Path::new(&ready.cwd).is_dir() {
        return Err(stays(&format!("its folder {} is gone", ready.cwd)));
    }
    box_empty(&ready.pane).map_err(|(because, why)| Stays::new(id, because, why))?;
    Ok(ready)
}

/// Only Claude's own `idle` will do.
fn quiet(status: Option<ClaudeSessionStatus>) -> std::result::Result<(), (Because, String)> {
    let (because, why) = match status {
        Some(ClaudeSessionStatus::Idle) => return Ok(()),
        Some(ClaudeSessionStatus::Busy) => (Because::InUse, "it is working"),
        Some(ClaudeSessionStatus::Waiting) => (Because::InUse, "it waits for an answer from you"),
        Some(ClaudeSessionStatus::Shell) => (
            Because::Work,
            "it has work running in the background, and it would end",
        ),
        None => (Because::Held, "what it is doing is not known for certain"),
    };
    Err((because, why.to_string()))
}

/// Was a message typed in `c`'s window and not sent? One look at its screen.
pub fn holds_draft(c: &Conversation) -> bool {
    let pane = c.placement.as_ref().and_then(|p| p.pane_id.as_deref());
    pane.is_some_and(|p| matches!(box_empty(p), Err((Because::Draft, _))))
}

fn box_empty(pane: &str) -> std::result::Result<(), (Because, String)> {
    use crate::common::input_box::{check_empty, DRAFT, STASHED};
    let out = tmux::command()
        .args(["capture-pane", "-e", "-p", "-t", pane])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .ok_or((Because::Held, "its screen can't be read".to_string()))?;
    check_empty(&String::from_utf8_lossy(&out.stdout)).map_err(|why| {
        let draft = why == DRAFT || why == STASHED;
        let because = if draft { Because::Draft } else { Because::Held };
        (because, why)
    })
}

fn still_quiet(id: &str, r: &Ready) -> Result<()> {
    let status = claude_sessions::for_pid(r.claude).and_then(|c| c.status);
    quiet(status)
        .and_then(|()| box_empty(&r.pane))
        .map_err(|(because, why)| Stays::new(id, because, why).into())
}

/// The effort Claude wrote on its last reply.
fn last_effort(transcript: &Path) -> Option<String> {
    jsonl::read_last_lines(transcript, 200)
        .iter()
        .filter(|l| l.contains("\"effort\""))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "assistant" && v["isSidechain"] != true)
        .find_map(|v| Some(v["effort"].as_str()?.to_string()))
        .filter(|e| matches!(e.as_str(), "low" | "medium" | "high" | "xhigh" | "max"))
}

/// Name the window after the conversation when tmux names it after its program: that is `hive`
/// from here on.
fn name_window(r: &Ready) {
    let automatic =
        display_message_for_pane(&r.pane, "#{automatic-rename}").as_deref() == Some("1");
    if let (true, Some(name)) = (
        automatic,
        r.title.as_deref().and_then(tmux::window_name_arg),
    ) {
        let _ = tmux::command()
            .args(["rename-window", "-t", &r.pane, "--", &name])
            .output();
    }
}

/// End what runs in `pane` and run `command` there instead; then type `keys` and Enter into
/// it. One tmux command, so nothing a person types can land in between.
fn respawn(
    pane: &str,
    cwd: &str,
    config_dir: Option<&str>,
    command: &str,
    keys: Option<&str>,
) -> Result<()> {
    let mut c = tmux::command();
    c.args(["respawn-pane", "-k", "-t", pane, "-c", cwd]);
    if let Some(dir) = config_dir {
        c.arg("-e").arg(format!("CLAUDE_CONFIG_DIR={dir}"));
    }
    c.arg(command);
    if let Some(keys) = keys {
        c.args([";", "send-keys", "-t", pane, keys, "Enter"]);
    }
    let out = c.output()?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        bail!("tmux did not change its window: {}", why.trim());
    }
    Ok(())
}

/// The pane's process and everything below it.
fn pane_pids(pane: &str) -> Result<Vec<u32>> {
    let root: u32 = display_message_for_pane(pane, "#{pane_pid}")
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| anyhow!("pane {pane} is gone"))?;
    let mut pids = vec![root];
    collect_descendants(&build_children_map(), root, &mut pids);
    Ok(pids)
}

fn runs(pid: u32) -> bool {
    // SAFETY: signal 0 is sent to nobody.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Wait until Claude `pid`, whose terminal is gone, has ended: it still writes its last lines
/// to the transcript (0.45 s with 2.1.358). One that stays would be a second Claude on that
/// file after a wake.
fn end_process(pid: u32) {
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let start = Instant::now();
        while start.elapsed() < END_WAIT {
            if !runs(pid) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        debug_log(&format!(
            "sleep: claude {pid} is still there: signal {signal}"
        ));
        // SAFETY: seen running without a break since it was found under our pane.
        unsafe { libc::kill(pid as i32, signal) };
    }
}

// ── Waking ──────────────────────────────────────────────────────────────────

/// What a wake found, and where the conversation runs.
#[derive(Debug, PartialEq, Eq)]
pub enum Woken {
    Started {
        session: String,
    },
    /// Another wake, or a person, was first.
    WasAwake {
        session: String,
        window: String,
    },
}

impl Woken {
    pub fn session(&self) -> &str {
        match self {
            Woken::Started { session } | Woken::WasAwake { session, .. } => session,
        }
    }
}

/// Load Claude for sleeping conversation `id`, in the window of its view. No tmux client is
/// moved. An error says why it still sleeps, or that it isn't asleep, or that it runs and
/// only the record of its sleep couldn't be removed.
pub fn wake(id: &str) -> Result<Woken> {
    let _lock = locked(id)?;
    wake_locked(id, &gather_conversations())
}

/// [`wake`] for a caller that holds [`Inbox::wake_lock`], and gathered under it.
pub fn wake_locked(id: &str, reg: &ConversationRegistry) -> Result<Woken> {
    foreman::check(id)?;
    // Strict: a wake that can't take its record away would start a second Claude next time.
    let sidecar = ConversationSidecar::load_strict()?;
    let overlay = sidecar.conversations.get(id);
    let c = reg
        .conversations
        .get(id)
        .ok_or_else(|| anyhow!("the transcript of {} is gone", short(id)))?;
    if !c.is_asleep() {
        let Some(p) = &c.placement else {
            bail!("{} is not asleep", short(id));
        };
        // It says nothing while a Claude runs, and its hook tries again.
        let _ = forget(id);
        return Ok(Woken::WasAwake {
            session: p.session_name.clone(),
            window: p.window_index.clone(),
        });
    }
    let asleep = overlay.and_then(|o| o.asleep.clone()).unwrap_or_default();
    can_start(id, c)?;

    let mut startup = format!("claude{}", crate::common::registry::tier_flags(overlay));
    let recorded = overlay.is_some_and(|o| o.effort.is_some());
    if let Some(e) = asleep.effort.as_deref().filter(|_| !recorded) {
        startup.push_str(&format!(" --effort {}", sh_quote(e)));
    }
    startup.push_str(&format!(" --resume {id}"));

    let config_dir = config_dir_of(&asleep, c);
    let view = c
        .placement
        .as_ref()
        .and_then(|p| Some((p, p.pane_id.clone()?)));
    let (session, pane) = match view {
        Some((p, pane)) => {
            let typed = with_profile(&startup, config_dir.as_deref(), &p.session_name);
            let shell = shell_command(&pane);
            respawn(&pane, &c.cwd, config_dir.as_deref(), &shell, Some(&typed))?;
            (p.session_name.clone(), pane)
        }
        None => {
            let session = home_session(&asleep, c)?;
            let pane = open_window(&session, c, config_dir.as_deref(), None, true)?;
            let typed = with_profile(&startup, config_dir.as_deref(), &session);
            let sent = tmux::command()
                .args(["send-keys", "-t", &pane, &typed, "Enter"])
                .output()
                .is_ok_and(|o| o.status.success());
            if !sent {
                bail!("a window was opened in '{session}', but nothing could be typed there");
            }
            (session, pane)
        }
    };
    if let Err(e) = wait_for_claude(id, &pane, STAYS) {
        // A shell slower than that may still start it: then what waits is announced.
        crate::common::reports::deliver_after_reopen(id);
        bail!(
            "{e}, so {} still counts as asleep: its window says why",
            short(id)
        );
    }

    let recorded = ConversationSidecar::edit(id, |o| {
        o.asleep = None;
        // Running again ends a `hive wait`, as a thaw does.
        o.wait = None;
        o.return_to_now();
    });
    crate::common::activity::log_window_wake(id, &session);
    // What arrived meanwhile is announced once Claude is up.
    crate::common::reports::deliver_after_reopen(id);
    recorded.map_err(|e| {
        anyhow!("the conversation runs again in '{session}', but that wasn't recorded: {e}")
    })?;
    Ok(Woken::Started { session })
}

/// Must a message leave sleeping `id` alone for now? Yes while nothing is open here and it has
/// no window, which is how a reboot leaves things: `open-windows.json` is then the list of what
/// to reopen, and one Claude started on its own would replace that list by itself. The message
/// is delivered when its view is back ([`open_view`]).
pub fn held_after_reboot(id: &str, reg: &ConversationRegistry) -> bool {
    reg.conversations.contains_key(id) && !any_open(reg)
}

/// Has some conversation a window on this machine?
pub fn any_open(reg: &ConversationRegistry) -> bool {
    let open = |c: &Conversation| c.placement.is_some() && !c.is_remote();
    reg.conversations.values().any(open)
}

/// Refuse to start a Claude that can't run, or would be the second one on this transcript.
fn can_start(id: &str, c: &Conversation) -> Result<()> {
    foreman::check_folder(&c.cwd)?;
    if !Path::new(&c.cwd).is_dir() {
        bail!("{} still sleeps: its folder {} is gone", short(id), c.cwd);
    }
    if let Some(pid) = running_claude(id) {
        bail!("{} still runs in process {pid}", short(id));
    }
    Ok(())
}

fn config_dir_of(asleep: &Asleep, c: &Conversation) -> Option<String> {
    if asleep.at.is_empty() {
        return c.auth_config_dir.clone();
    }
    asleep.config_dir.clone()
}

/// `startup`, made to run under the default profile where the session has another one.
pub fn with_profile(startup: &str, config_dir: Option<&str>, session: &str) -> String {
    match config_dir {
        Some(_) => startup.to_string(),
        None => format!("{}{startup}", frozen::default_profile_prefix(session)),
    }
}

/// Block until the Claude just typed into `pane` runs `id`: its record says so, or its process
/// `stays` for that long without one. From then on a gather sees it. One that ends at once has said why in its window.
pub fn wait_for_claude(id: &str, pane: &str, stays: Duration) -> Result<()> {
    let start = Instant::now();
    let mut seen: Option<Instant> = None;
    loop {
        let pids = pane_pids(pane)?;
        let cmdlines: HashMap<u32, String> = build_cmdline_map();
        let there = pids
            .iter()
            .filter_map(|pid| cmdlines.get(pid))
            .any(|cmd| parse_resume_id(cmd).as_deref() == Some(id));
        match seen {
            Some(_) if !there => bail!("Claude ended as soon as it started"),
            Some(since) if since.elapsed() >= stays => return Ok(()),
            _ if there && running_claude(id).is_some_and(|pid| pids.contains(&pid)) => {
                return Ok(())
            }
            None if there => seen = Some(Instant::now()),
            _ => {}
        }
        if seen.is_none() && start.elapsed() >= START_WAIT {
            bail!(
                "Claude did not start in its window within {}s",
                START_WAIT.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ── A sleeping conversation without its view ────────────────────────────────

/// Show the view of sleeping conversation `c` again, in a new window of its session: after a
/// reboot, or when the view was ended. Its session, for the caller to go to.
pub fn open_view(c: &Conversation) -> Result<String> {
    let id = c.id.as_str();
    let _lock = locked(id)?;
    foreman::check(id)?;
    let overlay = ConversationSidecar::load_strict()?.conversations.remove(id);
    // A wake was faster than the list this comes from.
    let asleep = overlay
        .and_then(|o| o.asleep)
        .ok_or_else(|| anyhow!("{} is not asleep any more", short(id)))?;
    can_start(id, c)?;
    if let Some(pane) = pane_of_view(id)? {
        let session = display_message_for_pane(&pane, "#{session_name}");
        return session.ok_or_else(|| anyhow!("pane {pane} is gone"));
    }
    let session = home_session(&asleep, c)?;
    let config_dir = config_dir_of(&asleep, c);
    open_window(
        &session,
        c,
        config_dir.as_deref(),
        Some(&view_command(id)),
        false,
    )?;
    // Best effort: it is what a killed session ends the sleep by, and the view is up.
    let there = session.clone();
    let _ = ConversationSidecar::edit(id, |o| {
        if let Some(a) = &mut o.asleep {
            a.session_name = there;
        }
    });
    // One that came while it had no window wakes it now.
    crate::common::reports::deliver_after_reopen(id);
    Ok(session)
}

/// Where a window of it belongs: the session that owns its directory, as for a thaw, else the
/// one it was in.
fn home_session(asleep: &Asleep, c: &Conversation) -> Result<String> {
    crate::common::registry::resolve_parent_session_name(
        &c.cwd,
        &crate::common::worktree::WorktreeState::load(),
        &crate::common::projects::ProjectRegistry::load(),
    )
    .or_else(|| Some(asleep.session_name.clone()).filter(|s| !s.is_empty()))
    .ok_or_else(|| anyhow!("no session to open {} in", short(c.id.as_str())))
}

/// A new window for `c` in `session`, which is made when it isn't there; the id of its pane.
fn open_window(
    session: &str,
    c: &Conversation,
    config_dir: Option<&str>,
    command: Option<&str>,
    background: bool,
) -> Result<String> {
    let target = tmux::exact(session);
    let alive = tmux::command()
        .args(["has-session", "-t", &target])
        .output()
        .is_ok_and(|o| o.status.success());
    let mut cmd = tmux::command();
    if alive {
        cmd.args(["new-window", "-t", &target]);
        if background {
            cmd.arg("-d");
        }
    } else {
        cmd.args(["new-session", "-d", "-s", session]);
    }
    cmd.args(["-P", "-F", "#{pane_id}", "-c", &c.cwd]);
    if let Some(name) = c.title.as_deref().and_then(tmux::window_name_arg) {
        cmd.args(["-n", &name]);
    }
    if let Some(dir) = config_dir {
        cmd.arg("-e").arg(format!("CLAUDE_CONFIG_DIR={dir}"));
    }
    cmd.args(command);
    let out = cmd.output()?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        bail!("failed to open a window in '{session}': {}", why.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// ── The end of a sleep that is no wake ──────────────────────────────────────

/// `id` does not sleep any more: it runs, or it was closed or frozen. The wait it slept for
/// ends with that: kept, it would hold messages back in a later sleep, or thaw what was frozen
/// by hand. A record left behind by an error lists a closed conversation as asleep, and loses
/// nothing.
pub fn forget(id: &str) -> Result<()> {
    let s = ConversationSidecar::load_strict()?;
    let recorded = s.conversations.get(id).is_some_and(|o| o.asleep.is_some());
    // The common case costs one read.
    if recorded {
        ConversationSidecar::edit(id, |o| {
            o.asleep = None;
            o.wait = o.wait.take().filter(|w| !w.armed);
        })?;
    }
    Ok(())
}

/// Close sleeping conversation `id`, which no window shows: only its sleep ends, and whoever
/// spawned it is told. An error when it was woken, or its view opened, meanwhile.
pub fn close_unseen(id: &str) -> Result<()> {
    let _lock = locked(id)?;
    if running_claude(id).is_some() || pane_of_view(id)?.is_some() {
        bail!("{} is in a window again: nothing was closed", short(id));
    }
    forget(id)?;
    crate::common::reports::note_ended(id, "closed");
    Ok(())
}

/// The sleeping conversations whose directory is `dir` or below it, with or without a view.
pub fn sleeping_in(dir: &Path) -> Result<Vec<String>> {
    let all = ConversationSidecar::load_strict()?.conversations;
    Ok(all
        .into_iter()
        .filter(|(_, o)| {
            let cwd = o.asleep.as_ref().map(|a| a.cwd.as_str());
            cwd.is_some_and(|c| !c.is_empty() && crate::common::instances::is_inside(c, dir))
        })
        .map(|(id, _)| id)
        .collect())
}

/// tmux session `name` was killed on purpose, with the views in it.
pub fn forget_session(name: &str) {
    let ids: Vec<String> = ConversationSidecar::load()
        .conversations
        .iter()
        .filter(|(_, o)| o.asleep.as_ref().is_some_and(|a| a.session_name == name))
        .map(|(id, _)| id.clone())
        .collect();
    // One whose view is in another session is not in this one. In doubt it goes on sleeping.
    for id in ids {
        if pane_of_view(&id).is_ok_and(|p| p.is_none()) {
            let _ = forget(&id);
        }
    }
}

/// Run by the hook when Claude starts or takes a prompt: then it is awake, however it was
/// started (`claude --resume` by hand, an older hive).
pub fn seen_running(id: &str) {
    let file = crate::common::persistence::cache_dir().map(|d| d.join("conversations.json"));
    let text = file.and_then(|f| std::fs::read_to_string(f).ok());
    // On every prompt: parsed only when some conversation sleeps.
    if text.is_some_and(|t| t.contains("\"asleep\"")) {
        // The next prompt tries again, and a hook must not fail.
        let _ = forget(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "5288e0bc-4a76-4601-b749-ff96f483417a";

    #[test]
    fn a_view_is_told_by_its_own_argv_and_not_by_the_shell_around_it() {
        let view = format!("/Users/me/.local/bin/hive sleep-view {ID}");
        assert_eq!(view_id(&view).as_deref(), Some(ID));
        let spaced = format!("/Volumes/My Disk/claude/hive sleep-view {ID}");
        assert_eq!(view_id(&spaced).as_deref(), Some(ID));
        assert_eq!(view_id(&format!("{view} --ended")), None);
        let around = format!("zsh -c {}", view_command(ID));
        assert_eq!(view_id(&around), None, "{around}");
        assert_eq!(view_id(&format!("vim sleep-view {ID}")), None);
        assert_eq!(view_id(&format!("claude try hive sleep-view {ID}")), None);
        assert_eq!(view_id(&format!("/bin/claude try {view}")), None);
        assert_eq!(view_id("hive sleep-view x"), None);
        assert_eq!(view_id("claude"), None);
    }

    #[test]
    fn only_claudes_own_idle_lets_it_sleep() {
        use ClaudeSessionStatus::*;
        assert!(quiet(Some(Idle)).is_ok());
        // In use is nothing to tell of in the lists.
        for (s, because) in [
            (Some(Busy), Because::InUse),
            (Some(Waiting), Because::InUse),
            (Some(Shell), Because::Work),
            (None, Because::Held),
        ] {
            assert_eq!(quiet(s).unwrap_err().0, because, "{s:?}");
        }
    }

    /// A build from before this one keeps the record, and so does one that knows less of it.
    #[test]
    fn an_older_builds_rewrite_keeps_the_record() {
        let mut sc = ConversationSidecar::default();
        sc.conversations.entry(ID.into()).or_default().asleep = Some(Asleep {
            at: "2026-12-30T10:00:00Z".into(),
            session_name: "🐝 hive".into(),
            cwd: "/p".into(),
            config_dir: None,
            effort: Some("high".into()),
        });
        let json = serde_json::to_value(&sc).unwrap();
        // What such a build holds: the fields it knows, and the rest as it was read.
        #[derive(Serialize, Deserialize)]
        struct Older {
            #[serde(default)]
            note: String,
            #[serde(flatten)]
            extra: serde_json::Map<String, serde_json::Value>,
        }
        let older: Older = serde_json::from_value(json["conversations"][ID].clone()).unwrap();
        let back = serde_json::json!({ "conversations": { ID: older } });
        let back: ConversationSidecar = serde_json::from_value(back).unwrap();
        assert_eq!(back.conversations[ID].asleep, sc.conversations[ID].asleep);
    }
}
