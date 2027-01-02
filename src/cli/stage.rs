//! `hive stage` / `hive freeze` / `hive close` — move a conversation on the board, or
//! park / end its window, usually from inside it (`/hive:stage`, `/hive:freeze`,
//! `/hive:close`).
//!
//! Freeze and close kill a window. Run from the conversation IN that window, an
//! immediate kill cuts its reply off and leaves the transcript ending on an unfinished
//! `hive freeze` call — which a thawed Claude reasonably retries, freezing itself again
//! (the trap `hive fork` meets too). So from inside they are **deferred**: a waiter on
//! the tmux server (`run-shell -b`, which outlives the window it kills) watches Claude's
//! own session record and acts once the turn has ended.

use anyhow::{anyhow, bail, Result};
use std::time::{Duration, Instant};

use crate::common::claude_sessions::{self, ClaudeSessionStatus};
use crate::common::frozen::{discard_frozen, freeze_window, FreezeTarget, FrozenState};
use crate::common::registry::{Conversation, ConversationSidecar, Stage};
use crate::common::reports::{self, Inbox, Wait, WaitMode};
use crate::common::tmux::sh_quote;

/// How long a deferred freeze/close waits for the turn to end before giving up.
const TURN_TIMEOUT_SECS: u64 = 30 * 60;

/// A record that already reads "ended" when the waiter starts is only believed after
/// this long: the waiter is launched mid-turn, so the honest first reading is `busy`.
const STALE_GRACE: Duration = Duration::from_secs(5);

pub fn parse_stage(s: &str) -> Option<Stage> {
    match s.to_ascii_lowercase().replace(['_', ' '], "-").as_str() {
        "now" => Some(Stage::Now),
        "waiting" | "wait" => Some(Stage::Waiting),
        "later" => Some(Stage::Later),
        "done" => Some(Stage::Done),
        _ => None,
    }
}

/// What moving to a column does to the conversation's window.
#[derive(Debug, PartialEq, Eq)]
enum WindowAction {
    Nothing,
    Freeze,
    Close,
    DiscardFrozen,
    Thaw,
    Wake,
}

/// Waiting and Later park the window; Done ends it; Now brings a parked one back. A
/// frozen conversation has no window to freeze or close, so Done drops its frozen entry
/// instead (the transcript stays).
/// One that sleeps is woken by Now: that is where a `hive wait` is taken back. With no view of
/// it there is no window either, and Done ends its sleep.
fn window_action(stage: Stage, has_window: bool, frozen: bool, asleep: bool) -> WindowAction {
    match (stage, has_window) {
        (Stage::Done, false) if asleep => WindowAction::Close,
        (Stage::Now, _) if asleep => WindowAction::Wake,
        (Stage::Waiting | Stage::Later, true) => WindowAction::Freeze,
        (Stage::Done, true) => WindowAction::Close,
        (Stage::Done, false) if frozen => WindowAction::DiscardFrozen,
        (Stage::Now, false) if frozen => WindowAction::Thaw,
        _ => WindowAction::Nothing,
    }
}

/// Claude's main thread has finished its turn. `shell` counts — only background
/// shells remain, and freezing by hand would end those too. `waiting` does not: that
/// is a prompt open mid-turn.
pub fn turn_ended(status: Option<ClaudeSessionStatus>) -> bool {
    matches!(
        status,
        Some(ClaudeSessionStatus::Idle | ClaudeSessionStatus::Shell)
    )
}

/// The conversation to act on, and whether it is the one running this command.
pub(crate) struct Subject {
    pub(crate) conv: Conversation,
    pub(crate) mid_turn: bool,
}

pub(crate) fn subject(id: Option<String>) -> Result<Subject> {
    let running = crate::cli::fork::running_conversation_id();
    let wanted = id.or_else(|| running.clone()).ok_or_else(|| {
        anyhow!("not inside a Claude conversation — pass --id <uuid> (or use the board / TUI)")
    })?;
    let reg = crate::common::conversations::gather_conversations();
    // Exact id, else an unambiguous prefix (the 8-char ids the board and TUI show).
    let conv = match reg.conversations.get(wanted.as_str()) {
        Some(c) => c.clone(),
        None => {
            let mut hits = reg
                .conversations
                .values()
                .filter(|c| c.id.as_str().starts_with(&wanted));
            match (hits.next(), hits.next()) {
                (Some(c), None) => c.clone(),
                (Some(_), Some(_)) => bail!("'{wanted}' matches several conversations"),
                // A one-shot only sees this machine. Say so when the id is another's.
                _ => match crate::common::federation::elsewhere_note(&wanted) {
                    Some(note) => bail!("{note}: stage, freeze or close it there"),
                    None => bail!("no conversation '{wanted}' that hive can see"),
                },
            }
        }
    };
    let mid_turn = running.as_deref() == Some(conv.id.as_str());
    Ok(Subject { conv, mid_turn })
}

pub fn run_stage(stage: &str, reason: Option<String>, id: Option<String>, now: bool) -> Result<()> {
    let stage = parse_stage(stage)
        .ok_or_else(|| anyhow!("unknown stage '{stage}' — now, waiting, later or done"))?;
    let s = subject(id)?;
    let note = reason.filter(|r| !r.trim().is_empty());
    let id = s.conv.id.as_str().to_string();
    ConversationSidecar::edit(&id, |o| {
        o.stage = Some(stage);
        o.stage_at = Some(chrono::Utc::now().to_rfc3339());
        o.stage_note = note.clone().filter(|_| stage == Stage::Waiting);
    })?;
    let label = serde_json::to_value(stage)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    match (&note, stage) {
        (Some(n), Stage::Waiting) => println!("{} → {label}: {n}", short(&id)),
        (Some(_), _) => println!(
            "{} → {label} (reason ignored — kept only for waiting)",
            short(&id)
        ),
        _ => println!("{} → {label}", short(&id)),
    }
    match window_action(
        stage,
        s.conv.placement.is_some(),
        s.conv.is_frozen(),
        s.conv.is_asleep(),
    ) {
        WindowAction::Nothing => Ok(()),
        WindowAction::Freeze => {
            let freeze_note = match (stage, note) {
                (Stage::Waiting, Some(n)) => format!("Waiting: {n}"),
                (Stage::Waiting, None) => "Waiting".to_string(),
                _ => String::new(),
            };
            freeze_subject(&s, &freeze_note, now)
        }
        WindowAction::Close => close_subject(&s, now, None),
        WindowAction::DiscardFrozen => {
            discard_frozen(&id)?;
            println!("Closed {} — no longer frozen", short(&id));
            Ok(())
        }
        WindowAction::Wake => crate::cli::sleep::run_wake(&id),
        WindowAction::Thaw => {
            let session = crate::common::conversations::reopen_conversation(&s.conv, None)?;
            println!("Thawed {} into {session}", short(&id));
            Ok(())
        }
    }
}

pub fn run_freeze(note: Option<String>, id: Option<String>, now: bool) -> Result<()> {
    let s = subject(id)?;
    freeze_subject(&s, note.as_deref().unwrap_or(""), now)
}

pub fn run_close(id: Option<String>, now: bool, delete_worktree: bool) -> Result<()> {
    let s = subject(id)?;
    if !delete_worktree {
        return close_subject(&s, now, None);
    }
    let wt = own_worktree(&s.conv)?;
    // Never remove yourself while your children are out: their reports and questions
    // come to this conversation.
    let reg = crate::common::conversations::gather_conversations();
    let sidecar = ConversationSidecar::load_strict()?;
    let frozen = FrozenState::load_strict()?;
    let out: Vec<String> = reports::children_of(s.conv.id.as_str(), &sidecar, &reg, &frozen)
        .into_iter()
        .filter(|c| c.standing == reports::Standing::Out)
        .map(|c| c.place)
        .collect();
    if !out.is_empty() {
        bail!(
            "{} still has children out ({}) — wait for them (`hive wait --all`) before \
             removing it",
            short(s.conv.id.as_str()),
            out.join(", ")
        );
    }
    // Asked by another one, such as its manager after the merge: all of it, or nothing. One that
    // closes itself (and its later step, `--now`) is done with its window in any case.
    if !s.mid_turn && !now {
        // First what the deletion itself refuses, which would come after the close.
        crate::cli::worktree::check_deletable(&wt)?;
        let why = at_work(&s.conv).or_else(|| why_kept(&wt, Some(&s.conv)));
        if let Some(why) = why {
            bail!(
                "nothing was closed or deleted: {why}\n  (`--now` closes {} all the same, and \
                 deletes its worktree only when nothing is lost)",
                short(s.conv.id.as_str())
            );
        }
    }
    close_subject(&s, now, Some(wt))
}

/// Is a turn running in `c`, or open at a question, or work in the background? Closing it ends that.
fn at_work(c: &Conversation) -> Option<String> {
    use crate::ipc::messages::SessionStatus;
    match c.status.as_ref().map(|s| &s.status)? {
        SessionStatus::Working | SessionStatus::Unknown => {
            Some(format!("{} is working", short(c.id.as_str())))
        }
        SessionStatus::RunningWorkflow { summary } => Some(format!(
            "{} has work running in the background ({summary})",
            short(c.id.as_str())
        )),
        s if s.blocks_human() => Some(format!("{} waits for an answer", short(c.id.as_str()))),
        _ => None,
    }
}

/// The hive worktree a conversation runs in: the one `hive spawn` recorded, else the
/// registered worktree whose path is its cwd. A project's main checkout is not one.
fn own_worktree(c: &Conversation) -> Result<crate::common::worktree::WorktreeEntry> {
    // Strict: read as empty, a conversation of `hive ask` would delete a checkout not its own.
    let overlay = ConversationSidecar::load_strict()?
        .conversations
        .get(c.id.as_str())
        .cloned()
        .unwrap_or_default();
    if overlay.shared_checkout {
        bail!(
            "{} was started by `hive ask` in a checkout that is not its own ({}) — it is never \
             deleted with the conversation; use `hive close`",
            short(c.id.as_str()),
            overlay.spawn.map_or_else(|| c.cwd.clone(), |s| s.cwd)
        );
    }
    let spawn_cwd = overlay.spawn.map(|s| s.cwd);
    let cwd = spawn_cwd.unwrap_or_else(|| c.cwd.clone());
    let norm = |p: &str| p.trim_end_matches('/').to_string();
    crate::common::worktree::WorktreeState::load_strict()?
        .worktrees
        .into_values()
        .find(|e| norm(&e.path) == norm(&cwd))
        .ok_or_else(|| {
            anyhow!(
                "{} doesn't run in a hive worktree ({cwd}) — nothing to delete; use `hive close`",
                short(c.id.as_str())
            )
        })
}

/// After the window is gone: `hive wt delete` the worktree, unless something would be lost
/// with it ([`why_kept`]). Then it stays, and the reason goes to the output
/// (`after-turn.log` when deferred). The other branches that were made there go too, once they
/// are merged; one that isn't outlives the worktree anyway. `base`: what it was started from.
fn delete_own_worktree(
    wt: &crate::common::worktree::WorktreeEntry,
    base: Option<&str>,
) -> Result<()> {
    use crate::common::prune::{self, Verdict};
    if let Some(why) = why_kept(wt, None) {
        println!("Kept worktree {}/{}: {why}", wt.project_key, wt.branch);
        return Ok(());
    }
    // Before it goes: its own record tells them.
    let mut made = prune::branches_made_in(&wt.path);
    made.retain(|b| *b != wt.branch);
    crate::cli::worktree::run_wt_delete(&wt.project_key, &wt.branch, false, true)?;
    if made.is_empty() {
        return Ok(());
    }
    let projects = crate::common::projects::ProjectRegistry::load_strict()?;
    let Some(project) = projects.projects.get(&wt.project_key) else {
        return Ok(());
    };
    let root = crate::common::projects::expand_tilde(&project.project_root);
    let repo = root.to_string_lossy();
    // As `hive spawn` picks one.
    let base = base.or(project.default_base_branch.as_deref());
    let mut merged = prune::Merged::into(&repo, base.unwrap_or("main"));
    for b in made {
        let gone = match merged.verdict(&b) {
            Verdict::Keep(why) => Err(why),
            Verdict::Remove => {
                prune::git_run(&repo, &["branch", "-D", "--", &b]).map_err(|e| e.to_string())
            }
        };
        match gone {
            Ok(()) => println!("  Removed branch '{b}', which was made there and is merged"),
            Err(why) => println!("  Branch '{b}', which was made there too, stays: {why}"),
        }
    }
    Ok(())
}

/// What deleting this worktree would take with it: another conversation (`hive wt delete`
/// ends its session), commits that are on no remote, uncommitted changes. What can't be
/// read counts as something. Both its branch and `HEAD` are asked: the branch goes too, and
/// another one, or none, may be checked out there. `closing`: the conversation that goes first.
fn why_kept(
    wt: &crate::common::worktree::WorktreeEntry,
    closing: Option<&Conversation>,
) -> Option<String> {
    use crate::common::{instances, prune};
    let dir = std::path::Path::new(&wt.path);
    let others = instances::claudes_at(&wt.session_name, dir).map(|mut all| {
        let pane = closing.and_then(|c| c.placement.as_ref()?.pane_id.as_ref());
        // By both: the view of one that just went to sleep may come up only now.
        all.retain(|i| {
            let same = |c: &Conversation| i.session_id.as_deref() == Some(c.id.as_str());
            pane != Some(&i.pane_id) && !closing.is_some_and(same)
        });
        all
    });
    match others.as_deref() {
        Ok([]) => {}
        Ok([other, ..]) => {
            return Some(format!(
                "another Claude is running there (window {} of '{}')",
                other.window_index, other.session_name
            ))
        }
        Err(e) => return Some(format!("couldn't tell whether a Claude runs there: {e}")),
    }
    let others = crate::common::asleep::sleeping_in(dir).map(|mut all| {
        all.retain(|id| closing.is_none_or(|c| c.id.as_str() != id));
        all
    });
    match others.as_deref() {
        Ok([]) => {}
        Ok([other, ..]) => return Some(format!("{} sleeps there", short(other))),
        Err(e) => {
            return Some(format!(
                "couldn't tell whether a conversation sleeps there: {e}"
            ))
        }
    }
    if let [other, ..] = crate::common::foreman::held_in(dir).as_slice() {
        return Some(format!("foreman runs a conversation there ({other})"));
    }
    for (what, unpushed) in [
        (
            wt.branch.as_str(),
            prune::branch_unpushed(&wt.path, &wt.branch),
        ),
        (
            "HEAD, which is not that branch,",
            prune::head_unpushed(&wt.path),
        ),
    ] {
        match unpushed {
            Some(0) => {}
            Some(n) => {
                return Some(format!(
                    "{n} commit(s) on {what} are on no remote — push, then `hive wt delete {} {}`",
                    wt.project_key, wt.branch
                ))
            }
            None => return Some("couldn't tell whether its commits are pushed".to_string()),
        }
    }
    if prune::has_submodules(&wt.path) {
        return Some("it has submodules, whose commits hive can't check".to_string());
    }
    (!prune::is_clean(&wt.path))
        .then(|| "it has uncommitted changes (or its state can't be read)".to_string())
}

fn close_subject(
    s: &Subject,
    now: bool,
    delete: Option<crate::common::worktree::WorktreeEntry>,
) -> Result<()> {
    let id = s.conv.id.as_str();
    let base = delete.as_ref().and_then(|_| {
        let o = ConversationSidecar::load().conversations.remove(id)?;
        o.spawn?.base
    });
    let then = || match &delete {
        Some(wt) => delete_own_worktree(wt, base.as_deref()),
        None => Ok(()),
    };
    if s.conv.placement.is_none() && s.conv.remote_refusal("close").is_none() {
        // Its view is gone, so there is no window to close: only the sleep ends.
        if s.conv.is_asleep() {
            // Or not up yet: it went to sleep this very moment, at the end of the same turn.
            let asleep = s.conv.asleep.as_deref().and_then(reports::secs_since);
            let just_now = asleep.is_some_and(|s| s < 60);
            if just_now && crate::common::close_unused::close_asked(id, None).is_ok() {
                crate::common::reports::note_ended(id, "closed");
            } else {
                // Says so when it is in a window after all.
                crate::common::asleep::close_unseen(id)?;
            }
            println!("Closed {}, which was asleep", short(id));
            return then();
        }
        // Closed before, with its worktree left. Not one that is set aside.
        let runs = || crate::common::asleep::running_claude(id).is_some();
        if delete.is_some() && !s.conv.is_frozen() && s.conv.in_foreman().is_none() && !runs() {
            println!("{} was closed already", short(id));
            return then();
        }
    }
    let p = placement(&s.conv)?;
    if s.mid_turn && !now {
        let mut args = vec!["close", "--now", "--id", s.conv.id.as_str()];
        if delete.is_some() {
            args.push("--delete-worktree");
        }
        defer(&args)?;
        if let Some(wt) = &delete {
            println!(
                "  Then deletes worktree {}/{} if every commit is pushed, it is clean and no \
                 other Claude runs there (else it stays; the reason goes to \
                 ~/.hive/cache/after-turn.log).",
                wt.project_key, wt.branch
            );
        }
        println!(
            "Will close this window ('{}' window {}) when this turn ends.",
            p.session_name, p.window_index
        );
        println!("  The transcript stays on disk — resumable from the TUI or the board.");
        println!("  End your reply now; anything after it is cut off.");
        return Ok(());
    }
    crate::common::close_unused::close_asked(id, p.pane_id.as_deref())?;
    crate::common::reports::note_ended(id, "closed");
    println!("Closed {}", short(id));
    then()
}

fn freeze_subject(s: &Subject, note: &str, now: bool) -> Result<()> {
    let p = placement(&s.conv)?;
    let id = s.conv.id.as_str();
    if s.mid_turn && !now {
        let mut args = vec!["freeze", "--now", "--id", id];
        if !note.is_empty() {
            args.extend(["--", note]);
        }
        defer(&args)?;
        println!(
            "Will freeze this window ('{}' window {}) when this turn ends.",
            p.session_name, p.window_index
        );
        println!("  Thaw it from the board, the TUI's 💤 list, or `R`.");
        println!("  End your reply now; anything after it is cut off.");
        return Ok(());
    }
    let target = FreezeTarget {
        session_name: p.session_name.clone(),
        window_index: p.window_index.clone(),
        window_name: p.window_name.clone(),
        pane_id: p.pane_id.clone(),
        cwd: s.conv.cwd.clone(),
        claude_session_id: Some(id.to_string()),
        // `hive freeze` acts on a conversation of this machine (see `placement`).
        host: None,
    };
    freeze_window(&target, note)?;
    println!("Froze {} — thaw it from the board or the TUI", short(id));
    Ok(())
}

/// `hive wait --all | --any`: the manager stops running until its children are done.
/// Run from the manager it records the wait and defers to the turn's end; the deferred
/// step (`--now`) checks the wait again and puts it to sleep. When the wait was met in the
/// meantime, or something would be lost with its Claude, it stays awake, and what comes for it
/// is typed as usual.
pub fn run_wait(mode: WaitMode, msg: Option<String>, id: Option<String>, now: bool) -> Result<()> {
    if mode == WaitMode::Reply && !msg.as_deref().is_some_and(reports::is_msg_id) {
        bail!("--reply takes a message id (m_…), as `hive msg` printed it");
    }
    let s = subject(id)?;
    let p = placement(&s.conv)?.clone();
    let id = s.conv.id.as_str().to_string();
    // Before anything is written: the wait it may sleep for stays as it is.
    if s.conv.is_asleep() {
        bail!(
            "{} is asleep already (`hive children --id {}` says what it waits for)",
            short(&id),
            short(&id)
        );
    }
    // A child on another machine reaches this inbox only through its relay.
    crate::common::relay::ensure(&id);
    let inbox = Inbox::of(&id)?;
    let deferred = s.mid_turn && !now;

    // The deferred step finds the wait its first half recorded, and keeps its baseline.
    let recorded = ConversationSidecar::load()
        .conversations
        .get(&id)
        .and_then(|o| o.wait.clone())
        .filter(|w| now && w.mode == mode && w.msg == msg && !w.armed);
    let fresh = recorded.is_none();
    let wait = recorded.unwrap_or_else(|| Wait {
        mode,
        at: chrono::Utc::now().to_rfc3339(),
        baseline: inbox.load().len(),
        armed: false,
        msg: msg.clone(),
    });
    // What it waits for: the question itself, for a reply — it becomes the frozen
    // card's note and the board's Waiting reason.
    let asked = msg.as_deref().and_then(|m| {
        inbox
            .load_sent()
            .into_iter()
            .find(|s| s.id.as_deref() == Some(m))
    });
    if mode == WaitMode::Reply && asked.is_none() {
        bail!(
            "{} sent no message {} — `hive wait --reply` waits for an answer to one of \
             its own",
            short(&id),
            msg.as_deref().unwrap_or("")
        );
    }

    // The wait on record holds messages back for a sleep that is not coming.
    let take_back = || {
        if !fresh {
            let _ = ConversationSidecar::edit(&id, |o| o.wait = None);
        }
    };
    // From here to the sleep nothing else may type into, freeze or wake this manager.
    let _lock = match deferred {
        true => None,
        false => Some(crate::common::asleep::locked(&id).inspect_err(|_| take_back())?),
    };
    let reg = crate::common::conversations::gather_conversations();
    // Strict: "nothing to wait for" and "all have ended" must come from files that were read.
    let files =
        ConversationSidecar::load_strict().and_then(|s| Ok((s, FrozenState::load_strict()?)));
    let (sidecar, frozen) = files.inspect_err(|_| take_back())?;
    let a = reports::assess(&id, &wait, &sidecar, &reg, &frozen);
    let mut out: Vec<String> = a.out().iter().map(|c| c.place.clone()).collect();

    if fresh && mode != WaitMode::Reply {
        if a.children.is_empty() {
            bail!(
                "{} has spawned nothing — there is nothing to wait for",
                short(&id)
            );
        }
        let unread = inbox.load().len().saturating_sub(inbox.state().read);
        if unread > 0 {
            bail!(
                "{unread} unread report(s) — run `hive inbox` first, then decide whether to wait"
            );
        }
        // Nothing comes from a child that waits for this conversation.
        let stuck = match mode {
            WaitMode::All => !a.asks.is_empty(),
            _ => !a.asks.is_empty() && a.asks.len() == a.out().len(),
        };
        if stuck {
            let asks: Vec<String> = a
                .out()
                .iter()
                .filter_map(|c| Some(format!("{} is {}", c.place, a.asks.get(&c.id)?.describe())))
                .collect();
            bail!(
                "answer first (`hive msg --reply-to <id> -- …`), or this wait can't end: {}",
                asks.join("; ")
            );
        }
    }
    if a.met {
        ConversationSidecar::edit(&id, |o| {
            o.wait = None;
            if !fresh {
                o.return_to_now();
            }
        })?;
        if fresh && mode == WaitMode::Reply {
            println!("Not waiting: the reply is already in — run `hive inbox`.");
        } else if fresh {
            println!(
                "Not waiting: every conversation {} spawned has already reported or ended \
                 (`hive children`).",
                short(&id)
            );
        } else {
            // It came true between asking and the turn's end. The window stays; the
            // pointer was held back for this moment.
            println!("wait {}: already met — it stays awake", short(&id));
            let _ = reports::spawn_detached(&["deliver", &id]);
        }
        return Ok(());
    }

    let what = match (mode, &asked) {
        (WaitMode::Reply, Some(q)) => format!(
            "reply to {} from {}: {}",
            q.id.as_deref().unwrap_or("?"),
            q.to.as_deref().map(short).unwrap_or("?"),
            q.gist(60)
        ),
        (WaitMode::All, _) => format!("children: all to report or end — {}", out.join(", ")),
        _ => format!("children: any one of {}", out.join(", ")),
    };
    if mode == WaitMode::Reply {
        out.clear();
        out.push(what.clone());
    }
    if deferred {
        ConversationSidecar::edit(&id, |o| o.wait = Some(wait.clone()))?;
        let mut args = vec!["wait", mode.flag()];
        if let Some(m) = msg.as_deref() {
            args.push(m);
        }
        args.extend(["--now", "--id", &id]);
        if let Err(e) = defer(&args) {
            let _ = ConversationSidecar::edit(&id, |o| o.wait = None);
            return Err(e);
        }
        println!(
            "Will put this conversation to sleep when this turn ends ('{}' window {}, which stays), \
             and wake it when {}.",
            p.session_name,
            p.window_index,
            match mode {
                WaitMode::All => "every child has reported or ended, or one asks something",
                WaitMode::Any => "one child reports or ends",
                WaitMode::Reply => "the reply arrives",
            }
        );
        println!("  waiting for: {}", out.join(", "));
        println!("  A frozen child counts as still out. To wake by hand: Enter in its window.");
        println!(
            "  If something would be lost with it (work in the background, a draft), it stays"
        );
        println!("  awake, and what comes for it is typed as usual.");
        println!("  End your reply now; anything after it is cut off.");
        return Ok(());
    }

    // Armed before Claude goes: a waiter that sees it asleep must also see that it waits.
    ConversationSidecar::edit(&id, |o| {
        o.wait = Some(Wait {
            armed: true,
            ..wait.clone()
        })
    })?;
    if let Err(e) = crate::common::asleep::put_to_sleep_waiting(&id, &reg) {
        // No error: a question sent with `--wait` is sent, and its answer still arrives.
        println!("{e}\n  So it does not wait: what comes for it is typed as usual.");
        ConversationSidecar::edit(&id, |o| o.wait = None)
            .map_err(|e| anyhow!("its wait is still on record, and holds messages back: {e}"))?;
        let _ = reports::spawn_detached(&["deliver", &id]);
        return Ok(());
    }
    // It sleeps by now, and the wait is on record: only the card's column is missing.
    let _ = ConversationSidecar::edit(&id, |o| {
        o.stage = Some(Stage::Waiting);
        o.stage_at = Some(chrono::Utc::now().to_rfc3339());
        o.stage_note = Some(what.clone());
    });
    println!(
        "{} sleeps — waiting ({}) for {}",
        short(&id),
        mode.flag(),
        out.join(", ")
    );
    Ok(())
}

fn placement(c: &Conversation) -> Result<&crate::common::registry::TmuxPlacement> {
    // A remote row's window is on another machine. (The gather above never returns one;
    // this is the check that holds if that ever changes.)
    if let Some(why) = c.remote_refusal("freeze or close") {
        bail!(why);
    }
    c.placement.as_ref().ok_or_else(|| {
        if let Some(there) = c.in_foreman() {
            return anyhow!("{} is {there}: it has no window here", short(c.id.as_str()));
        }
        anyhow!(
            "{} isn't running in a tmux window here",
            short(c.id.as_str())
        )
    })
}

/// Hand `hive <args>` to a waiter on the tmux server that runs it once this turn ends.
/// `run-shell -b` runs in the server, not this pane, so it survives the window it
/// kills. Output goes to `after-turn.log` — a failure there has no window to land in.
pub(crate) fn defer(args: &[&str]) -> Result<()> {
    if std::env::var_os("TMUX").is_none() {
        bail!("not inside tmux — nothing to defer to; pass --now");
    }
    let pid: u32 = std::env::var("CLAUDE_PID")
        .ok()
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| {
            anyhow!("$CLAUDE_PID is unset, so the turn's end can't be watched — pass --now")
        })?;
    let exe = std::env::current_exe()?;
    let hive = sh_quote(&exe.to_string_lossy());
    let rest: Vec<String> = args.iter().map(|a| sh_quote(a)).collect();
    let log = crate::common::persistence::cache_dir()
        .map(|d| d.join("after-turn.log"))
        .ok_or_else(|| anyhow!("no cache dir"))?;
    let cmd = deferred_command(
        &hive,
        pid,
        &rest.join(" "),
        &sh_quote(&log.to_string_lossy()),
    );
    let ok = crate::common::tmux::command()
        .args(["run-shell", "-b", &cmd])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        bail!("tmux refused the deferred command — pass --now to act immediately");
    }
    Ok(())
}

/// The shell line the waiter runs. Pure, so its shape is testable.
fn deferred_command(hive: &str, pid: u32, rest: &str, log: &str) -> String {
    format!("{{ date; {hive} wait-turn {pid} && {hive} {rest}; }} >> {log} 2>&1",)
}

/// `hive wait-turn <pid>` (hidden): block until Claude `pid` ends its turn. Exits
/// non-zero if the process goes away or the timeout passes — the caller's `&&` then
/// does nothing, which is the safe direction.
pub fn run_wait_turn(pid: u32, timeout_secs: Option<u64>) -> Result<()> {
    let timeout = Duration::from_secs(timeout_secs.unwrap_or(TURN_TIMEOUT_SECS));
    let start = Instant::now();
    let mut seen_busy = false;
    let mut runs: Option<String> = None;
    loop {
        let Some(rec) = claude_sessions::for_pid(pid) else {
            let sleeps = |id: &String| {
                let all = ConversationSidecar::load().conversations;
                all.get(id).is_some_and(|o| o.asleep.is_some())
            };
            if runs.as_ref().is_some_and(sleeps) {
                println!("claude {pid}: turn ended, and it was put to sleep");
                return Ok(());
            }
            bail!("claude {pid} is gone — nothing to wait for");
        };
        runs = rec.session_id.clone();
        if !turn_ended(rec.status) {
            seen_busy = true;
        } else if seen_busy || start.elapsed() >= STALE_GRACE {
            println!(
                "claude {pid}: turn ended after {:.1}s",
                start.elapsed().as_secs_f32()
            );
            return Ok(());
        }
        if start.elapsed() >= timeout {
            bail!(
                "claude {pid}: turn still running after {}s — giving up",
                timeout.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

fn short(id: &str) -> &str {
    &id[..id.len().min(8)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_that_does_something_is_not_removed_by_another() {
        use crate::ipc::messages::SessionStatus as S;
        let why = |status: Option<S>| {
            let status = status.map(|s| serde_json::json!({"status": s, "needs_attention": false}));
            let c =
                serde_json::json!({"id": "x", "cwd": "/p", "lifecycle": "Live", "status": status});
            at_work(&serde_json::from_value(c).unwrap())
        };
        assert_eq!(why(None), None, "asleep or closed");
        assert_eq!(why(Some(S::Waiting)), None);
        assert!(why(Some(S::Working)).unwrap().contains("is working"));
        assert!(why(Some(S::PlanReview))
            .unwrap()
            .contains("waits for an answer"));
        let summary = "1 shell".to_string();
        let busy = why(Some(S::RunningWorkflow { summary })).unwrap();
        assert!(busy.contains("in the background (1 shell)"), "{busy}");
    }

    #[test]
    fn stages_parse_with_the_spellings_people_type() {
        assert_eq!(parse_stage("now"), Some(Stage::Now));
        assert_eq!(parse_stage("Waiting"), Some(Stage::Waiting));
        assert_eq!(parse_stage("later"), Some(Stage::Later));
        assert_eq!(parse_stage("DONE"), Some(Stage::Done));
        assert_eq!(parse_stage("unsorted"), None);
    }

    #[test]
    fn each_column_does_the_right_thing_to_the_window() {
        use WindowAction::*;
        assert_eq!(window_action(Stage::Now, true, false, false), Nothing);
        assert_eq!(window_action(Stage::Waiting, true, false, false), Freeze);
        assert_eq!(window_action(Stage::Later, true, false, false), Freeze);
        assert_eq!(window_action(Stage::Done, true, false, false), Close);
        // Already frozen: nothing more to park, and Done has no window to close.
        assert_eq!(window_action(Stage::Later, false, true, false), Nothing);
        assert_eq!(
            window_action(Stage::Done, false, true, false),
            DiscardFrozen
        );
        assert_eq!(window_action(Stage::Now, false, true, false), Thaw);
        assert_eq!(window_action(Stage::Now, false, false, false), Nothing);
        // Asleep with no view of it: there is something to end, and nothing to park.
        assert_eq!(window_action(Stage::Done, false, false, true), Close);
        assert_eq!(window_action(Stage::Later, false, false, true), Nothing);
        assert_eq!(window_action(Stage::Now, false, false, true), Wake);
        assert_eq!(window_action(Stage::Now, true, false, true), Wake);
        // Already closed.
        assert_eq!(window_action(Stage::Done, false, false, false), Nothing);
    }

    #[test]
    fn overlays_written_with_the_old_columns_still_read() {
        for (old, new) in [
            ("todo", Stage::Now),
            ("in_progress", Stage::Now),
            ("blocked", Stage::Waiting),
            ("planning", Stage::Later),
            ("done", Stage::Done),
        ] {
            let got: Stage = serde_json::from_value(serde_json::json!(old)).unwrap();
            assert_eq!(got, new, "{old}");
        }
    }

    #[test]
    fn a_turn_ends_at_idle_or_shell_never_at_a_prompt() {
        assert!(turn_ended(Some(ClaudeSessionStatus::Idle)));
        assert!(turn_ended(Some(ClaudeSessionStatus::Shell)));
        // A permission prompt or question is mid-turn: killing then loses the answer.
        assert!(!turn_ended(Some(ClaudeSessionStatus::Waiting)));
        assert!(!turn_ended(Some(ClaudeSessionStatus::Busy)));
        // A status we can't read is not "ended".
        assert!(!turn_ended(None));
    }

    #[test]
    fn the_deferred_action_only_runs_if_the_wait_succeeds() {
        let cmd = deferred_command("'/bin/hive'", 42, "'freeze' '--now'", "'/tmp/l'");
        // `&&`: a timeout or a vanished process must not go on to kill a window.
        assert!(cmd.contains("'/bin/hive' wait-turn 42 && '/bin/hive' 'freeze' '--now'"));
        assert!(cmd.ends_with(">> '/tmp/l' 2>&1"));
    }
}
