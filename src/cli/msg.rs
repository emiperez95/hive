//! `hive msg` and `hive mode`: messages between conversations, and the conversation
//! modes. The spec is `docs/messages.md`; the inbox, its locks and the delivery
//! are `common/reports.rs`' — a message travels exactly like a report (inbox line,
//! then the `hive deliver` waiter types a pointer when that is safe).

use anyhow::{anyhow, bail, Result};

use crate::cli::spawn::{resolve_id, text_arg};
use crate::common::modes::{self, Mode};
use crate::common::process::is_uuidish;
use crate::common::registry::ConversationSidecar;
use crate::common::relay;
use crate::common::reports::{self, short, Inbox, Kind, Report, WaitMode};

pub struct MsgArgs {
    pub to: Option<String>,
    pub reply_to: Option<String>,
    pub reply_needed: bool,
    pub wait: bool,
    pub thread: Option<String>,
    pub id: Option<String>,
    pub text: Option<String>,
}

pub fn run_msg(args: MsgArgs) -> Result<()> {
    let me = resolve_id(args.id.clone(), "--id")?;
    let body = text_arg(args.text.clone())?
        .ok_or_else(|| anyhow!("no text — say it after `--` (or `-` to read it from stdin)"))?;
    if args.wait {
        // The wait needs it, and the message would be sent by then.
        crate::common::frozen::FrozenState::load_strict()?;
    }
    let mut via: Option<String> = None;
    let (to, thread, reply_to) = match &args.reply_to {
        Some(rid) => {
            if !reports::is_msg_id(rid) {
                bail!("'{rid}' is not a message id (m_…)");
            }
            let inbox = Inbox::of(&me)?;
            let is_it = |r: &Report| r.id.as_deref() == Some(rid.as_str());
            let received = inbox.load().into_iter().flatten().find(is_it);
            // Its own question: this closes it for whoever was asked (`reports::owed`).
            let own = || inbox.load_sent().into_iter().find(is_it);
            let received = received.or_else(own);
            if received
                .as_ref()
                .is_some_and(|r| r.child == me && !r.reply_needed)
            {
                bail!("{rid} is your own message and asked for no reply: nothing to settle");
            }
            let orig = received.ok_or_else(|| {
                anyhow!("{} neither received nor sent a message {rid}", short(&me))
            })?;
            let thread = orig.thread.clone().or(orig.id.clone());
            // A line the relay brought in from another machine is answered there.
            via = orig.host.clone();
            let to = if orig.child == me {
                orig.to
                    .ok_or_else(|| anyhow!("{rid} does not say who it was sent to"))?
            } else {
                orig.child
            };
            if !is_uuidish(&to) {
                bail!("{rid} came from hive itself — there is no one to reply to");
            }
            (to, thread, Some(rid.clone()))
        }
        None => {
            let addr = args.to.as_deref().ok_or_else(|| {
                anyhow!("say who to: a conversation id, `parent` or `child:<branch>`")
            })?;
            if let Some(t) = &args.thread {
                if !reports::is_msg_id(t) {
                    bail!("--thread takes a message id (m_…)");
                }
            }
            (resolve_address(addr, &me)?, args.thread.clone(), None)
        }
    };
    if to == me {
        bail!("that address is this conversation itself");
    }
    // A child started on another machine (`hive ask <project>@<remote>`): its record here
    // says where. Strict: taken for one of this machine, the message would lie in an inbox here
    // that nobody reads.
    let remote = ConversationSidecar::load_strict()?
        .conversations
        .get(&to)
        .and_then(|o| o.remote.clone())
        .or(via);
    // Filed, it would lie in an inbox that foreman does not read.
    if remote.is_none() {
        crate::common::foreman::check(&to).map_err(|e| anyhow!("not sent: {e}"))?;
    }
    let id = reports::new_msg_id();
    let reply_needed = args.reply_needed || args.wait;
    let msg = Report {
        id: Some(id.clone()),
        kind: Some(Kind::Msg),
        child: me.clone(),
        to: Some(to.clone()),
        thread: Some(thread.unwrap_or_else(|| id.clone())),
        reply_to,
        reply_needed,
        at: chrono::Utc::now().to_rfc3339(),
        summary: body,
        parent: place_of(&me),
        cwd: String::new(),
        git: None,
        shared: false,
        ended: None,
        host: remote.clone(),
    };
    if let Some(remote) = &remote {
        return send_remote(&me, &to, remote, msg, args.wait);
    }
    Inbox::of(&to)?.append(&msg)?;
    // The copy is what "owed" and `hive wait --reply` read; the message is delivered
    // either way, so a failure here is said, not fatal.
    if let Err(e) = Inbox::of(&me).and_then(|i| i.append_sent(&msg)) {
        eprintln!("hive msg: sent, but couldn't keep a copy ({e}) — `--wait` can't find it");
    }
    println!(
        "Sent {id} to {} ({}){}",
        short(&to),
        place_of(&to).unwrap_or_else(|| "no project".into()),
        if reply_needed {
            " — reply needed"
        } else {
            ""
        }
    );
    if let Err(e) = reports::spawn_detached(&["deliver", &to]) {
        println!("  in its inbox, but the nudge couldn't start ({e})");
    }
    if let Some(why) = reports::only_filed(&to) {
        print_only_filed(&to, &why, true);
    }
    if args.wait {
        return crate::cli::stage::run_wait(WaitMode::Reply, Some(id), Some(me), false);
    }
    Ok(())
}

/// Say that nobody reads the message for now. `here`: a link to it works on this machine.
fn print_only_filed(to: &str, why: &str, here: bool) {
    println!("  ! {why}");
    if here {
        println!(
            "    `hive link {}` prints a link for the human that opens it. Or start a new one.",
            short(to)
        );
    }
}

/// A message to a child on another machine: queued in this conversation's outbox (with
/// `host`), then posted over ssh. A post that fails leaves it queued, and the relay posts
/// it with the same id — the remote skips an id it already has.
fn send_remote(me: &str, to: &str, remote: &str, msg: Report, wait: bool) -> Result<()> {
    let id = msg.id.clone().unwrap_or_default();
    Inbox::of(me)?
        .append_sent(&msg)
        .map_err(|e| anyhow!("not sent: couldn't queue it for @{remote} ({e})"))?;
    let place = place_of(to).unwrap_or_else(|| "no project".into());
    let needed = if msg.reply_needed {
        " — reply needed"
    } else {
        ""
    };
    let queued = |why: &str| {
        println!(
            "Queued {id} for {} ({place}) on @{remote}: not posted yet —",
            short(to)
        );
        println!("  {why}");
        println!("  the relay on this machine retries it until @{remote} takes it");
    };
    match relay::post_now(me, remote) {
        Ok(a) => {
            if let Some(x) = a.refused.iter().find(|x| x.id == id) {
                bail!("@{remote} refused {id}: {}", x.why);
            }
            if a.posted.contains(&id) {
                println!("Sent {id} to {} ({place}) on @{remote}{needed}", short(to));
                if let Some(x) = a.notes.iter().find(|x| x.id == id) {
                    print_only_filed(to, &x.why, false);
                }
            } else {
                let why = a.failed.iter().find(|x| x.id == id).map(|x| x.why.clone());
                queued(&why.unwrap_or_else(|| "it was not answered".into()));
            }
        }
        Err(e) => queued(&e.to_string()),
    }

    // Brings the reply, and retries a post that failed.
    relay::ensure(me);
    if wait {
        return crate::cli::stage::run_wait(WaitMode::Reply, Some(id), Some(me.to_string()), false);
    }
    Ok(())
}

/// Where a conversation lives (`hive/messages`), for the recipient to read.
fn place_of(id: &str) -> Option<String> {
    let overlay = ConversationSidecar::load().conversations.get(id).cloned();
    overlay.and_then(|o| o.parent).or_else(|| {
        let cwd = crate::common::fork::ForkSource::locate(id).ok()?.cwd;
        crate::common::registry::resolve_parent(
            &cwd,
            &crate::common::worktree::WorktreeState::load(),
            &crate::common::projects::ProjectRegistry::load(),
        )
    })
}

/// An address, as a full conversation id: a full id, an 8-char (or any unambiguous)
/// prefix, `parent` (who spawned `me`), `child:<branch>` (what `me` spawned there) or
/// `child:<project>` (what `me` asked there).
pub fn resolve_address(addr: &str, me: &str) -> Result<String> {
    let sidecar = ConversationSidecar::load_strict()?;
    match addr.trim() {
        "parent" => sidecar
            .conversations
            .get(me)
            .and_then(|o| o.reports_to.clone())
            .filter(|p| is_uuidish(p))
            .ok_or_else(|| anyhow!("{} was spawned by no one — no `parent`", short(me))),
        a if a.starts_with("child:") => {
            let branch = &a["child:".len()..];
            let hits: Vec<&String> = sidecar
                .conversations
                .iter()
                .filter(|(_, o)| o.reports_to.as_deref() == Some(me))
                .filter(|(_, o)| {
                    o.parent
                        .as_deref()
                        .is_some_and(|p| p == branch || p.ends_with(&format!("/{branch}")))
                        || o.spawn.as_ref().is_some_and(|s| {
                            std::path::Path::new(&s.cwd)
                                .file_name()
                                .is_some_and(|n| n == branch)
                        })
                })
                .map(|(id, _)| id)
                .collect();
            // One project is asked many times: the one still at work is meant, not
            // those that reported and closed.
            let active: Vec<&String> = hits
                .iter()
                .copied()
                .filter(|id| {
                    let o = &sidecar.conversations[*id];
                    o.reported_at.is_none() && o.ended_at.is_none()
                })
                .collect();
            let hits = if active.len() == 1 { active } else { hits };
            match hits.as_slice() {
                [one] => Ok((*one).clone()),
                [] => bail!(
                    "{} spawned nothing on '{branch}' (`hive children`)",
                    short(me)
                ),
                _ => bail!(
                    "several children of {} on '{branch}' — use an id",
                    short(me)
                ),
            }
        }
        a => resolve_id(Some(a.to_string()), "the address"),
    }
}

pub use crate::common::reports::{depth, MAX_DEPTH};

pub fn run_mode(mode: &str, id: Option<String>) -> Result<()> {
    let wanted = match mode.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => None,
        m => Some(Mode::parse(m).ok_or_else(|| {
            anyhow!("unknown mode '{m}' — orchestrator, coordinator, discuss, ship, task or off")
        })?),
    };
    let target = resolve_id(id, "--id")?;
    let running = crate::cli::fork::running_conversation_id();
    let inside = running.as_deref() == Some(target.as_str());
    let before = ConversationSidecar::load()
        .conversations
        .get(&target)
        .and_then(|o| o.mode);
    set_mode(&target, wanted, inside)?;
    match (wanted, before) {
        (Some(m), b) if b == Some(m) => {
            println!("{} is already in {} mode", short(&target), m.name())
        }
        (Some(m), _) => println!("{} → {} mode", short(&target), m.name()),
        (None, Some(b)) => println!("{} → {} mode off", short(&target), b.name()),
        (None, None) => println!("{} has no mode", short(&target)),
    }
    if inside {
        // Run from the conversation itself: it reads the protocol now, from this
        // output, rather than at its next prompt.
        match (wanted, before) {
            (Some(m), _) => println!("\n{}", m.protocol()),
            (None, Some(b)) => println!("\n{}", modes::off_notice(b.name())),
            _ => {}
        }
    } else if ConversationSidecar::load()
        .conversations
        .get(&target)
        .and_then(crate::common::reports::mode_untold)
        .is_some()
    {
        println!("  it is told at its next prompt");
    }
    Ok(())
}

/// Set (or clear) a conversation's mode. `told`: the conversation has just been shown
/// the protocol (or the off notice) by the caller, so the hook must not repeat it.
pub fn set_mode(id: &str, mode: Option<Mode>, told: bool) -> Result<()> {
    ConversationSidecar::edit(id, |o| {
        o.mode = mode;
        if told {
            o.mode_injected = mode.map(|m| m.name().to_string());
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::registry::ConversationOverlay;

    fn linked(pairs: &[(&str, &str)]) -> ConversationSidecar {
        let mut sc = ConversationSidecar::default();
        for (child, parent) in pairs {
            sc.conversations.insert(
                child.to_string(),
                ConversationOverlay {
                    reports_to: Some(parent.to_string()),
                    ..Default::default()
                },
            );
        }
        sc
    }

    #[test]
    fn depth_counts_the_hops_to_a_conversation_nobody_spawned() {
        let sc = linked(&[("b", "a"), ("c", "b")]);
        assert_eq!(depth("a", &sc), 0);
        assert_eq!(depth("b", &sc), 1);
        assert_eq!(depth("c", &sc), 2);
        // A grandchild may not spawn: its child would be at depth 3.
        assert!(depth("c", &sc) + 1 > MAX_DEPTH);
        assert!(depth("b", &sc) < MAX_DEPTH);
        // A loop in hand-edited data ends.
        let looped = linked(&[("x", "y"), ("y", "x")]);
        assert!(depth("x", &looped) > MAX_DEPTH);
    }
}
