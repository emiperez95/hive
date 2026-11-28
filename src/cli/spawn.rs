//! `hive spawn` / `report` / `inbox` / `children` (+ the hidden `deliver`): a manager
//! conversation hands a piece of work to a FRESH conversation in a new worktree and is
//! told when it is done. The model and what was measured: `common/reports.rs`.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};

use crate::common::fork::{launch, new_uuid, ForkSource, ForkTarget};
use crate::common::projects::ProjectRegistry;
use crate::common::registry::{resolve_parent, Conversation, ConversationSidecar, SpawnInfo};
use crate::common::reports::{self, short, Gate, GitFacts, Inbox, Report};
use crate::common::tmux::{
    cat_arg, exact_window, prompt_dir, sh_quote, write_prompt_file, TYPED_COMMAND_MAX,
};
use crate::common::worktree::WorktreeState;

/// How long a waiter keeps trying to reach a manager that sits on an open prompt.
/// Long, because the prompt is waiting on a human who may be away; the inbox holds
/// the report either way.
const DELIVER_TIMEOUT_SECS: u64 = 12 * 60 * 60;

pub struct SpawnArgs {
    pub project: String,
    pub branch: String,
    pub base: Option<String>,
    pub from: Option<String>,
    pub switch: bool,
    pub brief: Option<String>,
}

pub fn run_spawn(args: SpawnArgs) -> Result<()> {
    // Resolved like every other id argument: the 8-char form is what hive prints, and
    // a prefix stored as `reports_to` would be a link nothing can follow.
    let manager = resolve_id(args.from.clone(), "--from")?;
    let task = text_arg(args.brief)?
        .ok_or_else(|| anyhow!("no brief — say what the work is after `--` (or `-` for stdin)"))?;
    let projects = ProjectRegistry::load();
    let config = projects.projects.get(&args.project).ok_or_else(|| {
        anyhow!(
            "no registered project '{}' (see `hive project list`)",
            args.project
        )
    })?;
    let startup = config.startup_command.clone();

    // Branch off what the manager has checked out when it lives in the same project:
    // the work comes back to that branch. Another project → its own default base. The
    // fallbacks are `wt new`'s own, resolved HERE so the name recorded for the report is
    // the name the worktree was actually created from.
    let base = args
        .base
        .clone()
        .or_else(|| {
            let cwd = ForkSource::locate(&manager).ok()?.cwd;
            let parent = resolve_parent(&cwd, &WorktreeState::load(), &projects)?;
            (parent.split('/').next() == Some(args.project.as_str()))
                .then(|| crate::cli::fork::current_branch(&cwd).ok())
                .flatten()
        })
        .or_else(|| config.default_base_branch.clone())
        .unwrap_or_else(|| "main".to_string());

    let session = crate::cli::worktree::run_wt_new(
        &args.project,
        &args.branch,
        Some(&base),
        false, // existing branch
        "worktree",
        None,  // prompt — ours is typed below, under the minted id
        false, // auto-approve
        true,  // no startup command
    )?;
    let key = WorktreeState::make_key(&args.project, &args.branch);
    let mut dst = ForkTarget::registered(&key)?;
    dst.session = session;
    dst.fresh_session = true;

    let id = new_uuid()?;
    let prompt = reports::brief(&manager, &dst.cwd, &args.branch, &task);
    let command = spawn_command(startup.as_deref(), &id, &park_prompt(&id, &prompt)?);

    // Before launch, like `forked_from`: the id is ours, so the link exists from the
    // child's first moment — a report can never arrive from an unknown child.
    let start = crate::common::gitcmd::read_only(&dst.cwd, &["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty());
    ConversationSidecar::edit(&id, |o| {
        o.reports_to = Some(manager.clone());
        o.spawn = Some(SpawnInfo {
            cwd: dst.cwd.clone(),
            base: Some(base.clone()),
            start,
        });
    })?;
    launch(&dst, &command)?;

    println!("Spawned {} → reports to {}", short(&id), short(&manager));
    println!("  running in '{}'", dst.session);
    println!("  at {}", dst.cwd);
    println!("  it will run `hive report` when finished; `hive children` shows where it stands");
    if args.switch && std::env::var_os("TMUX").is_some() {
        crate::common::tmux::switch_to_session(&dst.session);
    }
    Ok(())
}

/// The prompt as one shell word: read back from `prompts/<id>.txt` (typed input is cut
/// at about 1,024 bytes, and the brief's footer alone is most of that). If the file
/// can't be written the prompt is typed on one line — or refused when even that would
/// be cut, rather than report a child whose command never ran.
fn park_prompt(id: &str, prompt: &str) -> Result<String> {
    let why = match prompt_dir().map(|d| d.join(format!("{id}.txt"))) {
        Some(f) => match write_prompt_file(&f, prompt) {
            Ok(()) => return Ok(cat_arg(&f)),
            Err(e) => format!("couldn't write the brief to {}: {e}", f.display()),
        },
        None => "no hive cache directory to hold the brief".to_string(),
    };
    // Typed by `send-keys`, where a newline is an Enter.
    let one_line = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let word = sh_quote(&one_line);
    if word.len() + 64 > TYPED_COMMAND_MAX {
        bail!(
            "{why}, and the brief is too long to type ({} bytes)",
            word.len()
        );
    }
    eprintln!("hive spawn: {why}; typing it instead");
    Ok(word)
}

/// The command typed into the new worktree's shell. The project's startup command is
/// kept when it is a `claude` invocation (its flags are how that project runs Claude);
/// anything else — an editor, a server — is not what a spawned conversation is.
fn spawn_command(startup: Option<&str>, id: &str, prompt_word: &str) -> String {
    let claude = startup
        .map(|s| s.replace("claude -c", "claude"))
        .map(|s| s.trim().to_string())
        .filter(|s| s.split_whitespace().next() == Some("claude"))
        // `--resume` / `--continue` would make it someone else's conversation.
        .filter(|s| {
            !["--resume", "--continue", " -r "]
                .iter()
                .any(|f| s.contains(f))
        })
        .unwrap_or_else(|| "claude".to_string());
    format!("{claude} --session-id {id} {prompt_word}")
}

pub fn run_report(id: Option<String>, summary: Option<String>) -> Result<()> {
    let explicit = id.is_some();
    let child = resolve_id(id, "--id")?;
    let summary = text_arg(summary)?.ok_or_else(|| {
        anyhow!("no summary — say what was done after `--` (or `-` to read it from stdin)")
    })?;
    let overlay = ConversationSidecar::load()
        .conversations
        .get(&child)
        .cloned()
        .unwrap_or_default();
    let manager = overlay.reports_to.clone().ok_or_else(|| {
        anyhow!(
            "conversation {} reports to no one — only one started by `hive spawn` does",
            short(&child)
        )
    })?;
    // Where the work is: what spawn recorded, else the transcript's launch dir. This
    // shell's own directory only when it IS the child's shell — with `--id` it belongs
    // to whoever is asking, and its branch would be reported as the child's.
    let cwd = overlay
        .spawn
        .as_ref()
        .map(|s| s.cwd.clone())
        .or_else(|| ForkSource::locate(&child).ok().map(|s| s.cwd))
        .or_else(|| {
            (!explicit)
                .then(|| std::env::current_dir().ok())
                .flatten()
                .map(|p| p.to_string_lossy().into_owned())
        });
    let report = Report {
        child: child.clone(),
        at: chrono::Utc::now().to_rfc3339(),
        summary,
        parent: cwd
            .as_deref()
            .and_then(|c| resolve_parent(c, &WorktreeState::load(), &ProjectRegistry::load())),
        git: cwd
            .as_deref()
            .and_then(|c| GitFacts::probe(c, overlay.spawn.as_ref())),
        cwd: cwd.unwrap_or_else(|| "(unknown)".to_string()),
    };
    let inbox = Inbox::of(&manager)?;
    inbox.append(&report)?;
    ConversationSidecar::edit(&child, |o| o.reported_at = Some(report.at.clone()))?;

    println!("Reported to manager {}.", short(&manager));
    match &report.git {
        Some(g) => {
            println!("  {}", g.line());
            if g.dirty + g.untracked > 0 {
                println!("  ! uncommitted work is not on the branch — commit it and report again");
            }
        }
        None => println!("  ! the worktree's git state could not be read — the report says so"),
    }
    // The pointer is a nudge; the report is already safe in the inbox.
    match reports::spawn_detached(&["deliver", &manager]) {
        Ok(()) => println!("  the manager is being told; your part is done — end your turn"),
        Err(e) => println!("  saved to its inbox, but the nudge couldn't start ({e})"),
    }
    Ok(())
}

/// `hive deliver <manager>` (hidden): type ONE pointer line for everything in the
/// manager's inbox it hasn't been told about — as soon as that is safe. Idempotent:
/// with nothing unannounced it does nothing. `appear`: for this many seconds a manager
/// with no window is "not up yet" (just thawed) rather than gone.
pub fn run_deliver(manager: &str, appear_secs: u64, timeout_secs: Option<u64>) -> Result<()> {
    let inbox = Inbox::of(manager)?;
    let timeout = Duration::from_secs(timeout_secs.unwrap_or(DELIVER_TIMEOUT_SECS));
    let appear = Duration::from_secs(appear_secs);
    let start = Instant::now();
    // The pointer is sitting in the manager's input box, typed by us and not yet
    // submitted: the next pass presses Enter instead of typing it a second time.
    let mut typed = false;
    let mut tries = 0;
    loop {
        if inbox.unannounced() == 0 {
            println!("deliver {}: nothing unannounced", short(manager));
            return Ok(());
        }
        // No lock → another waiter is on this manager; it re-reads the inbox every
        // pass, so it will see our report. Stay until that is true.
        if let Some(_lock) = inbox.try_lock() {
            let reg = crate::common::conversations::gather_conversations();
            let conv = reg.conversations.get(manager);
            let placed = conv.and_then(|c| c.placement.as_ref());
            // Claude's own record must exist: a window whose Claude is still loading
            // reads as idle from the transcript, and its startup dialogs eat keys.
            let up = crate::common::claude_sessions::load_all()
                .iter()
                .any(|s| s.session_id.as_deref() == Some(manager) && s.status.is_some());
            let status = conv.and_then(|c| c.status.as_ref()).filter(|_| up);
            match (reports::gate(placed.is_some(), status), placed) {
                (Gate::Send, Some(p)) => {
                    let all = inbox.load();
                    let state = inbox.state();
                    let from = state.notified.max(state.read).min(all.len());
                    let new: Vec<&Report> = all[from..].iter().flatten().collect();
                    let target = p
                        .pane_id
                        .clone()
                        .unwrap_or_else(|| exact_window(&p.session_name, &p.window_index));
                    let outcome = if new.is_empty() {
                        // Only unreadable lines: nothing to say, but they are accounted for.
                        Announced::Submitted
                    } else {
                        announce(manager, &target, &reports::pointer(&new), typed)?
                    };
                    match outcome {
                        // The ONLY path that moves the cursor: a report is "announced"
                        // when the manager's transcript holds the pointer, not when we
                        // pressed keys.
                        Announced::Submitted => {
                            let n = all.len();
                            inbox.update_state(|s| s.notified = s.notified.max(n))?;
                            typed = false;
                            tries = 0;
                            println!(
                                "deliver {}: announced {} report(s) in {target} after {:.0}s",
                                short(manager),
                                new.len(),
                                start.elapsed().as_secs_f32()
                            );
                            continue;
                        }
                        Announced::PromptOpened => {
                            typed = true;
                            println!(
                                "deliver {}: a prompt opened in {target}; holding",
                                short(manager)
                            );
                        }
                        Announced::NoReceipt => {
                            tries += 1;
                            // After an Enter-only pass found nothing, the text is not
                            // there any more (a dialog can clear the box): type it again.
                            typed = !typed;
                            if tries >= MAX_ANNOUNCE_TRIES {
                                bail!(
                                    "deliver {}: typed into {target} {tries} times and the \
                                     transcript never showed it — the reports stay unannounced \
                                     in its inbox",
                                    short(manager)
                                );
                            }
                        }
                    }
                }
                (Gate::Gone, _) if start.elapsed() >= appear => {
                    println!(
                        "deliver {}: no window — kept in its inbox until it is thawed or resumed",
                        short(manager)
                    );
                    return Ok(());
                }
                _ => {}
            }
        }
        if start.elapsed() >= timeout {
            bail!(
                "deliver {}: still not safe to type after {}s — the reports stay in its inbox",
                short(manager),
                timeout.as_secs()
            );
        }
        // Quick at first (a prompt is usually answered soon, a thawed Claude is up in
        // seconds), then slow: each pass is a registry gather.
        let nap = if start.elapsed() < Duration::from_secs(120) {
            2
        } else {
            15
        };
        std::thread::sleep(Duration::from_secs(nap));
    }
}

/// The marker every pointer starts with — what [`announce`] looks for in the
/// manager's transcript to know the line was submitted.
const POINTER_MARK: &str = "[hive report]";

/// Passes that end with no receipt before a waiter gives up (the reports stay
/// unannounced; the next report, thaw or resume starts a new waiter).
const MAX_ANNOUNCE_TRIES: u32 = 4;

/// What became of one attempt to put the pointer in front of the manager.
#[derive(Debug, PartialEq, Eq)]
enum Announced {
    /// The manager's transcript holds the pointer.
    Submitted,
    /// A prompt opened before Enter could be pressed: the text is typed, unsent.
    PromptOpened,
    /// Typed and entered, and the transcript shows nothing.
    NoReceipt,
}

/// Type the pointer and make sure it was SUBMITTED. Measured: typed the moment a
/// prompt closed, the text reached the input box and the Enter did not submit it — the
/// pointer sat there unsent. A submitted line is in the transcript at once (as a user
/// message, or a `queue-operation` when mid-turn), so that is the receipt: no receipt,
/// press Enter again — unless a prompt has opened meanwhile, where Enter is an answer.
/// `already_typed`: an earlier pass left the text in the box; only Enter is needed.
fn announce(manager: &str, target: &str, text: &str, already_typed: bool) -> Result<Announced> {
    // No transcript, no receipt to look for — and typing blind is how a report gets
    // marked delivered when it wasn't.
    let transcript = crate::common::jsonl::find_jsonl_by_session_id_anywhere(manager)
        .ok_or_else(|| anyhow!("no transcript for {manager}: can't confirm a delivery"))?;
    let before = std::fs::metadata(&transcript).map(|m| m.len()).unwrap_or(0);
    let key = |args: &[&str]| {
        std::process::Command::new("tmux")
            .arg("send-keys")
            .args(["-t", target])
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    // `-l`: nothing in the text is read as a key name. Enter is its own key, after a
    // beat — sent on the heels of the text it can be taken as part of a paste.
    if !already_typed && !key(&["-l", text]) {
        bail!("couldn't type into {target}");
    }
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(200));
        let blocked = crate::common::claude_sessions::load_all().iter().any(|s| {
            s.session_id.as_deref() == Some(manager)
                && s.status == Some(crate::common::claude_sessions::ClaudeSessionStatus::Waiting)
        });
        if blocked {
            return Ok(Announced::PromptOpened);
        }
        if !key(&["Enter"]) {
            bail!("couldn't press Enter in {target}");
        }
        std::thread::sleep(Duration::from_millis(1500));
        if grew_with(&transcript, before, POINTER_MARK) {
            return Ok(Announced::Submitted);
        }
    }
    Ok(Announced::NoReceipt)
}

/// Does what was appended to `path` after byte `from` contain `needle`?
fn grew_with(path: &std::path::Path, from: u64, needle: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = Vec::new();
    if f.seek(SeekFrom::Start(from)).is_err() || f.read_to_end(&mut buf).is_err() {
        return false;
    }
    String::from_utf8_lossy(&buf).contains(needle)
}

pub fn run_inbox(id: Option<String>, all: bool, peek: bool) -> Result<()> {
    let manager = resolve_id(id, "--id")?;
    let inbox = Inbox::of(&manager)?;
    let reports = inbox.load();
    let state = inbox.state();
    let from = if all {
        0
    } else {
        state.read.min(reports.len())
    };
    let shown: Vec<&Report> = reports[from..].iter().flatten().collect();
    if shown.is_empty() {
        match reports.len() {
            0 => println!("No reports for {}.", short(&manager)),
            n => println!(
                "No new reports for {} ({n} read — `--all` shows them).",
                short(&manager)
            ),
        }
    }
    for r in &shown {
        println!("{}", render(r));
    }
    if !peek && state.read < reports.len() {
        let n = reports.len();
        inbox.update_state(|s| s.read = s.read.max(n))?;
    }
    Ok(())
}

fn render(r: &Report) -> String {
    let mut s = format!(
        "── report from {} · {} · {}\n",
        short(&r.child),
        r.parent.as_deref().unwrap_or("(no project)"),
        crate::common::frozen::relative_time(&r.at),
    );
    match &r.git {
        Some(g) => s.push_str(&format!("   {}\n", g.line())),
        None => s.push_str("   (git state could not be read)\n"),
    }
    s.push_str(&format!("   worktree {}\n\n", r.cwd));
    for line in r.summary.trim().lines() {
        s.push_str(&format!("   {line}\n"));
    }
    s
}

/// Where a spawned conversation stands, for `hive children`. A Stop hook can't say
/// "finished" (it fires at every turn end), so the one state worth a name is the gap:
/// idle with no report.
fn child_state(conv: Option<&Conversation>, reported_at: Option<&str>) -> String {
    use crate::ipc::messages::SessionStatus;
    let reported = reported_at.map(|at| {
        format!(
            "reported {}",
            crate::common::frozen::relative_time(at).trim()
        )
    });
    let Some(c) = conv else {
        return reported.unwrap_or_else(|| "gone — never reported".into());
    };
    if c.placement.is_none() {
        let how = if c.is_frozen() { "frozen" } else { "closed" };
        return match reported {
            Some(r) => format!("{r} · {how}"),
            None => format!("{how} — NOT reported"),
        };
    }
    match c.status.as_ref().map(|s| &s.status) {
        Some(s) if s.blocks_human() => "blocked — needs a human".into(),
        Some(SessionStatus::Waiting) | None => match reported {
            Some(r) => format!("{r} · idle"),
            None => "idle — NOT reported".into(),
        },
        Some(_) => match reported {
            Some(r) => format!("working (last {r})"),
            None => "working".into(),
        },
    }
}

pub fn run_children(id: Option<String>) -> Result<()> {
    let manager = resolve_id(id, "--id")?;
    let sidecar = ConversationSidecar::load();
    let mut kids: Vec<_> = sidecar
        .conversations
        .iter()
        .filter(|(_, o)| o.reports_to.as_deref() == Some(manager.as_str()))
        .collect();
    if kids.is_empty() {
        println!("{} has spawned nothing.", short(&manager));
        return Ok(());
    }
    let reg = crate::common::conversations::gather_conversations();
    kids.sort_by_key(|(id, o)| (o.parent.clone(), (*id).clone()));
    for (id, o) in kids {
        let conv = reg.conversations.get(id.as_str());
        let place = conv
            .and_then(|c| c.parent.clone())
            .or_else(|| o.parent.clone())
            .unwrap_or_else(|| "(no project)".into());
        println!(
            "{}  {:<28}  {}",
            short(id),
            place,
            child_state(conv, o.reported_at.as_deref())
        );
    }
    let unread = Inbox::of(&manager).map_or(0, |i| i.load().len().saturating_sub(i.state().read));
    if unread > 0 {
        println!("\n{unread} unread report(s) — `hive inbox`");
    }
    Ok(())
}

/// The conversation a command is about: the id given with `flag` (full, or a prefix of
/// one hive can see), else the one running this. Always a full conversation id — it
/// becomes an overlay key and an inbox file name.
fn resolve_id(id: Option<String>, flag: &str) -> Result<String> {
    use crate::common::process::is_uuidish;
    let Some(wanted) = id.map(|w| w.trim().to_string()) else {
        return crate::cli::fork::running_conversation_id()
            .filter(|r| is_uuidish(r))
            .ok_or_else(|| anyhow!("not inside a Claude conversation — pass {flag} <uuid>"));
    };
    if is_uuidish(&wanted) {
        return Ok(wanted);
    }
    if wanted.is_empty() || !wanted.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        bail!("'{wanted}' is not a conversation id ({flag} takes a uuid or a prefix of one)");
    }
    let reg = crate::common::conversations::gather_conversations();
    let mut hits = reg
        .conversations
        .keys()
        .filter(|k| k.starts_with(&wanted) && is_uuidish(k));
    match (hits.next(), hits.next()) {
        (Some(k), None) => Ok(k.clone()),
        (Some(_), Some(_)) => bail!("'{wanted}' matches several conversations"),
        _ => bail!("no conversation '{wanted}' that hive can see"),
    }
}

/// A trailing free-text argument; `-` reads stdin (a brief or a summary is often long
/// and multi-line). Blank is `None`.
fn text_arg(arg: Option<String>) -> Result<Option<String>> {
    let text = match arg.as_deref().map(str::trim) {
        Some("-") => {
            let mut s = String::new();
            std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
            s
        }
        Some(t) => t.to_string(),
        None => return Ok(None),
    };
    Ok(Some(text.trim().to_string()).filter(|t| !t.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "38139292-442c-47ff-8169-51a81aae73fa";

    #[test]
    fn a_spawn_starts_a_fresh_conversation_under_the_minted_id() {
        let cmd = spawn_command(None, ID, "'do it'");
        assert_eq!(cmd, format!("claude --session-id {ID} 'do it'"));
        // Not a fork: nothing is resumed.
        assert!(!cmd.contains("--resume") && !cmd.contains("--fork-session"));
        // …and the window is attributed to that id even with no session record yet.
        assert_eq!(
            crate::common::process::parse_resume_id(&cmd).as_deref(),
            Some(ID)
        );
    }

    #[test]
    fn the_projects_claude_flags_are_kept_and_a_non_claude_startup_is_not() {
        let with = |s| spawn_command(Some(s), ID, "'x'");
        assert_eq!(
            with("claude -c --permission-mode auto"),
            format!("claude --permission-mode auto --session-id {ID} 'x'")
        );
        assert!(with("nvim .").starts_with("claude --session-id"));
        // A startup that resumes something would not be a fresh conversation.
        assert!(with("claude --resume abc").starts_with("claude --session-id"));
    }

    #[test]
    fn a_brief_mentioning_resume_does_not_steal_the_windows_identity() {
        let cmd = spawn_command(
            None,
            ID,
            "'never run claude --resume 41ba8d5c-93d7-4545-9b49-784a401ec8d6 here'",
        );
        assert_eq!(
            crate::common::process::parse_resume_id(&cmd).as_deref(),
            Some(ID)
        );
    }

    #[test]
    fn the_receipt_is_only_what_was_appended_after_typing() {
        let f = std::env::temp_dir().join(format!("hive-receipt-{}", std::process::id()));
        // An OLDER pointer already in the transcript is not a receipt for this one.
        std::fs::write(&f, "old [hive report] line\n").unwrap();
        let before = std::fs::metadata(&f).unwrap().len();
        assert!(!grew_with(&f, before, POINTER_MARK));
        let mut text = std::fs::read_to_string(&f).unwrap();
        text.push_str("{\"content\":\"[hive report] a spawned…\"}\n");
        std::fs::write(&f, text).unwrap();
        assert!(grew_with(&f, before, POINTER_MARK));
        assert!(reports::pointer(&[]).starts_with(POINTER_MARK));
        let _ = std::fs::remove_file(&f);
    }

    #[test]
    fn a_child_with_no_window_and_no_report_is_called_out() {
        assert_eq!(child_state(None, None), "gone — never reported");
        assert!(child_state(None, Some("2026-01-01T00:00:00Z")).starts_with("reported "));
    }
}
