//! Manager ⇄ child: a conversation spawns work into a worktree (`hive spawn`) and is
//! told when it is done (`hive report`), so it can merge from there.
//!
//! The link is `reports_to` in the child's overlay, written before the child starts
//! (hive mints its id — measured: `claude --session-id <uuid> '<prompt>'` is honoured
//! without `--fork-session`). A report travels in two steps, in this order:
//!
//! 1. **The inbox** — appended to `~/.hive/cache/inbox/<manager id>.jsonl`. It is the
//!    record: it survives a manager that is frozen, closed or rebooted away.
//! 2. **A pointer** — one line typed into the manager's pane telling it to run
//!    `hive inbox`. It is only a nudge; losing it loses nothing.
//!
//! What was measured about typing into a manager (isolated tmux server, Claude Code
//! 2.1.332), and what each fact shapes:
//!
//! - **Mid-turn (`busy`) is safe.** Claude Code queues the line and delivers it at the
//!   next tool boundary; the turn carries on. So delivery does NOT wait for the turn
//!   to end — that would hold a report for a whole long turn for no gain.
//! - **An open prompt (`waiting`) is destructive.** The Enter answered a pending
//!   permission prompt with its default (the write was approved) and the text was
//!   lost. So the pointer is never typed while the manager [`blocks_human`], nor
//!   while its status is unreadable.
//! - **A half-typed draft gets the pointer appended** and submitted with it. Not
//!   guarded: detecting a draft means scraping the pane. The `[hive report]` prefix
//!   keeps the damage legible.
//!
//! [`blocks_human`]: crate::ipc::messages::SessionStatus::blocks_human

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use crate::common::frozen::FrozenState;
use crate::common::registry::{ConversationStatus, SpawnInfo};
use crate::common::tmux::sh_quote;

/// What an inbox line is. Lines written before messages existed carry no `kind`:
/// they are reports, or hive's own "ended" entries (see [`Report::kind`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// `hive msg`: a message between two conversations.
    Msg,
    /// `hive report`: a child's finished work, with its git facts.
    Report,
    /// Filed by hive: a child ended without reporting.
    Ended,
}

/// One inbox line: a report, an "ended" entry, or a message (`hive msg`). One type
/// for all three so the counters (`notified`, `read`) keep indexing LINES whatever
/// they hold. Written with the spec's names (`from`, `body`); the names report lines
/// were written with before (`child`, `summary`) still read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// `m_<8 hex>`: what a reply names. Old report lines have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    /// The sender: a conversation id. For a report or an ended entry, the child it
    /// is about (an ended entry is filed by hive, but names the child it concerns).
    #[serde(rename = "from", alias = "child")]
    pub child: String,
    /// The recipient (also the inbox's name); kept on the line so an outbox copy
    /// says where it went.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// The id of the first message of the exchange.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<String>,
    /// The message this one answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reply_needed: bool,
    /// RFC3339.
    pub at: String,
    #[serde(rename = "body", alias = "summary")]
    pub summary: String,
    /// The sender's project / worktree key (`hive/feature-x`), when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Where the work is (a report). Empty on a message.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// What git has checked out there; `None` when the tree couldn't be probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitFacts>,
    /// The work was done in a checkout the child shares with others (`hive ask`): `git`
    /// is then left out on purpose, since what it would say may be someone else's.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    /// Set on an entry hive filed itself because the child ENDED without reporting:
    /// how it ended (`closed`, `exited`, `discarded`, `no window`). `summary` then
    /// says so in words; nothing in it came from the child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// The remote it travels to or came from (`hive ask <project>@<remote>`): set on a
    /// line the relay brought in from that machine's inbox, and on a message in the
    /// outbox that is queued for, or was posted to, a child there (`common/relay.rs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

impl Report {
    pub fn kind(&self) -> Kind {
        match self.kind {
            Some(k) => k,
            None if self.ended.is_some() => Kind::Ended,
            None => Kind::Report,
        }
    }

    /// Filed by hive about a child that sleeps without having reported. Written as an ending,
    /// which an older hive can read, but it has not ended: a message wakes it.
    pub fn is_quiet(&self) -> bool {
        self.ended.as_deref() == Some(QUIET)
    }

    pub fn is_msg(&self) -> bool {
        self.kind() == Kind::Msg
    }

    /// The body's first line, cut to `n` chars — for a pointer or a row's note.
    pub fn gist(&self, n: usize) -> String {
        let first = self.summary.trim().lines().next().unwrap_or("").trim();
        if first.chars().count() <= n {
            first.to_string()
        } else {
            format!("{}…", first.chars().take(n).collect::<String>())
        }
    }

    /// A plan sent for the human's approval (`hive ask --plan`): a question whose first line
    /// starts with [`PLAN_MARK`]. A word in the text and not a field, like `BLOCKED:`, so an
    /// older hive on either side carries it.
    pub fn is_plan(&self) -> bool {
        self.is_msg() && self.reply_needed && self.opens_with(PLAN_MARK)
    }

    /// Word from a child in Claude's plan mode (`hive ask --plan-mode`) that its plan is up
    /// in its own window.
    pub fn says_plan_waits(&self) -> bool {
        self.is_msg() && self.opens_with(PLAN_WAITING_MARK)
    }

    /// Does the first line start with `mark`, whatever its case or Markdown (`**Plan:**`)?
    fn opens_with(&self, mark: &str) -> bool {
        let first = self.summary.trim().lines().next().unwrap_or("");
        let plain: String = first.chars().filter(|c| !"*#_`".contains(*c)).collect();
        plain.trim().to_uppercase().starts_with(mark)
    }
}

/// [`Report::ended`] of a child that only sleeps.
const QUIET: &str = "asleep";

/// How a plan sent to the manager starts.
pub const PLAN_MARK: &str = "PLAN:";
/// How the notice of a plan that waits in the child's own window starts.
pub const PLAN_WAITING_MARK: &str = "PLAN WAITING";

/// A fresh message id: `m_` + 8 hex chars, from the same source as conversation ids.
pub fn new_msg_id() -> String {
    let hex: String = crate::common::fork::new_uuid()
        .unwrap_or_else(|_| {
            format!(
                "{:032x}",
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
            )
        })
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(8)
        .collect();
    format!("m_{hex}")
}

/// A message id as `hive msg` mints them — validated before it is looked up.
pub fn is_msg_id(s: &str) -> bool {
    s.strip_prefix("m_")
        .is_some_and(|h| (4..=32).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GitFacts {
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub dirty: usize,
    pub untracked: usize,
}

impl GitFacts {
    /// The state of the tree at `cwd`, or `None` when it can't be read — never a
    /// guess. `spawn`: what `hive spawn` recorded; commits are counted from its start
    /// commit when that still resolves, since "ahead of the repo's default branch"
    /// would also count whatever the manager's own branch carries.
    pub fn probe(cwd: &str, spawn: Option<&SpawnInfo>) -> Option<Self> {
        let h = crate::common::worktree_health::health_for_cwd(cwd)?;
        // Asked again here rather than taken from the health probe, which reads a
        // FAILED `git status` as zero changes — and zero prints as "clean", the one
        // word a manager merges on.
        let status = git_out(cwd, &["status", "--porcelain"])?;
        let (dirty, untracked) = crate::common::worktree_health::parse_status_counts(&status);
        let mut g = GitFacts {
            branch: h.branch,
            base: h.base,
            ahead: h.ahead,
            behind: h.behind,
            dirty,
            untracked,
        };
        let count = |range: String| -> Option<usize> {
            git_out(cwd, &["rev-list", "--count", &range])?
                .trim()
                .parse()
                .ok()
        };
        if let Some(sp) = spawn {
            if let Some(ahead) = sp.start.as_ref().and_then(|s| count(format!("{s}..HEAD"))) {
                g.ahead = ahead;
                g.behind = sp
                    .base
                    .as_ref()
                    .and_then(|b| count(format!("HEAD..{b}")))
                    .unwrap_or(0);
                g.base = sp.base.clone().or(g.base);
            }
        }
        Some(g)
    }

    /// `branch fix-x · 3 commits ahead of origin/main · clean`
    pub fn line(&self) -> String {
        let mut s = format!("branch {}", self.branch);
        match &self.base {
            Some(base) => {
                s.push_str(&format!(
                    " · {} commit{} ahead of {base}",
                    self.ahead,
                    if self.ahead == 1 { "" } else { "s" }
                ));
                if self.behind > 0 {
                    s.push_str(&format!(", {} behind", self.behind));
                }
            }
            None => s.push_str(" · no base branch to compare with"),
        }
        match (self.dirty, self.untracked) {
            (0, 0) => s.push_str(" · clean"),
            (d, u) => {
                // Said loudly: a manager that merges the branch gets none of this.
                s.push_str(" · NOT CLEAN:");
                if d > 0 {
                    s.push_str(&format!(" {d} uncommitted"));
                }
                if u > 0 {
                    s.push_str(&format!(" {u} untracked"));
                }
            }
        }
        s
    }
}

/// stdout of a read-only `git` in `dir`; `None` when it fails.
fn git_out(dir: &str, args: &[&str]) -> Option<String> {
    let o = crate::common::gitcmd::read_only(dir, args).output().ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// How far the manager has got through its inbox, as counts of leading reports.
/// The inbox itself is append-only — two children reporting at once each make one
/// `O_APPEND` write — and only the manager's side (deliver, `hive inbox`) moves these.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxState {
    /// Reports a typed pointer has already announced.
    #[serde(default)]
    pub notified: usize,
    /// Reports `hive inbox` has printed.
    #[serde(default)]
    pub read: usize,
}

/// A manager's inbox on disk.
pub struct Inbox {
    dir: PathBuf,
    manager: String,
}

impl Inbox {
    /// The inbox of conversation `manager`. Refuses anything that isn't a conversation
    /// id: the id is the file name, and it arrives from a command line (`--from`) and
    /// from an overlay other processes write.
    pub fn of(manager: &str) -> Result<Self> {
        if !crate::common::process::is_uuidish(manager) {
            return Err(anyhow!("'{manager}' is not a conversation id"));
        }
        let dir =
            crate::common::persistence::cache_dir().ok_or_else(|| anyhow!("no hive cache dir"))?;
        Ok(Self::at(&dir.join("inbox"), manager))
    }

    pub fn at(dir: &Path, manager: &str) -> Self {
        Inbox {
            dir: dir.to_path_buf(),
            manager: manager.to_string(),
        }
    }

    fn file(&self) -> PathBuf {
        self.dir.join(format!("{}.jsonl", self.manager))
    }
    fn state_file(&self) -> PathBuf {
        self.dir.join(format!("{}.state.json", self.manager))
    }
    fn lock_file(&self) -> PathBuf {
        self.dir.join(format!("{}.lock", self.manager))
    }

    /// The copies of what this conversation SENT (`hive msg`): where "has it replied
    /// to m_x yet" is answered, without reading anyone else's inbox.
    fn sent_file(&self) -> PathBuf {
        self.dir.join(format!("{}.sent.jsonl", self.manager))
    }

    /// Append one entry as one line in one write. Private to the user: a summary can
    /// say anything.
    pub fn append(&self, r: &Report) -> Result<()> {
        append_line(&self.dir, &self.file(), r)
    }

    /// Record a message this conversation sent.
    pub fn append_sent(&self, r: &Report) -> Result<()> {
        append_line(&self.dir, &self.sent_file(), r)
    }

    /// What this conversation sent, oldest first (unreadable lines dropped: nothing
    /// indexes this file by line).
    pub fn load_sent(&self) -> Vec<Report> {
        read_lines(&self.sent_file())
            .into_iter()
            .flatten()
            .collect()
    }

    /// Every complete line, oldest first; `None` for one that doesn't parse.
    ///
    /// Callers index this with [`InboxState`]'s counters, which count LINES: slice
    /// first (`all[from..]`), flatten after. Dropping the `None`s before slicing would
    /// shift every report behind a bad line by one.
    pub fn load(&self) -> Vec<Option<Report>> {
        read_lines(&self.file())
    }

    /// [`load`](Self::load), for what acts on a message *not* being there. No file is an empty
    /// inbox; one that can't be read, or a line that can't, is an error.
    pub fn load_strict(&self) -> Result<Vec<Report>> {
        match std::fs::read_to_string(self.file()) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            text => text.map(drop)?,
        }
        let lines = self.load().into_iter().collect::<Option<Vec<_>>>();
        lines.ok_or_else(|| anyhow!("a line in the inbox of {} can't be read", self.manager))
    }

    pub fn state(&self) -> InboxState {
        std::fs::read_to_string(self.state_file())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    /// Move the counters: reload, apply `f`, save — all under a lock of its own.
    /// `hive inbox` and a delivery waiter both write this file, each caring about ONE
    /// counter; saving a snapshot taken earlier would roll the other's back. Callers
    /// only ever raise a counter (`max`), so two updates commute.
    pub fn update_state(&self, f: impl FnOnce(&mut InboxState)) -> Result<InboxState> {
        std::fs::create_dir_all(&self.dir)?;
        let _guard = flock(&self.dir.join(format!("{}.state.lock", self.manager)), true)
            .ok_or_else(|| anyhow!("couldn't lock the inbox state of {}", self.manager))?;
        let mut s = self.state();
        f(&mut s);
        // The temp name is ours alone: two writers must not rename each other's file.
        let tmp = self
            .state_file()
            .with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, serde_json::to_string(&s)?)?;
        std::fs::rename(tmp, self.state_file())?;
        Ok(s)
    }

    /// Reports no pointer has announced and `hive inbox` hasn't shown either.
    pub fn unannounced(&self) -> usize {
        unannounced(self.load().len(), self.state())
    }

    /// Become the one waiter delivering to this manager. Two children that report
    /// together each start a waiter; without this both type a pointer. An advisory
    /// lock (`flock`) on a file that is never removed: the kernel releases it when its
    /// holder exits, however it exits. A pid written into a `create_new` file could not
    /// do this — the file exists before the pid is in it, so a second waiter read it
    /// as abandoned, and two takeovers could unlink each other's lock.
    pub fn try_lock(&self) -> Option<InboxLock> {
        std::fs::create_dir_all(&self.dir).ok()?;
        flock(&self.lock_file(), false).map(|file| InboxLock { _file: file })
    }

    /// The one lock around everything that depends on "is this manager frozen and
    /// waiting" or asleep: the freeze `hive wait` ends in, the wake, typing a pointer, going to
    /// sleep and waking from it (`asleep`). Blocks; a holder keeps it for seconds, a wake from
    /// sleep until its Claude is up, about 33 s at most. `None` = it can't be taken at all. Without it a report filed
    /// while the manager's window is being killed is typed into that window (and
    /// counted as announced), and two reports wake the manager twice.
    pub fn wake_lock(&self) -> Option<InboxLock> {
        std::fs::create_dir_all(&self.dir).ok()?;
        flock(&self.dir.join(format!("{}.wake.lock", self.manager)), true)
            .map(|file| InboxLock { _file: file })
    }
}

/// An exclusive `flock` on `path` (created if missing), held until the returned file
/// is dropped. `wait`: block for it; otherwise `None` when someone else holds it.
fn flock(path: &Path, wait: bool) -> Option<std::fs::File> {
    let max = if wait {
        std::time::Duration::MAX
    } else {
        std::time::Duration::ZERO
    };
    crate::common::persistence::lock_file(path, max)
}

fn append_line(dir: &Path, file: &Path, r: &Report) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let mut line = serde_json::to_string(r)?;
    line.push('\n');
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(file)?;
    f.write_all(line.as_bytes())?;
    Ok(())
}

/// Every complete line of `file`; `None` for one that doesn't parse.
fn read_lines(file: &Path) -> Vec<Option<Report>> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    // Only complete lines: one caught mid-append is read whole next time.
    let complete = match text.rfind('\n') {
        Some(i) => &text[..i],
        None => return Vec::new(),
    };
    complete
        .lines()
        .map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// Messages in `inbox` that need a reply and have none among `sent` — what this
/// conversation OWES. Derived every time, never stored. One its own sender answered
/// (`hive msg --reply-to <its own id>`) is closed: the human settled it in that window.
pub fn owed<'a>(inbox: &'a [Option<Report>], sent: &[Report]) -> Vec<&'a Report> {
    // A reply that bounced (refused on another machine, `relay::file_refusal`) answered
    // nothing.
    let bounced = |s: &Report| {
        inbox
            .iter()
            .flatten()
            .any(|b| b.child == HIVE_SENDER && b.reply_to.is_some() && b.reply_to == s.id)
    };
    let closed_by_sender = |r: &Report| {
        inbox
            .iter()
            .flatten()
            .any(|s| s.child == r.child && s.reply_to.is_some() && s.reply_to == r.id)
    };
    inbox
        .iter()
        .flatten()
        .filter(|r| r.is_msg() && r.reply_needed && !closed_by_sender(r))
        .filter(|r| {
            r.id.as_deref().is_some_and(|id| {
                !sent
                    .iter()
                    .any(|s| s.reply_to.as_deref() == Some(id) && !bounced(s))
            })
        })
        .collect()
}

/// What a child waits for its manager to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAsk {
    pub id: String,
    /// It is a plan: the answer is the human's.
    pub plan: bool,
}

impl OpenAsk {
    pub fn describe(&self) -> String {
        let what = if self.plan {
            "waiting for the human's answer to its plan"
        } else {
            "waiting for a reply"
        };
        format!("{what} ({})", self.id)
    }
}

/// The newest unanswered question of each sender in `inbox`. One from before its sender's
/// last report is left out: it went on without the answer.
pub fn open_asks(inbox: &[Option<Report>], sent: &[Report]) -> HashMap<String, OpenAsk> {
    let reported_since = |m: &Report| {
        let mut later = inbox.iter().flatten().skip_while(|r| r.id != m.id);
        later.any(|r| r.child == m.child && !r.is_msg())
    };
    owed(inbox, sent)
        .into_iter()
        .filter(|m| !reported_since(m))
        .filter_map(|m| {
            let ask = OpenAsk {
                id: m.id.clone()?,
                plan: m.is_plan(),
            };
            Some((m.child.clone(), ask))
        })
        .collect()
}

/// What each child that has not ended asked its own manager and still waits for
/// ([`open_asks`]), wherever it runs.
pub fn all_open_asks(
    sidecar: &crate::common::registry::ConversationSidecar,
) -> HashMap<String, OpenAsk> {
    let managers: HashSet<&str> = sidecar
        .conversations
        .values()
        .filter(|o| o.ended_at.is_none())
        .filter_map(|o| o.reports_to.as_deref())
        .collect();
    managers
        .into_iter()
        .filter_map(|m| Some((m, Inbox::of(m).ok()?)))
        .flat_map(|(m, i)| {
            let mut asks = open_asks(&i.load(), &i.load_sent());
            asks.retain(|child, _| {
                let o = sidecar.conversations.get(child);
                o.is_some_and(|o| o.reports_to.as_deref() == Some(m))
            });
            asks
        })
        .collect()
}

/// The sender of a line hive files itself about a message (a bounce): not a conversation,
/// so it can't be replied to (`hive msg --reply-to` refuses a non-id sender).
pub const HIVE_SENDER: &str = "hive";

/// Has a reply to message `id` arrived in `inbox`?
pub fn reply_arrived(inbox: &[Option<Report>], id: &str) -> bool {
    inbox
        .iter()
        .flatten()
        .any(|r| r.reply_to.as_deref() == Some(id))
}

/// Held while a waiter delivers; released when dropped, or when the process dies.
pub struct InboxLock {
    _file: std::fs::File,
}

/// How many of `total` reports still want a pointer. Reading the inbox counts as
/// being told: a pointer for something already read is noise.
pub fn unannounced(total: usize, s: InboxState) -> usize {
    total.saturating_sub(s.notified.max(s.read))
}

/// What a waiter should do about a manager right now.
#[derive(Debug, PartialEq, Eq)]
pub enum Gate {
    /// Type the pointer.
    Send,
    /// A prompt is open, or we can't tell: try again later.
    Hold,
    /// No window to type into (frozen / closed). The inbox keeps the reports; they
    /// are delivered when it is thawed or resumed.
    Gone,
}

/// The delivery rule. `live`: the manager has a tmux pane. `busy` sends — measured, a
/// line typed mid-turn is queued, not lost. A blocking status holds: the Enter would
/// answer the prompt. So does NO status: it is what a window reads as in the seconds
/// before Claude is up, and an unknown state is not a safe one to type into.
pub fn gate(live: bool, status: Option<&ConversationStatus>) -> Gate {
    match (live, status) {
        (false, _) => Gate::Gone,
        (true, None) => Gate::Hold,
        (true, Some(s)) if s.status.blocks_human() => Gate::Hold,
        (true, Some(_)) => Gate::Send,
    }
}

/// The line typed into the manager. One line, no newline (every newline typed by
/// `send-keys` is an Enter), and short: it only has to make the manager look.
pub fn pointer(new: &[&Report]) -> String {
    let msgs: Vec<&Report> = new.iter().copied().filter(|r| r.is_msg()).collect();
    if let [m] = new {
        if m.is_msg() {
            let what = if m.reply_needed {
                "reply needed"
            } else if m.reply_to.is_some() {
                "a reply"
            } else {
                "no reply needed"
            };
            return format!(
                "[hive msg] from {} ({what}): \"{}\" — run `hive inbox`",
                m.parent.as_deref().unwrap_or(short(&m.child)),
                m.gist(80)
            );
        }
    }
    if !msgs.is_empty() {
        let asks = msgs.iter().filter(|m| m.reply_needed).count();
        return format!(
            "[hive msg] {} new in your inbox ({} message{}{}) — run `hive inbox`",
            new.len(),
            msgs.len(),
            if msgs.len() == 1 { "" } else { "s" },
            if asks > 0 {
                format!(", {asks} need a reply")
            } else {
                String::new()
            }
        );
    }
    let ended = new.iter().filter(|r| r.ended.is_some()).count();
    let how = match new.iter().any(|r| r.is_quiet()) {
        true if new.len() == 1 => "went quiet",
        true => "ended or went quiet",
        false => "ended",
    };
    let what = match new {
        [one] => format!(
            "a spawned conversation ({}) {}",
            one.parent.as_deref().unwrap_or(short(&one.child)),
            if ended == 1 {
                format!("{how} WITHOUT reporting")
            } else {
                "reported back".to_string()
            }
        ),
        many if ended == 0 => format!("{} spawned conversations reported back", many.len()),
        many => format!(
            "{} spawned conversations: {} reported back, {ended} {how} WITHOUT reporting",
            many.len(),
            many.len() - ended
        ),
    };
    // An asked conversation answers; it leaves no branch to review.
    let then = if new.iter().all(|r| r.shared) {
        ""
    } else {
        " (review and merge if that was the plan)"
    };
    format!("[hive report] {what}. Run `hive inbox` to read it, then carry on from there{then}.")
}

/// What the child is told, appended to its brief. A Stop hook can't stand in for this:
/// it fires at every turn end, finished or not.
pub fn brief(
    manager: &str,
    cwd: &str,
    branch: &str,
    task: &str,
    mode: Option<crate::common::modes::Mode>,
) -> String {
    use crate::common::modes::Mode;
    let head = format!(
        "[hive spawn] You were started by manager conversation {m} to do one piece of work, \
         in your own worktree: {cwd} (branch {branch}). Nothing from the manager's \
         conversation came with you except this brief.\n\n\
         Your brief:\n{task}\n\n",
        m = short(manager),
        task = task.trim(),
    );
    let tail = if mode == Some(Mode::Discuss) {
        "You run in DISCUSS MODE: hive injects its protocol with this message (if you \
         don't see it, read ~/.hive/modes/discuss.md). In short: the brief above is only \
         the seed. The human is here in this window to talk the feature through with \
         you — ask THEM, not your manager. Explore, read and prototype freely in this \
         worktree, and keep a written plan. Do not build the feature to a PR yet. When \
         the plan seems agreed, ask: \"Plan's agreed — want me to switch to ship mode \
         and take it to a PR?\" and only on an explicit yes run `hive mode ship`, then \
         follow the protocol it prints. Start by saying what you understood from the \
         seed and what you want to settle first."
    } else if mode == Some(Mode::Ship) {
        "You run in SHIP MODE: hive injects its protocol with this message (if you don't \
         see it, read ~/.hive/modes/ship.md). In short: build it, decide reversible \
         technical questions yourself, ask your manager only for product decisions, \
         irreversible steps or costs (`hive msg parent --wait -- '<question>'`), test, \
         commit, push, open a PR, review it, then run `hive report -- 'PR #<n>: …'` and \
         end your turn. You then sleep in your window; don't close it or remove the \
         worktree, which the manager does after the merge. A message with more work wakes \
         you: do it and report again. If you are blocked and cannot finish, report with a \
         summary that starts with BLOCKED: and says what you need."
    } else {
        "When the work is finished: commit it on this branch (do not merge or push \
         unless the brief says so), then run this and end your turn:\n\n    \
         hive report -- '<what you did, how you verified it, anything the manager must \
         know before merging>'\n\n\
         That command is the only way the manager learns you are done — going idle \
         tells it nothing. If you are blocked and cannot finish, run it with a summary \
         that starts with BLOCKED: and says what you need. To ask the manager something \
         on the way: `hive msg parent --wait -- '<question>'`.\n\n\
         After the report you sleep in your window. Don't close it. A message with more \
         work wakes you: do it, and report again."
    };
    format!("{head}{tail}")
}

/// Who approves an asked child's plan, and where.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanVia {
    /// `--plan`: it goes to the manager as a message, and the human answers there. Only the
    /// child's instructions hold it back.
    Manager,
    /// `--plan-mode`: Claude's plan mode holds it until the human approves in its window.
    Window,
}

/// How a child in Claude's plan mode tells its manager that the plan is there.
pub fn plan_waiting_rule(session: &str) -> String {
    format!(
        "just before you present the plan, tell the manager that it is there, and don't wait for \
         an answer: `hive msg parent -- '{PLAN_WAITING_MARK}: <what it is about>. Approve it in \
         its window, in tmux session {}'`.",
        // Inside single quotes in the command.
        session.replace('\'', "")
    )
}

/// What a child that must plan first is told. `session`: the tmux session its window is in.
/// Also sent inside the brief to a machine whose hive has no such text (`run_ask_remote`).
pub fn plan_rules(via: PlanVia, session: &str) -> String {
    match via {
        PlanVia::Manager => format!(
            "PLAN FIRST: the human wants to approve this work before any of it happens. Look, \
             changing nothing. Then write a plan that lists every action exactly (which files, \
             what is sent and to whom, what is bought and for how much, what is deleted) and \
             send ALL of it to the manager, its first line starting with `{PLAN_MARK}`:\n\n\
             hive msg parent --wait - <<'END_OF_PLAN'\n\
             {PLAN_MARK} <what it is about, in a few words>\n\
             <every action>\n\
             END_OF_PLAN\n\n\
             Then end your turn. The manager asks the human and sends you their words (`hive \
             inbox`). Do nothing before a clear yes. A yes covers what the plan lists and \
             nothing more: do that without asking again, and ask again for anything else that \
             needs one. If they want changes, revise the plan and send it whole, the same way, `{PLAN_MARK}` first. \
             On a no, or when there is nothing to do, report that. Stay out of Claude's own plan \
             mode (EnterPlanMode): a yes that comes through the manager can't end it. The human \
             may also open this window and answer HERE, which counts as much. Then first close \
             the question your manager still has open, with the id `hive msg` printed: `hive msg \
             --reply-to <m_…> -- 'Answered in my window: <what they said>'` (if hive refuses \
             that id, send it with `hive msg parent -- …`), and carry on with them here."
        ),
        PlanVia::Window => format!(
            "You start in PLAN MODE, and the human wants to approve the work first. Look, \
             changing nothing, then present a plan with ExitPlanMode that lists every action \
             exactly (which files, what is sent, what is bought, what is deleted). The human \
             answers in THIS window, not the manager. So {} Approved: do exactly what the plan lists, deletions and the like included, \
             without asking again through the manager; anything else that needs a yes still \
             does. Plan mode does not stop you from running `hive msg`, `hive inbox` and \
             `hive report`: use them when you have a question, or when there is \
             nothing to approve or the human says to drop it.",
            plan_waiting_rule(session)
        ),
    }
}

/// The first message of a conversation started by `hive ask`: no worktree, no branch,
/// and an answer to bring back rather than commits.
pub fn ask_brief(
    manager: &str,
    cwd: &str,
    key: &str,
    task: &str,
    plan: Option<PlanVia>,
    session: &str,
) -> String {
    let plan = plan.map_or(String::new(), |via| {
        format!("\n\n{}", plan_rules(via, session))
    });
    format!(
        "[hive ask] You were started by manager conversation {m} to do one piece of work in \
         the project '{key}', in its own checkout: {cwd}. No branch or worktree was made for \
         you, and others may be working in this checkout. Nothing from the manager's \
         conversation came with you except this brief.\n\n\
         Your brief:\n{task}\n\n\
         You run in TASK MODE: hive injects its protocol with this message (if you don't see \
         it, read ~/.hive/modes/task.md). In short: read this project's own docs first, do \
         the brief, and save what is worth keeping in the project's own files the way they \
         ask for. Ask the manager before anything that leaves the machine, spends money or \
         deletes something (`hive msg parent --wait -- '<question>'`). Then run `hive report \
         -- '<the answer itself>'` — it is all the manager gets, so it must stand alone — and \
         end your turn. You then sleep in your window; don't close it. A follow-up wakes you: \
         answer it with another report. If you are blocked, report with a summary that starts with \
         BLOCKED: and says what you need.{plan}",
        m = short(manager),
        task = task.trim(),
    )
}

/// Start `hive <args>` so that it outlives the caller. Inside tmux it is handed to the
/// server (`run-shell -b` survives the window, and the Bash tool, it came from);
/// outside, it is a detached child. Output goes to `after-turn.log`.
pub fn spawn_detached(args: &[&str]) -> Result<()> {
    let exe = std::env::current_exe()?;
    let log = crate::common::persistence::cache_dir()
        .map(|d| d.join("after-turn.log"))
        .ok_or_else(|| anyhow!("no cache dir"))?;
    if std::env::var_os("TMUX").is_some() {
        let rest: Vec<String> = args.iter().map(|a| sh_quote(a)).collect();
        let cmd = format!(
            "{{ date; {} {}; }} >> {} 2>&1",
            sh_quote(&exe.to_string_lossy()),
            rest.join(" "),
            sh_quote(&log.to_string_lossy())
        );
        let ok = crate::common::tmux::command()
            .args(["run-shell", "-b", &cmd])
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Ok(());
        }
    }
    let out = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&log)?;
    std::process::Command::new(exe)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .spawn()?;
    Ok(())
}

/// A conversation was just thawed or resumed: if reports piled up while it had no
/// window, start a waiter that types the pointer once its Claude is up. Costs one
/// directory lookup when there is nothing pending — the common case.
pub fn deliver_after_reopen(id: &str) {
    let pending = Inbox::of(id).is_ok_and(|i| i.unannounced() > 0);
    if pending {
        // The window is back either way; a waiter that didn't start must not read as
        // a failed thaw, but it must leave a trace — the reports stay unannounced.
        if let Err(e) = spawn_detached(&["deliver", id, "--appear", "120"]) {
            crate::common::debug::debug_log(&format!("deliver after reopen {id}: {e}"));
        }
    }
}

/// Why a message that was just filed for `to` is read by nobody for now: it is closed, or set
/// aside. `None` when it runs, starts, or sleeps, which the message ends.
pub fn only_filed(to: &str) -> Option<String> {
    let sidecar = crate::common::registry::ConversationSidecar::load();
    let o = sidecar.conversations.get(to);
    if o.is_some_and(starting) {
        return None;
    }
    let reg = crate::common::conversations::gather_conversations();
    let c = reg.conversations.get(to);
    if c.is_some_and(|c| c.runs_here() || c.is_asleep()) {
        return None;
    }
    if !c.is_some_and(|c| c.is_frozen()) {
        let why = "it is CLOSED, so this was only filed: it reads it once someone opens it again";
        return Some(why.into());
    }
    // It may be this message that it was frozen for, by an older hive.
    if o.and_then(armed_wait).is_some() {
        return None;
    }
    Some("it is FROZEN, so this was only filed: it reads it once someone thaws it".into())
}

// ── Waiting: a manager that freezes itself until its children are done ──────────────

/// What a waiting manager wakes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitMode {
    /// One new entry in its inbox: a report, or a child that ended without one.
    Any,
    /// Every child it spawned has reported or ended.
    All,
    /// The reply to one message it sent (`hive msg --wait`, `hive wait --reply`).
    Reply,
}

impl WaitMode {
    pub fn flag(self) -> &'static str {
        match self {
            WaitMode::Any => "--any",
            WaitMode::All => "--all",
            WaitMode::Reply => "--reply",
        }
    }
}

/// `hive wait`, recorded on the manager's overlay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wait {
    pub mode: WaitMode,
    /// When it was asked for (RFC3339).
    pub at: String,
    /// Inbox lines at that moment. `Any` wakes on a line past this — not on the
    /// `read` counter, which the manager moves itself if a pointer reaches it in the
    /// turn it asked to wait in.
    #[serde(default)]
    pub baseline: usize,
    /// Claude was ended FOR this wait. Until then the wait is only a request (that is
    /// deferred to the turn's end and may never happen); a manager frozen by hand with
    /// an unarmed wait left over is not woken.
    #[serde(default)]
    pub armed: bool,
    /// `Reply`: the message whose reply it waits for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
}

impl Wait {
    /// It was asked for in a turn that is ending: its own step is about to act on it.
    pub fn is_coming(&self) -> bool {
        !self.armed && secs_since(&self.at).is_some_and(|s| s < UNARMED_HOLD_SECS)
    }
}

/// How long an unarmed wait holds a pointer back: the deferred freeze gives up after
/// 30 minutes, so past this the freeze is not coming.
pub const UNARMED_HOLD_SECS: i64 = 35 * 60;

/// A child with no window this soon after `hive spawn` is still starting.
pub const STARTING_SECS: i64 = 180;

/// Spawned so recently that its Claude may not be up yet.
fn starting(o: &crate::common::registry::ConversationOverlay) -> bool {
    let age = o.spawned_at.as_deref().and_then(secs_since);
    age.is_some_and(|s| s < STARTING_SECS)
}

/// The mode that views show as not told yet ([`modes::untold`](crate::common::modes::untold)).
pub fn mode_untold(
    o: &crate::common::registry::ConversationOverlay,
) -> Option<crate::common::modes::Mode> {
    crate::common::modes::untold(o, starting(o))
}

/// Where one child stands, as far as a waiting manager cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Reported, or its manager was already told it ended.
    Settled,
    /// Can still report: running, starting, or frozen.
    Out,
    /// No window, not frozen, never reported, and nobody said so: killed, crashed, or
    /// lost to a reboot. Counts as ended; the wake files the entry.
    Lost,
}

/// The facts [`standing`] reads, lifted out of the registry.
#[derive(Debug, Clone, Copy, Default)]
pub struct ChildFacts {
    pub reported: bool,
    pub ended: bool,
    /// Runs here: in a tmux window, or in foreman.
    pub live: bool,
    pub frozen: bool,
    /// Put to sleep: Claude loads again for it when a message comes, or by hand.
    pub asleep: bool,
    /// Spawned less than [`STARTING_SECS`] ago.
    pub starting: bool,
    /// It runs on another machine (`hive ask <project>@<remote>`): no window here says
    /// nothing about it. Its machine files an entry when it ends, and the relay brings
    /// that here.
    pub remote: bool,
}

/// A sleeping child is `Out` like a running one. A FROZEN child is `Out`, not ended: it was set aside, its work is still there and
/// it reports when thawed. Counting it as ended would wake a manager to merge work
/// that is not finished. The cost: an `--all` manager waits until someone thaws it.
pub fn standing(f: ChildFacts) -> Standing {
    if f.reported || f.ended {
        Standing::Settled
    } else if f.live || f.frozen || f.asleep || f.starting || f.remote {
        Standing::Out
    } else {
        Standing::Lost
    }
}

/// The wake rule. `new`: inbox lines past the wait's baseline. A `Lost` child is an
/// ending nobody recorded yet, so it wakes `Any` and does not hold `All`. A manager
/// with no children at all wakes: there is nothing it could be waiting for.
pub fn should_wake(mode: WaitMode, new: usize, children: &[Standing]) -> bool {
    match mode {
        WaitMode::Any => new > 0 || children.contains(&Standing::Lost),
        WaitMode::All => !children.contains(&Standing::Out),
        // Decided by the inbox alone (`assess`), never by the children.
        WaitMode::Reply => false,
    }
}

/// Should a pointer be held back from a RUNNING manager? Only while it has asked to
/// wait, has not been frozen for it yet, and the wait is not met: typed now, the line
/// would start a turn in a window the deferred freeze is about to kill.
pub fn hold_for_unarmed(wait: Option<&Wait>, met: bool, age_secs: i64) -> bool {
    wait.is_some_and(|w| !w.armed && !met && age_secs < UNARMED_HOLD_SECS)
}

pub fn secs_since(rfc3339: &str) -> Option<i64> {
    let then = chrono::DateTime::parse_from_rfc3339(rfc3339).ok()?;
    Some((chrono::Utc::now() - then.with_timezone(&chrono::Utc)).num_seconds())
}

/// One child of a manager, as `hive children` and the wake see it.
pub struct Child {
    pub id: String,
    pub standing: Standing,
    /// Its project / worktree key, for messages.
    pub place: String,
    /// In a window, and not idle there.
    pub busy: bool,
}

impl Child {
    /// Out, or given more work after it reported (a `BLOCKED:` that got its answer).
    fn may_edit(&self) -> bool {
        self.standing == Standing::Out || self.busy
    }
}

/// Every conversation `manager` spawned, with where each stands. One that is neither in a
/// window nor in `frozen` counts as lost, so whoever acts on that passes entries read with
/// `load_strict`, after the gather: a freeze writes its entry before the window goes.
pub fn children_of(
    manager: &str,
    sidecar: &crate::common::registry::ConversationSidecar,
    reg: &crate::common::registry::ConversationRegistry,
    frozen: &FrozenState,
) -> Vec<Child> {
    children_where(sidecar, reg, frozen, |o| {
        o.reports_to.as_deref() == Some(manager)
    })
}

/// The children, whoever started them, that may be working in the checkout `cwd`. Two of
/// them can edit the same files.
pub fn out_in_checkout(
    cwd: &str,
    sidecar: &crate::common::registry::ConversationSidecar,
    reg: impl FnOnce() -> crate::common::registry::ConversationRegistry,
) -> Vec<Child> {
    let real = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    let cwd = real(cwd);
    let here = |o: &crate::common::registry::ConversationOverlay| {
        // A child on another machine works in ITS checkout, whatever the path says.
        o.reports_to.is_some()
            && o.remote.is_none()
            && o.spawn.as_ref().is_some_and(|s| real(&s.cwd) == cwd)
    };
    // The gather is for telling a running one from a lost one: skipped when none is recorded.
    if !sidecar.conversations.values().any(here) {
        return Vec::new();
    }
    let mut kids = children_where(sidecar, &reg(), &FrozenState::load(), here);
    kids.retain(Child::may_edit);
    kids
}

fn children_where(
    sidecar: &crate::common::registry::ConversationSidecar,
    reg: &crate::common::registry::ConversationRegistry,
    frozen: &FrozenState,
    wanted: impl Fn(&crate::common::registry::ConversationOverlay) -> bool,
) -> Vec<Child> {
    let mut kids: Vec<Child> = sidecar
        .conversations
        .iter()
        .filter(|(_, o)| wanted(o))
        .map(|(id, o)| {
            let conv = reg.conversations.get(id.as_str());
            Child {
                id: id.clone(),
                standing: standing(ChildFacts {
                    reported: o.reported_at.is_some(),
                    ended: o.ended_at.is_some(),
                    live: conv.is_some_and(|c| c.runs_here()),
                    frozen: frozen.get(id).is_some(),
                    asleep: o.asleep.is_some(),
                    starting: starting(o),
                    remote: o.remote.is_some(),
                }),
                place: match &o.remote {
                    // A local row of the same id would be another conversation's.
                    Some(host) => format!(
                        "{}@{host}",
                        o.parent.clone().unwrap_or_else(|| short(id).to_string())
                    ),
                    None => conv
                        .and_then(|c| c.parent.clone())
                        .or_else(|| o.parent.clone())
                        .unwrap_or_else(|| short(id).to_string()),
                },
                busy: o.remote.is_none()
                    && conv.is_some_and(|c| {
                        c.placement.is_some()
                            && c.status.as_ref().is_some_and(|s| {
                                s.status != crate::ipc::messages::SessionStatus::Waiting
                            })
                    }),
            }
        })
        .collect();
    kids.sort_by(|a, b| a.id.cmp(&b.id));
    kids
}

/// Is `wait` met right now, and who is it still waiting for?
pub struct Assessment {
    pub met: bool,
    pub children: Vec<Child>,
    /// The children that are out and wait for an answer from this manager.
    pub asks: HashMap<String, OpenAsk>,
}

impl Assessment {
    pub fn out(&self) -> Vec<&Child> {
        self.children
            .iter()
            .filter(|c| c.standing == Standing::Out)
            .collect()
    }
}

pub fn assess(
    manager: &str,
    wait: &Wait,
    sidecar: &crate::common::registry::ConversationSidecar,
    reg: &crate::common::registry::ConversationRegistry,
    frozen: &FrozenState,
) -> Assessment {
    if wait.mode == WaitMode::Reply {
        // Its own reply counts: the human answered in this window, and it closed the question.
        let closed = |i: &Inbox, id: &str| {
            let own = i.load_sent();
            reply_arrived(&i.load(), id) || own.iter().any(|s| s.reply_to.as_deref() == Some(id))
        };
        let met = wait
            .msg
            .as_deref()
            .is_some_and(|id| Inbox::of(manager).is_ok_and(|i| closed(&i, id)));
        return Assessment {
            met,
            children: Vec::new(),
            asks: HashMap::new(),
        };
    }
    let children = children_of(manager, sidecar, reg, frozen);
    let (entries, sent) =
        Inbox::of(manager).map_or_else(|_| Default::default(), |i| (i.load(), i.load_sent()));
    let new = entries.len().saturating_sub(wait.baseline);
    let standings: Vec<Standing> = children.iter().map(|c| c.standing).collect();
    let mut asks = open_asks(&entries, &sent);
    asks.retain(|id, _| {
        let out = |c: &Child| c.id == *id && c.standing == Standing::Out;
        children.iter().any(out)
    });
    // Told since then that a child which is still out sleeps without a report.
    let quiet = entries.iter().skip(wait.baseline).flatten().any(|r| {
        let out = |c: &Child| c.id == r.child && c.standing == Standing::Out;
        r.is_quiet() && children.iter().any(out)
    });
    Assessment {
        // A child that waits for an answer can't report before it has one, and one that sleeps
        // without a report files none by itself: with `--all` both would sleep for ever.
        met: should_wake(wait.mode, new, &standings)
            || (wait.mode == WaitMode::All && (!asks.is_empty() || quiet)),
        children,
        asks,
    }
}

/// File "ended without reporting" for `child` in its manager's inbox, once. Returns
/// the manager when an entry was filed. Nothing for a conversation nobody spawned,
/// one that has reported, or one already recorded as ended.
pub fn file_ended(child: &str, how: &str) -> Option<String> {
    use crate::common::registry::ConversationSidecar;
    let filed = file_unreported(child, how).unwrap_or_else(|e| {
        crate::common::debug::debug_log(&format!("ended {child}: not filed: {e}"));
        None
    });
    let (manager, at) = filed?;
    let _ = ConversationSidecar::edit(child, |o| o.ended_at = Some(at));
    Some(manager)
}

/// Tell the manager of `child` that it sleeps without having reported. It is still out: its
/// record stays as it is. `false` when there is nothing to tell.
pub fn file_quiet(child: &str) -> Result<bool> {
    Ok(file_unreported(child, QUIET)?.is_some())
}

/// The entry of [`file_ended`] and [`file_quiet`]: the manager it went to, and when. `None`
/// when nothing is to be said.
fn file_unreported(child: &str, how: &str) -> Result<Option<(String, String)>> {
    use crate::common::registry::ConversationSidecar;
    let overlay = ConversationSidecar::load()
        .conversations
        .remove(child)
        .filter(|o| o.reported_at.is_none() && o.ended_at.is_none());
    let Some((overlay, manager)) = overlay.and_then(|o| Some((o.clone(), o.reports_to?))) else {
        return Ok(None);
    };
    let cwd = overlay.spawn.as_ref().map(|s| s.cwd.clone());
    let shared = overlay.shared_checkout;
    let check = if shared {
        "look at the project's files"
    } else {
        "check its worktree and branch"
    };
    let entry = Report {
        id: Some(new_msg_id()),
        kind: Some(Kind::Ended),
        to: Some(manager.clone()),
        thread: None,
        reply_to: None,
        reply_needed: false,
        child: child.to_string(),
        at: chrono::Utc::now().to_rfc3339(),
        summary: match how {
            QUIET => format!(
                "It went quiet WITHOUT reporting, and sleeps now. It has not ended: ask it \
                 where it stands (`hive msg {} -- '<question>'`), which wakes it. Nothing here \
                 came from the child: {check} before relying on the work.",
                short(child)
            ),
            _ => format!(
                "Ended WITHOUT reporting ({how}). Nothing here came from the child: {check} \
                 before relying on the work. Resume it to carry on."
            ),
        },
        parent: overlay.parent.clone(),
        git: cwd
            .as_deref()
            .filter(|_| !shared)
            .and_then(|c| GitFacts::probe(c, overlay.spawn.as_ref())),
        shared,
        cwd: cwd.unwrap_or_else(|| "(unknown)".to_string()),
        ended: Some(how.to_string()),
        host: overlay.remote.clone(),
    };
    Inbox::of(&manager).and_then(|i| i.append(&entry))?;
    Ok(Some((manager, entry.at)))
}

/// A conversation's window was just closed, exited or discarded. When it is a spawned
/// child that never reported, tell its manager (inbox entry + the usual waiter, which
/// also runs the wake check). One overlay read for everything else.
pub fn note_ended(child: &str, how: &str) {
    if let Some(manager) = file_ended(child, how) {
        if let Err(e) = spawn_detached(&["deliver", &manager]) {
            crate::common::debug::debug_log(&format!("ended {child}: no waiter: {e}"));
        }
    }
}

/// Wake `manager` when it stopped with `hive wait` and the wait is met: load its Claude again
/// in its window (one frozen for its wait by an older hive is thawed), in the background: no
/// client is moved. Both start the delivery of the pointer. `true` when it was woken. THE
/// CALLER HOLDS [`Inbox::wake_lock`]: the wait is cleared by the wake, under that lock, so a
/// second caller finds nothing to do.
pub fn wake_if_due(
    manager: &str,
    reg: &crate::common::registry::ConversationRegistry,
) -> Result<bool> {
    use crate::common::registry::ConversationSidecar;
    let sidecar = ConversationSidecar::load();
    let Some(wait) = sidecar
        .conversations
        .get(manager)
        .and_then(|o| o.wait.clone())
    else {
        return Ok(false);
    };
    let conv = reg.conversations.get(manager);
    let asleep = conv.is_some_and(|c| c.is_asleep());
    let live = conv.is_some_and(|c| c.placement.is_some()) && !asleep;
    if live || !wait.armed {
        return Ok(false);
    }
    // Taken over by foreman: no window for it. Its entries stay in the inbox.
    if crate::common::foreman::where_held(manager).is_some() {
        return Ok(false);
    }
    let frozen = FrozenState::load_strict()?;
    if !asleep && frozen.get(manager).is_none() {
        // Its frozen entry was discarded by hand: it was set aside for good.
        ConversationSidecar::edit(manager, |o| o.wait = None)?;
        return Ok(false);
    }
    let a = assess(manager, &wait, &sidecar, reg, &frozen);
    if !a.met {
        let out: Vec<&str> = a.out().iter().map(|c| c.place.as_str()).collect();
        println!(
            "wake {}: still waiting ({}) for {}",
            short(manager),
            wait.mode.flag(),
            out.join(", ")
        );
        return Ok(false);
    }
    if asleep && crate::common::asleep::held_after_reboot(manager, reg) {
        return Ok(false);
    }
    for c in a.children.iter().filter(|c| c.standing == Standing::Lost) {
        file_ended(&c.id, "no window");
    }
    let session = if asleep {
        let woken = crate::common::asleep::wake_locked(manager, reg)?;
        woken.session().to_string()
    } else {
        crate::common::frozen::thaw_window_in(manager, true)?
    };
    println!("wake {}: it runs in '{session}'", short(manager));
    Ok(true)
}

// ── Marks: what the sidebar draws for mode, tree and messages ─────────────────────

/// The one message mark a row carries, by priority: `?` owes a reply > `✉` unread >
/// `⧗` frozen by its own wait (a reply, or `hive wait --any` / `--all`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MsgMark {
    Owes,
    Unread,
    /// Wire name kept from when only a reply wait had it.
    #[serde(rename = "waiting_reply")]
    Waiting,
}

impl MsgMark {
    pub fn glyph(self) -> &'static str {
        match self {
            MsgMark::Owes => "?",
            MsgMark::Unread => "✉",
            MsgMark::Waiting => "⧗",
        }
    }
}

/// Mode, spawn tree and messages of one conversation, as the sidebar (and anything
/// else) draws them. Decided here so no client derives it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConvMarks {
    /// Read leniently: a mode a newer dashboard names must not cost this client (a
    /// sidebar started before an upgrade) the whole answer.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::common::registry::lenient_mode"
    )]
    pub mode: Option<crate::common::modes::Mode>,
    /// The mode Claude has still to be told about at its next prompt (`modes::untold`):
    /// `mode` itself, or, when `mode` is none, the one that was turned off. Drawn as that
    /// mode's icon, dimmed. Absent from an older dashboard: then nothing is dimmed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::common::registry::lenient_mode"
    )]
    pub mode_untold: Option<crate::common::modes::Mode>,
    /// The conversation that spawned this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reports_to: Option<String>,
    /// `reports_to` hops up to a conversation nobody spawned (0 = none).
    #[serde(default)]
    pub depth: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<MsgMark>,
    #[serde(default)]
    pub owed: u32,
    #[serde(default)]
    pub unread: u32,
    /// The first question it owes a reply to, quoted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owed_question: Option<String>,
    /// What it waits on, when frozen for a reply: its own question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    #[serde(default)]
    pub children: u32,
    /// Children frozen until a reply reaches them.
    #[serde(default)]
    pub children_waiting: u32,
    /// It stopped with `hive wait` / `hive msg --wait` and hive wakes it (an ARMED wait):
    /// which kind. The sidebar keeps such a row in its place instead of
    /// the Frozen fold. A wait this build cannot name reads as none.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_wait"
    )]
    pub waiting: Option<WaitMode>,
}

impl ConvMarks {
    /// Something is open between it and someone else: a message it has not read, a question it
    /// owes a reply to, or a reply it sleeps for (`hive msg --wait`). Not a question it sent
    /// without waiting: it went on, and the one that was asked shows `?`.
    pub fn has_open_messages(&self) -> bool {
        self.owed > 0 || self.unread > 0 || self.waiting == Some(WaitMode::Reply)
    }
}

fn lenient_wait<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<WaitMode>, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(v.and_then(|v| serde_json::from_value(v).ok()))
}

/// How many `reports_to` hops above `id`: 0 for a conversation nobody spawned.
pub fn depth(id: &str, sidecar: &crate::common::registry::ConversationSidecar) -> usize {
    let mut d = 0;
    let mut cur = id.to_string();
    while let Some(o) = sidecar.conversations.get(&cur) {
        // A child asked from another machine: the levels above its manager are there.
        d += o.depth_above.unwrap_or(0);
        let Some(up) = o.reports_to.clone() else {
            break;
        };
        d += 1;
        // A loop in hand-edited data must not hang a command.
        if d > 16 {
            break;
        }
        cur = up;
    }
    d
}

/// manager → child → grandchild, and no deeper.
pub const MAX_DEPTH: usize = 2;

/// The priority rule, pure.
pub fn mark_of(owed: usize, unread: usize, waiting: bool) -> Option<MsgMark> {
    if owed > 0 {
        Some(MsgMark::Owes)
    } else if unread > 0 {
        Some(MsgMark::Unread)
    } else if waiting {
        Some(MsgMark::Waiting)
    } else {
        None
    }
}

fn waits_for_reply(o: &crate::common::registry::ConversationOverlay) -> bool {
    o.wait
        .as_ref()
        .is_some_and(|w| w.mode == WaitMode::Reply && w.armed)
}

/// The wait hive will wake it from. An unarmed one is a request whose freeze never ran
/// (or a leftover on a conversation frozen by hand): not a waiting manager.
fn armed_wait(o: &crate::common::registry::ConversationOverlay) -> Option<WaitMode> {
    o.wait.as_ref().filter(|w| w.armed).map(|w| w.mode)
}

/// The marks of conversation `id`, or `None` when there is nothing to draw.
pub fn conv_marks(
    id: &str,
    sidecar: &crate::common::registry::ConversationSidecar,
) -> Option<ConvMarks> {
    let overlay = sidecar.conversations.get(id);
    let kids: Vec<_> = sidecar
        .conversations
        .values()
        .filter(|o| o.reports_to.as_deref() == Some(id))
        .collect();
    let (owed, unread, question) = match Inbox::of(id) {
        Ok(inbox) => {
            let entries = inbox.load();
            let unread = entries.len().saturating_sub(inbox.state().read);
            if entries.is_empty() {
                (0, 0, None)
            } else {
                let sent = inbox.load_sent();
                let owed = owed(&entries, &sent);
                let q = owed.first().map(|m| m.gist(80));
                (owed.len(), unread, q)
            }
        }
        Err(_) => (0, 0, None),
    };
    let armed = overlay.and_then(armed_wait);
    let waiting = overlay.is_some_and(waits_for_reply);
    let waiting_for = waiting
        .then(|| {
            let m = overlay?.wait.as_ref()?.msg.clone()?;
            Inbox::of(id)
                .ok()?
                .load_sent()
                .into_iter()
                .find(|s| s.id.as_deref() == Some(m.as_str()))
                .map(|s| s.gist(80))
        })
        .flatten();
    let m = ConvMarks {
        mode: overlay.and_then(|o| o.mode),
        mode_untold: overlay.and_then(mode_untold),
        reports_to: overlay.and_then(|o| o.reports_to.clone()),
        depth: depth(id, sidecar).min(255) as u8,
        mark: mark_of(owed, unread, armed.is_some()),
        owed: owed as u32,
        unread: unread as u32,
        owed_question: question,
        waiting_for,
        children: kids.len() as u32,
        children_waiting: kids.iter().filter(|o| waits_for_reply(o)).count() as u32,
        waiting: armed,
    };
    (m != ConvMarks::default()).then_some(m)
}

/// The 8-char form shown everywhere. Never panics on text that isn't an id (a byte
/// slice would, on a multi-byte character).
pub fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::messages::SessionStatus;

    #[test]
    fn the_phone_page_has_the_same_message_marks() {
        let page = include_str!("../serve/web.html");
        let list = page.split_once("const MSG_MARKS = {").unwrap().1;
        let list = list.split_once("};").unwrap().0;
        let marks = [MsgMark::Owes, MsgMark::Unread, MsgMark::Waiting];
        for m in marks {
            // A new one doesn't compile until it is in the list above and in the page's.
            match m {
                MsgMark::Owes | MsgMark::Unread | MsgMark::Waiting => {}
            }
            let name = serde_json::to_value(m).unwrap();
            let entry = format!("{}: ['{}', '", name.as_str().unwrap(), m.glyph());
            assert!(list.contains(&entry), "{entry} is not in {list}");
        }
        assert_eq!(list.matches(": [").count(), marks.len());
    }

    #[test]
    fn only_an_armed_wait_marks_a_conversation_as_waiting() {
        use crate::common::registry::{ConversationOverlay, ConversationSidecar};
        let overlay = |mode, armed| ConversationOverlay {
            wait: Some(Wait {
                mode,
                at: String::new(),
                baseline: 0,
                armed,
                msg: None,
            }),
            ..Default::default()
        };
        for mode in [WaitMode::Any, WaitMode::All, WaitMode::Reply] {
            assert_eq!(armed_wait(&overlay(mode, true)), Some(mode));
            assert_eq!(armed_wait(&overlay(mode, false)), None);
        }
        assert_eq!(armed_wait(&ConversationOverlay::default()), None);
        // Through `conv_marks` (ids with no inbox): the wire carries it, with the mark.
        let mut sc = ConversationSidecar::default();
        let id = |n: u8| format!("{n:08x}-0000-4000-8000-00000000fe{n:02x}");
        sc.conversations.insert(id(1), overlay(WaitMode::Any, true));
        sc.conversations
            .insert(id(2), overlay(WaitMode::Any, false));
        let m = conv_marks(&id(1), &sc).unwrap();
        assert_eq!(m.waiting, Some(WaitMode::Any));
        assert_eq!(m.mark, Some(MsgMark::Waiting));
        assert_eq!(conv_marks(&id(2), &sc), None);
        let wire = serde_json::to_value(&m).unwrap();
        assert_eq!(wire["waiting"], "any");
        assert_eq!(wire["mark"], "waiting_reply");
    }

    fn report(child: &str) -> Report {
        Report {
            id: None,
            kind: None,
            to: None,
            thread: None,
            reply_to: None,
            reply_needed: false,
            child: child.into(),
            at: "2026-11-28T00:00:00Z".into(),
            summary: "did it\nsecond line".into(),
            parent: Some("hive/fix-x".into()),
            cwd: "/wt/fix-x".into(),
            shared: false,
            git: Some(GitFacts {
                branch: "fix-x".into(),
                base: Some("origin/main".into()),
                ahead: 3,
                behind: 0,
                dirty: 0,
                untracked: 0,
            }),
            ended: None,
            host: None,
        }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hive-inbox-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn status(s: SessionStatus) -> ConversationStatus {
        ConversationStatus {
            needs_attention: s.blocks_human(),
            status: s,
        }
    }

    fn facts() -> ChildFacts {
        ChildFacts::default()
    }

    #[test]
    fn a_child_stands_settled_out_or_lost() {
        let live = ChildFacts {
            live: true,
            ..facts()
        };
        assert_eq!(standing(live), Standing::Out);
        // Reported or recorded as ended settles it, running or not.
        assert_eq!(
            standing(ChildFacts {
                reported: true,
                ..live
            }),
            Standing::Settled
        );
        assert_eq!(
            standing(ChildFacts {
                ended: true,
                ..facts()
            }),
            Standing::Settled
        );
        // Frozen is NOT ended: it can still report once thawed.
        assert_eq!(
            standing(ChildFacts {
                frozen: true,
                ..facts()
            }),
            Standing::Out
        );
        // No window yet, seconds after the spawn: starting, not dead.
        assert_eq!(
            standing(ChildFacts {
                starting: true,
                ..facts()
            }),
            Standing::Out
        );
        // No window, not frozen, never reported, nobody said so.
        assert_eq!(standing(facts()), Standing::Lost);
    }

    #[test]
    fn any_wakes_on_one_new_entry_and_all_only_when_nobody_is_out() {
        use Standing::*;
        // Any: a line past the baseline, whoever else is out.
        assert!(should_wake(WaitMode::Any, 1, &[Out, Out]));
        assert!(!should_wake(WaitMode::Any, 0, &[Out, Settled]));
        // A child found dead is an ending nobody filed yet.
        assert!(should_wake(WaitMode::Any, 0, &[Out, Lost]));
        // All: reports alone are not enough while one child is out.
        assert!(!should_wake(WaitMode::All, 3, &[Settled, Out]));
        assert!(should_wake(WaitMode::All, 0, &[Settled, Settled]));
        // Ended without reporting counts, or the manager waits forever.
        assert!(should_wake(WaitMode::All, 0, &[Settled, Lost]));
        // No children left on record: nothing it could be waiting for.
        assert!(should_wake(WaitMode::All, 0, &[]));
    }

    #[test]
    fn a_pointer_is_held_only_for_a_young_unmet_wait_not_frozen_yet() {
        let wait = |armed| Wait {
            mode: WaitMode::All,
            at: "2026-12-11T00:00:00Z".into(),
            baseline: 0,
            armed,
            msg: None,
        };
        assert!(hold_for_unarmed(Some(&wait(false)), false, 10));
        // Met: type it, the freeze step sees the same and leaves the window.
        assert!(!hold_for_unarmed(Some(&wait(false)), true, 10));
        // The deferred freeze gave up long ago: never hold a report for a wait that
        // is not coming.
        assert!(!hold_for_unarmed(
            Some(&wait(false)),
            false,
            UNARMED_HOLD_SECS
        ));
        // Armed and running again means it was thawed; no wait at all is today's path.
        assert!(!hold_for_unarmed(Some(&wait(true)), false, 10));
        assert!(!hold_for_unarmed(None, false, 10));
    }

    #[test]
    fn the_pointer_says_when_a_child_ended_without_reporting() {
        let ended = Report {
            ended: Some("closed".into()),
            ..report("b")
        };
        let one = pointer(&[&ended]);
        assert!(one.contains("ended WITHOUT reporting"), "{one}");
        assert!(one.starts_with("[hive report]") && !one.contains('\n'));
        let quiet = Report {
            ended: Some(QUIET.into()),
            ..report("c")
        };
        assert!(quiet.is_quiet() && !ended.is_quiet());
        assert!(pointer(&[&quiet]).contains("went quiet WITHOUT reporting"));
        assert!(pointer(&[&ended, &quiet]).contains("2 ended or went quiet WITHOUT"));
        let a = report("a");
        let mixed = pointer(&[&a, &ended]);
        assert!(
            mixed.contains("1 reported back, 1 ended WITHOUT reporting"),
            "{mixed}"
        );
        assert!(pointer(&[&a, &a]).contains("2 spawned conversations reported back"));
    }

    #[test]
    fn a_wait_and_an_ended_entry_survive_serde_and_old_lines_still_load() {
        let w = Wait {
            mode: WaitMode::Any,
            at: "2026-12-11T00:00:00Z".into(),
            baseline: 2,
            armed: true,
            msg: None,
        };
        let text = serde_json::to_string(&w).unwrap();
        assert!(text.contains(r#""mode":"any""#), "{text}");
        assert_eq!(serde_json::from_str::<Wait>(&text).unwrap(), w);
        // A report line written before `ended` existed.
        let old = r#"{"child":"a","at":"t","summary":"s","cwd":"/x"}"#;
        assert_eq!(serde_json::from_str::<Report>(old).unwrap().ended, None);
        assert!(!serde_json::to_string(&report("a"))
            .unwrap()
            .contains("ended"));
    }

    fn msg(id: &str, from: &str, needs: bool, reply_to: Option<&str>) -> Report {
        Report {
            id: Some(id.into()),
            kind: Some(Kind::Msg),
            to: None,
            thread: Some(id.into()),
            reply_to: reply_to.map(str::to_string),
            reply_needed: needs,
            child: from.into(),
            at: "2026-12-14T00:00:00Z".into(),
            summary: "Ship the v1 API?\nmore".into(),
            parent: Some("hive/remote-auth".into()),
            cwd: String::new(),
            git: None,
            shared: false,
            ended: None,
            host: None,
        }
    }

    #[test]
    fn old_report_lines_load_as_reports_and_new_lines_use_the_specs_names() {
        let old = r#"{"child":"a","at":"t","summary":"s","cwd":"/x"}"#;
        let r: Report = serde_json::from_str(old).unwrap();
        assert_eq!(
            (r.kind(), r.child.as_str(), r.summary.as_str()),
            (Kind::Report, "a", "s")
        );
        let ended = r#"{"child":"a","at":"t","summary":"s","cwd":"/x","ended":"closed"}"#;
        assert_eq!(
            serde_json::from_str::<Report>(ended).unwrap().kind(),
            Kind::Ended
        );
        let text = serde_json::to_string(&msg("m_1", "a", true, None)).unwrap();
        assert!(
            text.contains(r#""from":"a""#) && text.contains(r#""body":"#),
            "{text}"
        );
        assert!(text.contains(r#""kind":"msg""#) && text.contains(r#""reply_needed":true"#));
        assert!(
            !text.contains("\"cwd\""),
            "a message carries no worktree: {text}"
        );
    }

    #[test]
    fn owed_is_a_question_with_no_reply_among_what_was_sent() {
        let inbox = vec![
            Some(msg("m_1", "a", true, None)),
            Some(msg("m_2", "a", false, None)),
            None,
            Some(msg("m_3", "b", true, None)),
        ];
        let sent = vec![msg("m_9", "me", false, Some("m_1"))];
        let owed: Vec<_> = owed(&inbox, &sent).iter().map(|r| r.id.clone()).collect();
        // m_1 answered, m_2 never asked for one: only m_3 is owed.
        assert_eq!(owed, vec![Some("m_3".to_string())]);
        assert!(reply_arrived(
            &[Some(msg("m_8", "b", false, Some("m_3")))],
            "m_3"
        ));
        assert!(!reply_arrived(&inbox, "m_3"));
        // A reply that bounced (hive says another machine refused it) answered nothing.
        let mut with_bounce = inbox.clone();
        with_bounce.push(Some(msg("m_7", HIVE_SENDER, false, Some("m_9"))));
        let still: Vec<_> = super::owed(&with_bounce, &sent)
            .iter()
            .map(|r| r.id.clone())
            .collect();
        assert_eq!(
            still,
            vec![Some("m_1".to_string()), Some("m_3".to_string())]
        );
    }

    #[test]
    fn a_messages_pointer_quotes_it_on_one_line() {
        let m = msg("m_1", "aaaaaaaa-1", true, None);
        let p = pointer(&[&m]);
        assert!(
            p.starts_with("[hive msg] from hive/remote-auth (reply needed): \"Ship the v1 API?\""),
            "{p}"
        );
        assert!(!p.contains('\n') && p.contains("`hive inbox`"));
        let r = report("b");
        let mixed = pointer(&[&m, &r]);
        assert!(
            mixed.starts_with("[hive msg] 2 new") && mixed.contains("1 need a reply"),
            "{mixed}"
        );
        // Reports alone keep today's pointer.
        assert!(pointer(&[&r]).starts_with("[hive report]"));
    }

    #[test]
    fn the_message_mark_is_owed_then_unread_then_waiting() {
        assert_eq!(mark_of(1, 3, true), Some(MsgMark::Owes));
        assert_eq!(mark_of(0, 3, true), Some(MsgMark::Unread));
        assert_eq!(mark_of(0, 0, true), Some(MsgMark::Waiting));
        assert_eq!(mark_of(0, 0, false), None);
        assert_eq!(MsgMark::Owes.glyph(), "?");
    }

    #[test]
    fn message_ids_are_minted_and_checked() {
        let id = new_msg_id();
        assert!(is_msg_id(&id), "{id}");
        assert_ne!(id, new_msg_id());
        for bad in ["m_", "m_xyz123", "../m_1234", "1234abcd", "m_12"] {
            assert!(!is_msg_id(bad), "{bad}");
        }
    }

    #[test]
    fn a_reply_wait_is_met_by_the_inbox_alone() {
        // Children never decide it.
        assert!(!should_wake(WaitMode::Reply, 5, &[]));
        assert_eq!(WaitMode::Reply.flag(), "--reply");
    }

    #[test]
    fn a_report_round_trips_through_the_inbox_multi_line_summary_included() {
        let dir = tmp("roundtrip");
        let inbox = Inbox::at(&dir, "mgr");
        assert!(inbox.load().is_empty());
        inbox.append(&report("a")).unwrap();
        inbox.append(&report("b")).unwrap();
        let got = inbox.load();
        assert_eq!(got, vec![Some(report("a")), Some(report("b"))]);
    }

    #[test]
    fn a_line_caught_mid_append_is_not_counted_yet() {
        let dir = tmp("midappend");
        let inbox = Inbox::at(&dir, "mgr");
        inbox.append(&report("a")).unwrap();
        let mut text = std::fs::read_to_string(inbox.file()).unwrap();
        text.push_str("{\"child\":\"b\",\"at\"");
        std::fs::write(inbox.file(), text).unwrap();
        assert_eq!(inbox.load().len(), 1);
    }

    #[test]
    fn a_corrupt_line_keeps_its_place_so_the_counts_still_index_the_rest() {
        let dir = tmp("corrupt");
        let inbox = Inbox::at(&dir, "mgr");
        inbox.append(&report("a")).unwrap();
        let mut text = std::fs::read_to_string(inbox.file()).unwrap();
        text.push_str("not json\n");
        std::fs::write(inbox.file(), text).unwrap();
        inbox.append(&report("c")).unwrap();
        let got = inbox.load();
        assert_eq!(got.len(), 3);
        assert!(got[1].is_none());
        assert_eq!(got[2], Some(report("c")));
    }

    #[test]
    fn reading_the_inbox_counts_as_being_told() {
        let s = |notified, read| InboxState { notified, read };
        assert_eq!(unannounced(3, s(0, 0)), 3);
        assert_eq!(unannounced(3, s(2, 0)), 1);
        // Read by hand before any pointer was typed: nothing left to announce.
        assert_eq!(unannounced(3, s(0, 3)), 0);
        assert_eq!(unannounced(3, s(3, 1)), 0);
        // A state ahead of a truncated inbox must not underflow.
        assert_eq!(unannounced(1, s(5, 5)), 0);
    }

    #[test]
    fn each_side_moves_its_own_counter_and_never_the_others_back() {
        let dir = tmp("state");
        let inbox = Inbox::at(&dir, "mgr");
        assert_eq!(inbox.state(), InboxState::default());
        inbox.append(&report("a")).unwrap();
        assert_eq!(inbox.unannounced(), 1);
        inbox
            .update_state(|s| s.notified = s.notified.max(1))
            .unwrap();
        assert_eq!(inbox.unannounced(), 0);
        // `hive inbox` working from an OLD snapshot (notified 0) must not undo that.
        let got = inbox.update_state(|s| s.read = s.read.max(1)).unwrap();
        assert_eq!(
            got,
            InboxState {
                notified: 1,
                read: 1
            }
        );
        // …and a late update from a smaller count can't lower a counter.
        inbox
            .update_state(|s| s.notified = s.notified.max(3))
            .unwrap();
        let stale_total = 1;
        inbox
            .update_state(|s| s.notified = s.notified.max(stale_total))
            .unwrap();
        assert_eq!(inbox.state().notified, 3);
    }

    #[test]
    fn the_pointer_is_never_typed_into_a_prompt_or_an_unknown_state() {
        // Busy sends: measured, the line is queued until the next tool boundary.
        assert_eq!(
            gate(true, Some(&status(SessionStatus::Working))),
            Gate::Send
        );
        assert_eq!(
            gate(true, Some(&status(SessionStatus::Waiting))),
            Gate::Send
        );
        // Measured: the Enter approved a pending Write and the text was lost.
        assert_eq!(
            gate(
                true,
                Some(&status(SessionStatus::NeedsInput { reason: None }))
            ),
            Gate::Hold
        );
        assert_eq!(
            gate(true, Some(&status(SessionStatus::PlanReview))),
            Gate::Hold
        );
        assert_eq!(gate(true, None), Gate::Hold);
        // Frozen or closed: the inbox keeps it.
        assert_eq!(gate(false, None), Gate::Gone);
        assert_eq!(
            gate(false, Some(&status(SessionStatus::Waiting))),
            Gate::Gone
        );
    }

    #[test]
    fn only_one_waiter_holds_a_managers_lock_and_it_frees_itself() {
        let dir = tmp("lock");
        let inbox = Inbox::at(&dir, "mgr");
        // A lock is released when the LAST copy of its descriptor closes, and a test
        // running beside this one may be forking a `git` at that instant: the child
        // holds a copy until its exec. Seen on CI. A real waiter just tries again on
        // its next pass, so the test does too.
        let free_soon = || {
            (0..100).any(|_| {
                let got = inbox.try_lock().is_some();
                if !got {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                got
            })
        };
        let held = inbox.try_lock().expect("first waiter gets it");
        assert!(inbox.try_lock().is_none());
        drop(held);
        // Released with its holder — no stale file to judge, nothing to take over.
        assert!(free_soon());
        // A lock file left on disk by an earlier build (a pid in it) is just a file.
        std::fs::write(inbox.lock_file(), "12345").unwrap();
        assert!(free_soon());
    }

    #[test]
    fn an_inbox_is_only_ever_named_by_a_conversation_id() {
        assert!(Inbox::of("../../etc/passwd").is_err());
        assert!(Inbox::of("17da22fd").is_err());
        assert!(Inbox::of("").is_err());
        // Not a char boundary at byte 8: must not panic.
        assert_eq!(short("aééééé"), "aééééé");
        assert_eq!(short("17da22fd-0e03-452b-954a-a438aea6b131"), "17da22fd");
    }

    #[test]
    fn the_pointer_is_one_line_and_names_the_command() {
        let a = report("aaaaaaaa-1");
        let b = report("bbbbbbbb-2");
        let one = pointer(&[&a]);
        assert!(one.starts_with("[hive report] "));
        assert!(one.contains("hive/fix-x") && one.contains("`hive inbox`"));
        assert!(!one.contains('\n'));
        let two = pointer(&[&a, &b]);
        assert!(two.contains("2 spawned conversations") && !two.contains('\n'));
    }

    #[test]
    fn the_brief_carries_the_task_and_how_to_report() {
        let b = brief(
            "0123456789abcdef",
            "/wt/fix-x",
            "fix-x",
            "  Fix the thing.\n- step one\n",
            None,
        );
        assert!(b.contains("manager conversation 01234567 "));
        // The task keeps its own line breaks: a real brief is structured.
        assert!(b.contains("Fix the thing.\n- step one\n\nWhen the work is finished"));
        assert!(b.contains("hive report -- '"));
        assert!(b.contains("BLOCKED:"));
    }

    #[test]
    fn an_asked_conversation_is_told_it_has_no_branch_and_to_answer_and_sleep() {
        let b = ask_brief(
            "0123456789abcdef",
            "/p/net",
            "network",
            " Is the NAS up?\n- why\n",
            None,
            "N network",
        );
        assert!(b.contains("manager conversation 01234567 "));
        assert!(b.contains("the project 'network', in its own checkout: /p/net"));
        assert!(b.contains("Your brief:\nIs the NAS up?\n- why\n\nYou run in TASK MODE"));
        for s in [
            "hive report",
            "You then sleep in your window; don't close it",
            "A follow-up wakes you",
            "hive msg parent --wait",
            "BLOCKED:",
        ] {
            assert!(b.contains(s), "missing {s}");
        }
        assert!(!b.contains("--delete-worktree"));
        assert!(!b.contains("PLAN"));
    }

    #[test]
    fn who_may_be_editing_a_checkout() {
        let child = |standing, busy| Child {
            id: "x".into(),
            standing,
            place: "net".into(),
            busy,
        };
        assert!(child(Standing::Out, false).may_edit(), "frozen or starting");
        assert!(child(Standing::Settled, true).may_edit(), "at it again");
        assert!(!child(Standing::Settled, false).may_edit());
        assert!(!child(Standing::Lost, false).may_edit());

        use crate::common::registry::{ConversationOverlay, ConversationRegistry, SpawnInfo};
        let mut sc = crate::common::registry::ConversationSidecar::default();
        // Not frozen, no window, started long ago: lost, so not named.
        let o = ConversationOverlay {
            reports_to: Some("m".into()),
            spawned_at: Some("2026-01-01T00:00:00Z".into()),
            spawn: Some(SpawnInfo {
                cwd: "/nowhere/net/".into(),
                base: None,
                start: None,
            }),
            ..Default::default()
        };
        sc.conversations.insert("lost".into(), o.clone());
        let named = |cwd: &str, sc: &_| {
            out_in_checkout(cwd, sc, ConversationRegistry::default)
                .into_iter()
                .map(|c| c.id)
                .collect::<Vec<_>>()
        };
        assert!(named("/nowhere/net", &sc).is_empty());
        let fresh = ConversationOverlay {
            spawned_at: Some(chrono::Utc::now().to_rfc3339()),
            ..o
        };
        sc.conversations.insert("new".into(), fresh);
        assert_eq!(named("/nowhere/net", &sc), ["new"]);
        // Another checkout: not even gathered.
        let none = out_in_checkout("/nowhere/other", &sc, || panic!("gathered"));
        assert!(none.is_empty());
        // A child on another machine whose path there is the same: not in this checkout.
        // Alone in the overlay, it is not even a reason to gather.
        sc.conversations.remove("new");
        let lost = sc.conversations.remove("lost").unwrap();
        let elsewhere = ConversationOverlay {
            spawned_at: Some(chrono::Utc::now().to_rfc3339()),
            remote: Some("mini".into()),
            ..lost
        };
        sc.conversations.insert("there".into(), elsewhere);
        assert!(out_in_checkout("/nowhere/net", &sc, || panic!("gathered")).is_empty());
    }

    #[test]
    fn a_child_on_another_machine_is_out_until_its_report_or_ending_arrives() {
        let remote = ChildFacts {
            remote: true,
            ..facts()
        };
        // No window here, long started, nothing heard: still out, never "lost".
        assert_eq!(standing(remote), Standing::Out);
        for settled in [
            ChildFacts {
                reported: true,
                ..remote
            },
            ChildFacts {
                ended: true,
                ..remote
            },
        ] {
            assert_eq!(standing(settled), Standing::Settled);
        }
        // Its place names the machine, and it is never "busy" here.
        use crate::common::registry::{ConversationOverlay, ConversationSidecar};
        let mut sc = ConversationSidecar::default();
        sc.conversations.insert(
            "c".into(),
            ConversationOverlay {
                reports_to: Some("m".into()),
                remote: Some("mini".into()),
                parent: Some("argus".into()),
                spawned_at: Some("2026-01-01T00:00:00Z".into()),
                ..Default::default()
            },
        );
        let kids = children_of(
            "m",
            &sc,
            &crate::common::registry::ConversationRegistry::default(),
            &FrozenState::default(),
        );
        assert_eq!(kids.len(), 1);
        assert_eq!(kids[0].place, "argus@mini");
        assert_eq!(kids[0].standing, Standing::Out);
        assert!(!kids[0].busy);
    }

    #[test]
    fn the_depth_limit_counts_the_levels_on_the_machine_that_asked() {
        use crate::common::registry::{ConversationOverlay, ConversationSidecar};
        let mut sc = ConversationSidecar::default();
        // Asked from another machine by a manager that is one level down there.
        sc.conversations.insert(
            "c".into(),
            ConversationOverlay {
                reports_to: Some("m".into()),
                depth_above: Some(1),
                ..Default::default()
            },
        );
        sc.conversations.insert(
            "g".into(),
            ConversationOverlay {
                reports_to: Some("c".into()),
                ..Default::default()
            },
        );
        assert_eq!(depth("c", &sc), 2);
        assert_eq!(depth("g", &sc), 3);
        assert!(depth("c", &sc) + 1 > MAX_DEPTH, "c may not start a child");
    }

    #[test]
    fn a_plan_child_is_told_who_approves_and_what_that_covers() {
        let b = ask_brief(
            "0123456789abcdef",
            "/p/home",
            "home",
            "Free some disk",
            Some(PlanVia::Window),
            "🏠 Emi's [home]",
        );
        for s in [
            "PLAN MODE",
            "answers in THIS window, not the manager",
            "exactly what the plan lists",
            "without asking again through the manager",
            "Plan mode does not stop you from running `hive msg`",
            // One shell word, whatever the session is called.
            "`hive msg parent -- 'PLAN WAITING: <what it is about>. Approve it in its window, \
             in tmux session 🏠 Emis [home]'`",
        ] {
            assert!(b.contains(s), "missing {s} in {b}");
        }

        let b = ask_brief(
            "0123456789abcdef",
            "/p/home",
            "home",
            "Free some disk",
            Some(PlanVia::Manager),
            "H",
        );
        for s in [
            "PLAN FIRST",
            "\nhive msg parent --wait - <<'END_OF_PLAN'\nPLAN: ",
            "\nEND_OF_PLAN\n",
            "Do nothing before a clear yes",
            "covers what the plan lists and nothing more",
            "revise the plan and send it whole",
            "answer HERE, which counts as much",
            "hive msg --reply-to <m_…> -- 'Answered in my window:",
        ] {
            assert!(b.contains(s), "missing {s} in {b}");
        }
        assert!(!b.contains("You start in PLAN MODE"));
    }

    #[test]
    fn a_plan_is_told_from_a_question_by_its_first_line() {
        let q = |body: &str, reply_needed| Report {
            summary: body.into(),
            ..msg("m_1", "a", reply_needed, None)
        };
        for body in [
            "PLAN: free disk\n1. rm",
            "\n**Plan:** free disk",
            "# PLAN: x",
        ] {
            assert!(q(body, true).is_plan(), "{body}");
        }
        assert!(!q("PLAN: free disk", false).is_plan(), "asks for nothing");
        assert!(!q("Which plan: A or B?", true).is_plan());
        assert!(!q("Plan mode or not?", true).is_plan());
        assert!(q("PLAN WAITING: free disk", false).says_plan_waits());
        assert!(!q("PLAN: free disk", true).says_plan_waits());
    }

    #[test]
    fn a_question_its_sender_answered_is_no_longer_owed() {
        let plan = Report {
            summary: "PLAN: x".into(),
            ..msg("m_1", "a", true, None)
        };
        let mut inbox = vec![Some(plan), Some(msg("m_2", "b", true, None))];
        let asks = open_asks(&inbox, &[]);
        assert!(asks["a"].plan && !asks["b"].plan);
        // Only the one who asked closes it.
        inbox.push(Some(msg("m_3", "b", false, Some("m_1"))));
        assert_eq!(owed(&inbox, &[]).len(), 2);
        inbox.push(Some(msg("m_4", "a", false, Some("m_1"))));
        assert_eq!(owed(&inbox, &[]).len(), 1);
        // A revised plan is the one that counts.
        inbox.push(Some(msg("m_5", "b", true, None)));
        assert_eq!(open_asks(&inbox, &[])["b"].id, "m_5");
    }

    #[test]
    fn the_pointer_offers_a_merge_only_for_work_that_left_a_branch() {
        let mut asked = report("0123456789abcdef");
        asked.shared = true;
        asked.git = None;
        assert!(!pointer(&[&asked]).contains("merge"));
        assert!(pointer(&[&asked, &report("abcdef0123456789")]).contains("merge"));
        // An old inbox line has no such field.
        let line = serde_json::to_string(&report("0123456789abcdef")).unwrap();
        assert!(!line.contains("shared"));
        assert!(serde_json::to_string(&asked)
            .unwrap()
            .contains("\"shared\":true"));
    }

    #[test]
    fn marks_say_when_a_mode_is_not_told_yet_but_not_of_a_child_that_is_starting() {
        use crate::common::modes::Mode;
        use crate::common::registry::{ConversationOverlay, ConversationSidecar};
        let untold = |o: ConversationOverlay| {
            let mut sc = ConversationSidecar::default();
            sc.conversations.insert("x".into(), o);
            conv_marks("x", &sc).and_then(|m| m.mode_untold)
        };
        let ship = |spawned_at: Option<i64>| ConversationOverlay {
            mode: Some(Mode::Ship),
            spawned_at: spawned_at
                .map(|s| (chrono::Utc::now() - chrono::Duration::seconds(s)).to_rfc3339()),
            ..Default::default()
        };
        assert_eq!(untold(ship(None)), Some(Mode::Ship));
        assert_eq!(untold(ship(Some(5))), None);
        assert_eq!(untold(ship(Some(STARTING_SECS + 5))), Some(Mode::Ship));
        // Off and not told yet is a mark of its own, though `mode` is none.
        let off = ConversationOverlay {
            mode_injected: Some("ship".into()),
            ..Default::default()
        };
        assert_eq!(untold(off), Some(Mode::Ship));
    }

    #[test]
    fn marks_of_another_build_still_load() {
        use crate::common::modes::Mode;
        let read = |v: serde_json::Value| serde_json::from_value::<ConvMarks>(v).unwrap();
        // An older dashboard sends no such field, a newer one a mode without a name here.
        let old = read(serde_json::json!({ "mode": "ship" }));
        assert_eq!((old.mode, old.mode_untold), (Some(Mode::Ship), None));
        let new = read(serde_json::json!({ "mode": "ship", "mode_untold": "later" }));
        assert_eq!((new.mode, new.mode_untold), (Some(Mode::Ship), None));
    }

    #[test]
    fn a_discuss_brief_sends_the_child_to_the_human_and_never_to_a_pr_unasked() {
        use crate::common::modes::Mode;
        let b = brief(
            "0123456789abcdef",
            "/wt/x",
            "x",
            "seed",
            Some(Mode::Discuss),
        );
        assert!(b.contains("Your brief:\nseed\n\nYou run in DISCUSS MODE"));
        assert!(b.contains("ask THEM, not your manager"));
        assert!(b.contains("only on an explicit yes run `hive mode ship`"));
        assert!(!b.contains("hive close --delete-worktree"));
        let s = brief("0123456789abcdef", "/wt/x", "x", "seed", Some(Mode::Ship));
        assert!(s.contains("SHIP MODE") && s.contains("don't close it or remove the worktree"));
        assert!(s.contains("do it and report again") && !s.contains("hive close"));
        // Another mode on a spawned child is a plain child.
        let o = brief(
            "0123456789abcdef",
            "/wt/x",
            "x",
            "seed",
            Some(Mode::Orchestrator),
        );
        assert!(o.contains("When the work is finished"));
    }

    #[test]
    fn commits_are_counted_from_where_the_child_started_and_an_unreadable_tree_is_not_clean() {
        let dir = tmp("git");
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().into_owned();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&d)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                ok.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&ok.stderr)
            );
            String::from_utf8_lossy(&ok.stdout).trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "the manager's own work",
        ]);
        git(&["commit", "-q", "--allow-empty", "-m", "more of it"]);
        git(&["checkout", "-q", "-b", "child"]);
        let spawn = SpawnInfo {
            cwd: d.clone(),
            base: Some("main".into()),
            start: Some(git(&["rev-parse", "HEAD"])),
        };
        git(&["commit", "-q", "--allow-empty", "-m", "the child's work"]);
        std::fs::write(dir.join("left-behind.txt"), "x").unwrap();

        let g = GitFacts::probe(&d, Some(&spawn)).expect("a readable tree");
        // One commit — not the three a count against nothing-in-particular would give.
        assert_eq!((g.ahead, g.behind), (1, 0));
        assert_eq!(g.base.as_deref(), Some("main"));
        assert_eq!((g.branch.as_str(), g.untracked), ("child", 1));

        // Not a repository: no facts at all, rather than zeros that print as "clean".
        let plain = tmp("nogit");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(GitFacts::probe(&plain.to_string_lossy(), Some(&spawn)).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_facts_say_loudly_when_work_is_uncommitted() {
        let mut g = report("a").git.unwrap();
        assert_eq!(
            g.line(),
            "branch fix-x · 3 commits ahead of origin/main · clean"
        );
        g.ahead = 1;
        g.behind = 2;
        g.dirty = 4;
        g.untracked = 1;
        assert_eq!(
            g.line(),
            "branch fix-x · 1 commit ahead of origin/main, 2 behind · NOT CLEAN: 4 uncommitted 1 untracked"
        );
        g.base = None;
        assert!(g.line().contains("no base branch"));
    }
}
