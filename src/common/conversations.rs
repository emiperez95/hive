//! Shared conversation gathering — builds the read-only [`ConversationRegistry`]
//! from live state (hook status + a disk scan + live tmux placements + the overlay
//! sidecar), with parents resolved, live status recovered, and the Closed set
//! bounded.
//!
//! Homed in `common/` so BOTH the conversations TUI (`cli::conversations`) and the
//! web dashboard (`serve`) can call it without either depending on the other. The
//! TUI used to own this; it moved here for the web port.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail, Result};
use sysinfo::System;

use crate::common::activity::{self, WindowSeen};
use crate::common::claude_sessions;
use crate::common::foreman::Foreman;
use crate::common::frozen::FrozenState;
use crate::common::instances;
use crate::common::jsonl;
use crate::common::ports::get_listening_ports_for_pids;
use crate::common::process::{
    build_cmdline_map, get_process_info, parse_attach_id, parse_resume_id,
};
use crate::common::projects::{activate_project, ensure_tmux_session_named, ProjectRegistry};
use crate::common::registry::{
    self, Conversation, ConversationRegistry, ConversationSidecar, ConversationStatus, Lifecycle,
    TmuxPlacement,
};
use crate::common::types::ClaudeStatus;
use crate::common::worktree::WorktreeState;
use crate::ipc::messages::{HookState, SessionStatus};

/// How long a closed conversation that no project claims, and nobody pinned, stays listed.
const CLOSED_DAYS: i64 = 14;
/// For one that was named by its id, however old it is: [`gather_conversations_since`].
pub const ANY_AGE: i64 = 3650;

/// Build the conversation registry from live state (READ-ONLY): hook status +
/// disk existence + live placements + overlay, with parents resolved, live
/// status recovered from transcripts, and the Closed set bounded.
pub fn gather_conversations() -> ConversationRegistry {
    gather_conversations_inner(None, CLOSED_DAYS)
}

/// [`gather_conversations`] keeping the closed conversations no project claims for `days`,
/// when that is longer than usual.
pub fn gather_conversations_since(days: i64) -> ConversationRegistry {
    gather_conversations_inner(None, days.max(CLOSED_DAYS))
}

/// Like [`gather_conversations`], but also samples live CPU/mem/ports into each
/// live conversation's runtime fields. `sys` must be kept alive across calls so
/// `cpu_percent` is a real delta (the TUI keeps its `System` alive too).
pub fn gather_conversations_stats(sys: &mut System) -> ConversationRegistry {
    gather_conversations_inner(Some(sys), CLOSED_DAYS)
}

/// [`gather_conversations_stats`] plus the other machines' rows (`[[remotes]]`, see
/// `common::federation`), each tagged with its host. For the two long-running loops only
/// — the TUI and the web data thread. A one-shot command must use one of the gathers above:
/// a registry without remote rows is what keeps it from acting on one. (One that only
/// lists, `hive overview`, adds them with `federation::merge_snapshots`.)
pub fn gather_conversations_federated(sys: &mut System) -> ConversationRegistry {
    let mut reg = gather_conversations_inner(Some(sys), CLOSED_DAYS);
    // Last: nothing in the local gather ever runs over a row that is not on this machine.
    crate::common::federation::merge_into(&mut reg);
    reg
}

fn gather_conversations_inner(
    stats: Option<&mut System>,
    closed_days: i64,
) -> ConversationRegistry {
    let hook = HookState::load();
    // Cached scan: unchanged transcripts (by mtime) skip the head+tail re-parse,
    // so repeat refreshes and popup re-opens stay snappy.
    let disk = jsonl::scan_all_disk_conversations_cached();
    let mut disk_ids: Vec<String> = disk.iter().map(|d| d.id.clone()).collect();
    let sidecar = ConversationSidecar::load();
    // One-shot headless runs (`claude -p`, SDK calls): never guessed as a window's
    // conversation below, and left out of the registry further down.
    let headless: std::collections::HashSet<&str> = disk
        .iter()
        .filter(|d| d.headless)
        .map(|d| d.id.as_str())
        .collect();

    // Live placements: every currently-running Claude instance we can tie to a
    // conversation id becomes the SOLE Live discriminator for that id. `id_pids`
    // keeps each live id's process tree for the optional CPU/mem/ports sample.
    let mut live_placements: HashMap<String, TmuxPlacement> = HashMap::new();
    let mut id_pids: HashMap<String, Vec<u32>> = HashMap::new();
    // Full process argv (one `ps`) so we can read `claude --resume <id>` — the
    // per-window conversation id that survives hook-state pruning.
    let cmdlines = build_cmdline_map();
    let foreman = Foreman::load(&cmdlines);
    let claude_records = claude_sessions::load_all();
    let sessions = crate::common::tmux::get_tmux_sessions().unwrap_or_default();
    let instances = instances::detect_instances_in(&sessions, &cmdlines);
    // `claimed` prevents two windows resolving to the same transcript.
    let mut claimed: HashSet<String> = HashSet::new();

    // Pass 1 — what the window itself says, in the order of [`WindowEvidence`]: `known`,
    // then `claude attach`, then `unproven`. Every one beats the recency guess below.
    let on_disk: HashSet<&str> = disk_ids.iter().map(String::as_str).collect();
    let mut pending: Vec<(Option<String>, instances::ClaudeInstance)> = Vec::new();
    // Windows whose Claude has not written a transcript yet: id → the pane's directory.
    let mut fresh: HashMap<String, String> = HashMap::new();
    for mut inst in instances {
        // A view names its conversation, and has no record or hook of its own.
        if inst.asleep {
            claimed.extend(inst.session_id.clone());
            pending.push((inst.session_id.clone(), inst));
            continue;
        }
        let argv = || inst.pids.iter().filter_map(|pid| cmdlines.get(pid));
        let has_transcript = |id: &str| jsonl::find_jsonl_by_session_id(&inst.cwd, id).is_some();
        let record = claude_sessions::session_in_tree(&claude_records, &inst.pids)
            .filter(|id| registry::is_plain_id(id));
        let evidence = WindowEvidence {
            record,
            // In the pane's directory, else anywhere: the pane may have moved, and a
            // conversation that has a transcript is not one that just started.
            record_has_transcript: record
                .is_some_and(|id| has_transcript(id) || on_disk.contains(id)),
            hook: inst.session_id.as_deref(),
            hook_from_cwd: inst.session_from_cwd,
            resume: argv()
                .find_map(|cmd| parse_resume_id(cmd))
                .filter(|id| has_transcript(id)),
        };
        let mut sid = evidence.known();
        // `claude attach <job>`: the window is a viewer onto a background session
        // whose process lives outside tmux, so neither the id nor the process that
        // writes the transcript is in this pane's tree. Claude's record links them;
        // its pid joins the window's tree so status confirmation and CPU/mem follow
        // the process doing the work. The transcript sits under the bg session's own
        // launch dir, not the pane's, hence the cwd-independent lookup.
        if sid.is_none() {
            let attached = argv()
                .find_map(|cmd| parse_attach_id(cmd))
                .and_then(|h| claude_sessions::resolve_attach(&claude_records, &h))
                .filter(|r| {
                    r.session_id
                        .as_deref()
                        .is_some_and(|id| jsonl::find_jsonl_by_session_id_anywhere(id).is_some())
                })
                .map(|r| (r.session_id.clone(), r.pid));
            if let Some((id, pid)) = attached {
                sid = id;
                if !inst.pids.contains(&pid) {
                    inst.pids.push(pid);
                }
            }
        }
        // Still nothing: a Claude that has only just started, or a directory's hook entry.
        if sid.is_none() {
            sid = evidence.unproven();
            if let (Some(id), true) = (&sid, evidence.is_fresh()) {
                fresh.insert(id.clone(), inst.cwd.clone());
            }
        }
        if let Some(s) = &sid {
            claimed.insert(s.clone());
        }
        pending.push((sid, inst));
    }

    // Since when a conversation sleeps, by its record.
    let asleep_at = |id: &str| {
        let o = sidecar.conversations.get(id)?;
        Some(o.asleep.as_ref()?.at.clone())
    };

    // Pass 2 — FILL unresolved windows (no hook, plain `claude` with no id in argv,
    // e.g. state.json pruned). A single-window cwd takes its newest transcript; a
    // shared cwd takes the newest transcript not already claimed by a sibling window
    // (N live windows ↔ N most-recent transcripts). Without this, live windows
    // absent from state.json are invisible here though classic `prefix + s` shows them.
    for (sid, inst) in &mut pending {
        if sid.is_some() {
            continue;
        }
        // Never a headless run's transcript: an automation calling `claude -p` in this
        // directory writes the newest file there, and the window would be listed as
        // that run while the conversation it really holds reads as closed. Nor one that
        // foreman runs, which writes there without a window. Nor one that sleeps: what runs
        // it again names it.
        let candidate = jsonl::list_jsonls_for_cwd_by_recency(&inst.cwd)
            .into_iter()
            .find(|id| {
                !headless.contains(id.as_str())
                    && asleep_at(id).is_none()
                    && !foreman.held().contains_key(id)
                    && !(inst.cwd_shared && claimed.contains(id))
            });
        if let Some(c) = candidate {
            claimed.insert(c.clone());
            *sid = Some(c);
        }
    }

    // Views first: when a Claude runs the same conversation after all (resumed by hand in
    // another window), that one is where it is.
    pending.sort_by_key(|(_, inst)| !inst.asleep);
    let mut views: HashSet<String> = HashSet::new();
    for (sid, inst) in pending {
        if let Some(sid) = sid {
            if inst.asleep {
                views.insert(sid.clone());
            } else {
                views.remove(&sid);
            }
            id_pids.insert(sid.clone(), inst.pids.clone());
            live_placements.insert(
                sid,
                TmuxPlacement {
                    session_name: inst.session_name,
                    window_index: inst.window_index,
                    window_name: inst.window_name,
                    pane_id: Some(inst.pane_id),
                },
            );
        }
    }

    // One that foreman has just started may have no transcript yet: like such a window.
    let on_disk: HashSet<&str> = disk.iter().map(|d| d.id.as_str()).collect();
    for (id, e) in foreman.held() {
        if !on_disk.contains(id.as_str()) {
            disk_ids.push(id.clone());
            fresh.insert(id.clone(), e.cwd.clone());
        }
    }
    let mut reg = ConversationRegistry::from_shadow(&hook, &disk_ids, &live_placements, &sidecar);
    for (id, e) in foreman.held() {
        if let Some(c) = reg.conversations.get_mut(id) {
            c.foreman = Some(e.key.clone());
            c.lifecycle = Lifecycle::Live;
            if c.placement.is_none() {
                // Of the window it was in before. foreman does not say what it is doing.
                c.status = None;
            }
        }
    }
    // Asleep: its last status is of the Claude that was ended.
    for id in &views {
        if let Some(c) = reg.conversations.get_mut(id) {
            c.asleep = Some(asleep_at(id).unwrap_or_default());
            c.status = None;
        }
    }
    // A conversation with no transcript has no launch directory on record: its pane's.
    for (id, cwd) in &fresh {
        if let Some(c) = reg.conversations.get_mut(id) {
            if c.cwd.is_empty() {
                c.cwd = cwd.clone();
            }
        }
    }

    // Enrich every conversation from its transcript: last-activity and title where the hook
    // side has none, and — for ALL of them — the home cwd. The transcript's launch dir beats
    // the hook's cwd (see `registry::home_cwd`): a hook reports where the process is right
    // now, which a background Workflow moves into an agent worktree under the MAIN checkout,
    // and parent resolution below would follow it there.
    let disk_map: HashMap<&str, &jsonl::DiskConversation> =
        disk.iter().map(|d| (d.id.as_str(), d)).collect();
    for (id, c) in reg.conversations.iter_mut() {
        if let Some(d) = disk_map.get(id.as_str()) {
            c.cwd = registry::home_cwd(&c.cwd, d.cwd.as_deref()).to_string();
            c.last_activity = settle_last_activity(
                d.last_entry.as_deref(),
                c.last_activity.take(),
                d.mtime.as_deref(),
            );
            c.cache = d.cache;
            if c.title.is_none() {
                c.title = d.title.clone();
            }
            if c.auth_config_dir.is_none() {
                c.auth_config_dir = d.config_dir.clone();
            }
        }
    }

    // Claude's own account of what each live conversation is doing. Confirmed
    // against `id_pids` so a record left behind by a dead process — the files have
    // no heartbeat — can't be mistaken for a live one. See `claude_sessions`.
    let first_party = claude_sessions::index_confirmed(claude_records, &id_pids);

    // Recover live status for conversations whose hook entry was pruned (state.json
    // drops entries after ~10 min idle), and overlay a RunningWorkflow badge when
    // the main thread is idle but a background task is in flight. Without this a
    // long-idle-but-running conversation reads as blank/unknown. Runs for LIVE
    // conversations only (a Closed one is not executing). The conversation id is
    // the transcript basename, so we pass it as the exact `session_id`. Claude's record,
    // further down, settles most of them, and then the transcript is not read.
    for c in reg.conversations.values_mut() {
        if !c.lifecycle.is_actionable_here() || c.placement.is_none() || c.is_asleep() {
            continue;
        }
        let sid = c.id.as_str().to_string();
        let fp = first_party.get(&sid);
        // Claude has a prompt open and the hook entry names none (pruned, then recreated
        // by a late `Notification`): drop it, so that the transcript is read.
        if fp.is_some_and(|f| f.status == Some(claude_sessions::ClaudeSessionStatus::Waiting))
            && c.status.as_ref().is_some_and(|s| !s.status.blocks_human())
        {
            c.status = None;
        }
        status_from_transcript(c, fp, |cwd| {
            jsonl::get_claude_status_from_jsonl_for(cwd, Some(&sid))
        });

        // Claude's word beats ours wherever it has one: the hook and the transcript
        // are both outside views, and both are stale in exactly the situations that
        // matter (a pruned entry, a conversation idle long enough to have scrolled
        // its last decision out of the tail).
        if let Some(fp) = fp {
            let inferred = c.status.take().map(|s| s.status);
            let status = reconcile_with_claude(fp, inferred, || {
                jsonl::background_running_summary(&c.cwd, Some(&sid))
            });
            c.status = Some(ConversationStatus {
                needs_attention: status.blocks_human(),
                status,
            });
            c.status_since_ms = fp.status_updated_at;
            c.claude_started_ms = fp.started_at;
            // No real entry was found in the transcript, so `last_activity` is a hook
            // stamp or the mtime. While Claude says idle, nothing real can have
            // happened after it went idle: that transition bounds the guess.
            let from_entry = disk_map
                .get(sid.as_str())
                .is_some_and(|d| d.last_entry.is_some());
            let idle = fp.status == Some(claude_sessions::ClaudeSessionStatus::Idle);
            if !from_entry && idle {
                c.last_activity = cap_at_idle(c.last_activity.take(), fp.status_updated_at);
            }
            continue;
        }

        if matches!(
            c.status.as_ref().map(|s| &s.status),
            Some(SessionStatus::Waiting)
        ) {
            if let Some(summary) = jsonl::background_running_summary(&c.cwd, Some(&sid)) {
                c.status = Some(ConversationStatus {
                    status: SessionStatus::RunningWorkflow { summary },
                    needs_attention: false,
                });
            }
        }
    }

    // Overlay the frozen facet (note + timestamp) so frozen windows read as
    // Closed+frozen (💤). Must run BEFORE bounding, since a pinned freeze is one
    // of the reasons a Closed conversation is surfaced — and before parents are
    // settled: a freeze whose transcript is gone is added here as a synthetic
    // conversation, and settling is what gives it a project from its frozen cwd.
    // Run after, it stayed parentless and showed as `(unassigned)`.
    reg.apply_frozen(&FrozenState::load());

    // Asleep with no view of it anywhere. One that runs is awake, whatever the overlay says,
    // and one frozen since is frozen.
    for (id, c) in reg.conversations.iter_mut() {
        if c.lifecycle.is_closed_like() && !c.is_frozen() {
            c.asleep = asleep_at(id);
        }
    }

    // One-shot headless runs are not conversations (see `drop_headless`). After the
    // frozen overlay, which is one of the things that keeps one. What foreman ran looks the
    // same in its transcript, and is a conversation.
    let one_shot: HashSet<&str> = disk
        .iter()
        .filter(|d| d.headless && !foreman.ran(&d.id, d.cwd.as_deref()))
        .map(|d| d.id.as_str())
        .collect();
    reg.drop_headless(&one_shot, &sidecar);

    // Settle each conversation's parent against the one cached in the overlay (see
    // `registry::settle_parent`): a cached parent is never re-derived from a shifting cwd.
    // New or refined parents are only RECORDED here — the gather stays read-only — and
    // `persist_parents` writes them from the long-running loops.
    let worktrees = WorktreeState::load();
    let projects = ProjectRegistry::load();
    let registered =
        |k: &str| worktrees.worktrees.contains_key(k) || projects.projects.contains_key(k);
    // A lane of foreman's works in a copy no path here knows: it goes under its project.
    let parent_of = |cwd: &str| {
        let lane = foreman.lane_project(cwd).filter(|p| registered(p));
        lane.map(str::to_string)
            .or_else(|| registry::resolve_parent(cwd, &worktrees, &projects))
    };
    let mut pending = Vec::new();
    for (id, c) in reg.conversations.iter_mut() {
        let launch = disk_map.get(id.as_str()).and_then(|d| d.cwd.as_deref());
        let from_launch = launch.and_then(parent_of);
        let from_hook = if launch.is_none() {
            parent_of(&c.cwd)
        } else {
            None
        };
        let settled = registry::settle_parent(
            c.parent.as_deref(),
            from_launch.as_deref(),
            from_hook.as_deref(),
            registered,
        );
        c.parent = settled.parent;
        // Not for a window nobody has typed in yet: closed like that, it leaves no
        // transcript, and the overlay would keep an entry for nothing.
        if let Some(p) = settled.persist.filter(|_| !fresh.contains_key(id)) {
            pending.push((id.clone(), p));
        }
    }
    reg.pending_parents = pending;
    reg.unwritten = fresh.into_keys().collect();
    reg.tmux_sessions = sessions;

    // Bound the (unbounded) on-disk Closed set: Live is always shown; a Closed
    // conversation is kept only if recently active, parented, or a pinned freeze.
    // Archived ones are kept too (they're still their project's history — the
    // project detail lists them with a reason); hiding them from the default
    // listings is each consumer's call, not the registry's.
    let now = chrono::Utc::now();
    let cfg = registry::BoundingCfg {
        max_age_days: closed_days,
    };
    reg.conversations.retain(|_, c| {
        c.lifecycle.is_actionable_here() || registry::should_surface_closed(c, now, &cfg)
    });

    // Optional live-resource sample: sum each live conversation's window process
    // tree. `refresh_all` gives cpu_percent as a delta since the caller's last call.
    if let Some(sys) = stats {
        sys.refresh_all();
        for (id, pids) in &id_pids {
            if let Some(c) = reg.conversations.get_mut(id) {
                let (mut cpu, mut mem) = (0.0f32, 0u64);
                for &pid in pids {
                    if let Some(info) = get_process_info(sys, pid) {
                        cpu += info.cpu_percent;
                        mem += info.memory_kb;
                    }
                }
                c.cpu = cpu;
                c.mem_kb = mem;
                c.pids = pids.clone();
                c.ports = get_listening_ports_for_pids(pids, sys)
                    .into_iter()
                    .map(|lp| lp.port)
                    .collect();
            }
        }
    }

    reg
}

/// What says which conversation a window runs, before any guess.
///
/// A Claude that has just started has a record and no transcript: it writes the transcript
/// at the first prompt. Such a window runs a NEW conversation. Left to the recency guess it
/// was listed as the newest transcript of its directory that no other window holds — after
/// a `hive ask`, the child that had just closed there, drawn under its manager.
struct WindowEvidence<'a> {
    /// The id in Claude's record of a process in the window's tree.
    record: Option<&'a str>,
    record_has_transcript: bool,
    /// The hook entry: of the pane, or of the directory when `hook_from_cwd`.
    hook: Option<&'a str>,
    hook_from_cwd: bool,
    /// `--resume <id>` in the argv, when that transcript exists.
    resume: Option<String>,
}

impl WindowEvidence<'_> {
    /// The record names a conversation that has no transcript yet.
    fn is_fresh(&self) -> bool {
        self.record.is_some() && !self.record_has_transcript
    }

    /// The id that is certain: the record's when its transcript exists (it follows
    /// `/clear`), else the pane's hook entry, else the launch id. The hook and the launch
    /// id stay above a record without a transcript: a Claude that writes none at `/clear`
    /// is listed as the conversation it left until the new one has a prompt. (2.1.358
    /// writes it at once, so there the record wins from the next refresh.)
    fn known(&self) -> Option<String> {
        let record = self.record.filter(|_| self.record_has_transcript);
        let pane_hook = self.hook.filter(|_| !self.hook_from_cwd);
        record
            .or(pane_hook)
            .map(str::to_string)
            .or_else(|| self.resume.clone())
    }

    /// When nothing is certain (and the window is no `claude attach`): the record's own id
    /// though no transcript exists, and only then the last conversation that fired a hook
    /// in the directory, which is somebody else's when this Claude has just started.
    fn unproven(&self) -> Option<String> {
        self.record.or(self.hook).map(str::to_string)
    }
}

/// Convert a JSONL-parsed [`ClaudeStatus`] to a wire [`SessionStatus`]. Shared by
/// the conversation gather (live-status recovery) and the legacy web session path.
pub(crate) fn convert_claude_to_session_status(status: &ClaudeStatus) -> SessionStatus {
    match status {
        ClaudeStatus::Waiting => SessionStatus::Waiting,
        ClaudeStatus::NeedsPermission(tool, desc) => SessionStatus::NeedsPermission {
            tool_name: tool.clone(),
            description: desc.clone(),
        },
        ClaudeStatus::EditApproval(filename) => SessionStatus::EditApproval {
            filename: filename.clone(),
        },
        ClaudeStatus::PlanReview => SessionStatus::PlanReview,
        ClaudeStatus::QuestionAsked => SessionStatus::QuestionAsked,
        ClaudeStatus::Unknown => SessionStatus::Working,
    }
}

/// Whether a status is one that requires the user to act (the "needs attention"
/// axis), used when we recover status from a transcript rather than the hook.
/// Delegates to the canonical [`SessionStatus::blocks_human`].
fn status_needs_attention(s: &SessionStatus) -> bool {
    s.blocks_human()
}

/// When a conversation was last used, from the three times hive has, best first:
/// the transcript's last real entry; the hook's stamp (every hook event, a
/// `Notification` included, writes "now", so it is only right before the transcript
/// has an entry); the transcript's mtime, which Claude re-stamps on running sessions.
fn settle_last_activity(
    entry: Option<&str>,
    hook: Option<String>,
    mtime: Option<&str>,
) -> Option<String> {
    entry
        .map(str::to_string)
        .or(hook)
        .or_else(|| mtime.map(str::to_string))
}

/// `last_activity` for a conversation Claude reports idle since `idle_since_ms`, when
/// the only times known are guesses (a hook stamp, the transcript's mtime): the
/// earlier of the two, since an idle conversation did nothing after it went idle.
fn cap_at_idle(last_activity: Option<String>, idle_since_ms: Option<i64>) -> Option<String> {
    let Some(idle) = idle_since_ms.and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
    else {
        return last_activity;
    };
    let known = last_activity
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok());
    match known {
        Some(t) if t <= idle => last_activity,
        _ => Some(idle.to_rfc3339()),
    }
}

/// Whether the transcript of a conversation with no hook status can still change its row.
///
/// Claude's `busy`, `idle` and `shell` replace the status a transcript shows
/// ([`reconcile_with_claude`], which reads the summary of `shell` by itself), so it is read
/// only for a time of last use that nothing else gave. `waiting` does not say for what: an
/// open plan or question is named in the transcript. Most open windows are idle without a
/// hook entry, and each one read here is read again on every refresh.
fn transcript_has_a_say(
    claude: Option<&claude_sessions::ClaudeSession>,
    has_last_activity: bool,
) -> bool {
    use claude_sessions::ClaudeSessionStatus as Cs;
    match claude.and_then(|c| c.status) {
        Some(Cs::Busy | Cs::Idle | Cs::Shell) => !has_last_activity,
        Some(Cs::Waiting) | None => true,
    }
}

/// Give a conversation with no hook status the one its transcript shows, and its last entry
/// as the time of last use when there is none. `read` gets the directory; it is a closure so
/// that a test can see when the transcript is left alone ([`transcript_has_a_say`]).
fn status_from_transcript(
    c: &mut Conversation,
    claude: Option<&claude_sessions::ClaudeSession>,
    read: impl FnOnce(&str) -> Option<jsonl::JsonlStatus>,
) {
    if c.status.is_some() || !transcript_has_a_say(claude, c.last_activity.is_some()) {
        return;
    }
    let Some(js) = read(&c.cwd) else {
        return;
    };
    let status = convert_claude_to_session_status(&js.status);
    c.status = Some(ConversationStatus {
        needs_attention: status_needs_attention(&status),
        status,
    });
    if c.last_activity.is_none() {
        c.last_activity = js.timestamp.map(|t| t.to_rfc3339());
    }
}

/// Settle a conversation's status against Claude's own, given whatever hive had
/// inferred from the hook or the transcript.
///
/// Claude decides *which* of the four states it is in — it is the only party that
/// can see its own task table and its own open prompt. Hive's inference is kept
/// only where it adds detail Claude's vocabulary doesn't carry:
///
/// - `waiting` says a human is needed but not what for, so a specific blocking
///   status we already inferred (which permission, which file, a plan, a question)
///   is preserved. Anything non-blocking is discarded — it contradicts Claude.
/// - `shell` says background work is in flight but not what it is, so the summary
///   still comes from the transcript. `summary` is a closure because reading that
///   tail is the expensive part and only this branch needs it — two of eleven live
///   conversations here, rather than all eleven every tick.
///
/// `busy` and `idle` replace whatever we had outright. That is the point: an
/// orphaned background launch in the transcript, or a permission prompt the hook
/// recorded and never retracted, both survive indefinitely in hive's own reading
/// and are exactly what this corrects.
pub(crate) fn reconcile_with_claude(
    claude: &claude_sessions::ClaudeSession,
    inferred: Option<SessionStatus>,
    summary: impl FnOnce() -> Option<String>,
) -> SessionStatus {
    use claude_sessions::ClaudeSessionStatus as Cs;
    match claude.status {
        Some(Cs::Busy) => SessionStatus::Working,
        Some(Cs::Idle) => SessionStatus::Waiting,
        Some(Cs::Waiting) => match inferred {
            Some(s) if s.blocks_human() => s,
            _ => SessionStatus::NeedsInput {
                reason: claude.waiting_for.clone(),
            },
        },
        Some(Cs::Shell) => SessionStatus::RunningWorkflow {
            summary: summary()
                .or_else(|| claude.waiting_for.clone())
                .unwrap_or_else(|| "background shell".to_string()),
        },
        // `index_confirmed` never yields a record without a status; falling back to
        // what we inferred keeps this total without inventing an answer.
        None => inferred.unwrap_or(SessionStatus::Unknown),
    }
}

// ── Start a task (a todo) as a new conversation ─────────────────────────────

/// What a tmux session name resolves back to: where a new window in it should start,
/// with which auth env, and which PROJECT owns it (a worktree session names its
/// parent project).
pub struct SessionTarget {
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub project: String,
}

/// Resolve a tmux session name via the project registry (project session) or the
/// worktree registry (worktree session, inheriting the parent project's env).
/// `None` for a session neither registry knows — a plain `00-main` shell, say.
pub fn resolve_session_target(session: &str) -> Option<SessionTarget> {
    let projects = ProjectRegistry::load();
    for (key, config) in &projects.projects {
        if ProjectRegistry::session_name(key, config) == session {
            let cwd = crate::common::projects::expand_tilde(&config.project_root)
                .to_string_lossy()
                .into_owned();
            return Some(SessionTarget {
                cwd,
                env: config.tmux_env(),
                project: key.clone(),
            });
        }
    }
    let wts = WorktreeState::load();
    let e = wts.worktrees.values().find(|e| e.session_name == session)?;
    let env = projects
        .projects
        .get(&e.project_key)
        .map(|c| c.tmux_env())
        .unwrap_or_default();
    Some(SessionTarget {
        cwd: e.path.clone(),
        env,
        project: e.project_key.clone(),
    })
}

/// Start a fresh conversation in `session` with an initial `prompt` (`claude '…'`):
/// a new window if the session is alive, else the session recreated from the
/// project / worktree registry. Does NOT switch — the TUI and the web each move a
/// different client, so that's the caller's half.
pub fn start_task_in_session(session: &str, prompt: &str) -> Result<String> {
    start_in_session(session, Some(prompt), true)?;
    // Not the command typed: a long prompt is in there as a `$(cat …)` of a cache file.
    let head: String = prompt.chars().take(60).collect();
    let more = if prompt.chars().count() > 60 {
        "…"
    } else {
        ""
    };
    Ok(format!("Started task in {session} — claude '{head}{more}'"))
}

/// Where [`start_conversation`] put a conversation.
pub struct Started {
    pub session: String,
    /// Its pane's id (`%12`).
    pub pane: String,
}

/// Start a fresh conversation in a registered project (`branch` = `None`) or one of
/// its worktrees, optionally with a first message. Returns where it runs. Does NOT switch any client: the web calls this for a phone, which has none.
/// `current`: see [`start_in_session`].
///
/// This is what the web's "+" must do. `/api/connect` only ever created a missing
/// session with the project's startup command, so picking a project that was already
/// running did nothing at all.
pub fn start_conversation(
    project: &str,
    branch: Option<&str>,
    prompt: Option<&str>,
    current: bool,
) -> Result<Started> {
    let projects = ProjectRegistry::load();
    let config = projects
        .projects
        .get(project)
        .ok_or_else(|| anyhow!("unknown project '{project}'"))?;
    let session = match branch {
        None => ProjectRegistry::session_name(project, config),
        Some(b) => WorktreeState::load()
            .get(project, b)
            .ok_or_else(|| anyhow!("unknown worktree '{project}/{b}'"))?
            .session_name
            .clone(),
    };
    let pane = start_in_session(&session, prompt.filter(|p| !p.trim().is_empty()), current)?;
    Ok(Started { session, pane })
}

/// The shared half of [`start_task_in_session`] and [`start_conversation`]: a new
/// `claude` window (with `prompt` as its first message, when there is one). Returns the id
/// of its pane: the session's current window may be another one a moment later.
///
/// `current` makes it the session's current window, which is what a caller that switches a
/// client to the session wants. Without it, a client that is looking at the session stays
/// where it is.
pub fn start_in_session(session: &str, prompt: Option<&str>, current: bool) -> Result<String> {
    let target = resolve_session_target(session);
    type_in_new_window(session, target, || claude_with(prompt), current)
}

/// A new window of `session` with what `command` gives typed into its shell; the id of its
/// pane. `target`: where the window starts, and what a session that isn't there is made from. An error: nothing runs, and no window is left.
pub fn type_in_new_window(
    session: &str,
    target: Option<SessionTarget>,
    command: impl FnOnce() -> String,
    current: bool,
) -> Result<String> {
    if let Some(t) = &target {
        // tmux opens the window in $HOME, without a word, when its directory is gone.
        if !std::path::Path::new(&t.cwd).is_dir() {
            return Err(anyhow!("'{}' has no folder at {}", t.project, t.cwd));
        }
        activate_project(&t.project);
    }
    let pane = if session_alive(session) {
        open_window(session, target.as_ref(), current)?
    } else {
        let t = target.ok_or_else(|| {
            anyhow!("session '{session}' isn't alive and matches no known project/worktree")
        })?;
        match create_session(session, &t) {
            Ok(pane) => pane,
            // Another start made it in between: this message still gets its own window.
            Err(_) if session_alive(session) => open_window(session, Some(&t), current)?,
            Err(e) => return Err(e),
        }
    };
    // Into the pane tmux named, not the session's active one: the person, or another start,
    // may have changed that in between, and this ends in an Enter.
    let mut keys = crate::common::tmux::command();
    keys.args(["send-keys", "-t", &pane, &command(), "Enter"]);
    if let Err(e) = tmux_output(&mut keys) {
        // Nothing runs in it. Best effort: the error below is what matters.
        let _ = crate::common::tmux::command()
            .args(["kill-pane", "-t", &pane])
            .output();
        return Err(anyhow!("failed to start claude in '{session}': {e}"));
    }
    Ok(pane)
}

fn session_alive(session: &str) -> bool {
    crate::common::tmux::command()
        .args(["has-session", "-t", &crate::common::tmux::exact(session)])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// A new window in a live session; the id of its pane.
fn open_window(session: &str, target: Option<&SessionTarget>, current: bool) -> Result<String> {
    let mut cmd = crate::common::tmux::command();
    cmd.args(["new-window", "-P", "-F", "#{pane_id}"]);
    cmd.args(["-t", &crate::common::tmux::exact(session)]);
    if !current {
        cmd.arg("-d");
    }
    if let Some(t) = target {
        cmd.args(["-c", &t.cwd]);
        for (k, v) in &t.env {
            cmd.arg("-e").arg(format!("{k}={v}"));
        }
    }
    tmux_output(&mut cmd).map_err(|e| anyhow!("failed to open a new window in '{session}': {e}"))
}

/// A new session; the id of its pane. An error when it exists.
fn create_session(session: &str, t: &SessionTarget) -> Result<String> {
    let mut cmd = crate::common::tmux::command();
    cmd.args(["new-session", "-d", "-P", "-F", "#{pane_id}"]);
    cmd.args(["-s", session, "-c", &t.cwd]);
    for (k, v) in &t.env {
        cmd.arg("-e").arg(format!("{k}={v}"));
    }
    tmux_output(&mut cmd).map_err(|e| anyhow!("failed to create session '{session}': {e}"))
}

/// What a tmux command printed, or why it failed, in tmux's words.
fn tmux_output(cmd: &mut std::process::Command) -> Result<String> {
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(anyhow!("{}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The command that starts Claude on `prompt`, for `send-keys`.
///
/// Claude reads its first argument before it takes it for a message (measured with 2.1.358):
/// one that starts with `-` is an unknown option, and one that is a single word may be a
/// subcommand, so `update` would update Claude. `--` settles the first but not the second;
/// a space at the end settles that.
fn claude_with(prompt: Option<&str>) -> String {
    // Trimmed first: `prompt_arg` may drop trailing newlines, and the space with them.
    let Some(p) = prompt.map(str::trim_end) else {
        return "claude".to_string();
    };
    let end = if p.starts_with('-') { "-- " } else { "" };
    let word = !p.contains(char::is_whitespace);
    let padded = format!("{p}{}", if word { " " } else { "" });
    format!("claude {end}{}", crate::common::tmux::prompt_arg(&padded))
}

// ── Recovery frame ──────────────────────────────────────────────────────────

/// The registry's live windows, shaped as recovery-snapshot input.
///
/// The gather already resolves every running Claude window to its conversation id (hook id →
/// `--resume` from argv → recency fill), which is strictly more than the hooks see: a window
/// that hasn't run a turn since it opened fires no hook, so it is missing from the
/// hook-written snapshot while being perfectly visible here. Feeding this to
/// [`activity::sync_open_windows`] is what makes the recovery frame complete.
pub fn live_windows(reg: &ConversationRegistry) -> Vec<WindowSeen> {
    let mut out: Vec<WindowSeen> = reg
        .conversations
        .values()
        .filter(|c| c.lifecycle == Lifecycle::Live)
        // A remote window is not ours to restore: the machine that runs it keeps its own
        // frame, and replaying it here would open it a second time, on the wrong machine.
        .filter(|c| !c.is_remote())
        // Nor one with no transcript: there is nothing to resume, and it must not stand
        // in the frame for the windows a reboot closed.
        .filter(|c| !reg.unwritten.contains(c.id.as_str()))
        .filter_map(|c| {
            let p = c.placement.as_ref()?;
            Some(WindowSeen {
                claude_session_id: c.id.as_str().to_string(),
                session_name: p.session_name.clone(),
                window_index: p.window_index.clone(),
                // The tmux window name mirrors the Claude title while it runs; the stored
                // title is the fallback for a window whose name hasn't synced yet.
                window_name: if p.window_name.is_empty() {
                    c.title.clone().unwrap_or_default()
                } else {
                    p.window_name.clone()
                },
                // The conversation's HOME — its transcript's launch dir (`registry::home_cwd`)
                // — never the pane's shell cwd or the latest hook cwd. Both drift: the shell
                // with every `cd`, the hook into a background Workflow's agent worktree under
                // the main checkout. A restore replays this value, so drift here re-homes the
                // conversation into the wrong session.
                cwd: c.cwd.clone(),
                claude_config_dir: c.auth_config_dir.clone(),
            })
        })
        .collect();
    // Stable order so the file's diff is meaningful when read by a human.
    out.sort_by(|a, b| a.claude_session_id.cmp(&b.claude_session_id));
    out
}

/// Reconcile the recovery snapshot against a freshly gathered registry. Call from the
/// long-running refresh loops (the TUI and the web data thread) — never from a one-shot
/// command, whose single observation says nothing about what closed.
pub fn sync_recovery_frame(reg: &ConversationRegistry) {
    activity::sync_open_windows(&live_windows(reg));
}

/// Write the parents a gather established or refined into the overlay, so the next gather
/// treats them as settled. Call from the long-running loops (TUI, web data thread), next to
/// [`sync_recovery_frame`]; the gather itself stays read-only.
///
/// Merges into a FRESHLY loaded sidecar rather than one captured at gather time: the TUI
/// edits the same file (pin, note, archive), and saving a stale copy would silently undo an
/// edit made in between. Only `parent` fields are touched, and nothing is written when every
/// pending parent is already on disk.
pub fn persist_parents(reg: &ConversationRegistry) {
    if reg.pending_parents.is_empty() {
        return;
    }
    let _lock = ConversationSidecar::write_lock();
    // Every refresh comes back here while it can't be read, so nothing is said.
    let Ok(mut sidecar) = ConversationSidecar::load_strict() else {
        return;
    };
    let mut changed = false;
    for (id, parent) in &reg.pending_parents {
        let overlay = sidecar.conversations.entry(id.clone()).or_default();
        if overlay.parent.as_deref() != Some(parent.as_str()) {
            overlay.parent = Some(parent.clone());
            changed = true;
        }
    }
    if changed {
        let _ = sidecar.save();
    }
}

// ── The window of a kill ────────────────────────────────────────────────────

/// The pane that holds conversation `id` right now, for a `kill-window`. An error when that
/// is not the one it was last `seen` in (`None`: the caller doesn't know, and the one that holds
/// it now is taken); it ends with `nothing` ("nothing was closed").
///
/// A window index does not stay with its window, and what a caller holds is as old as its
/// last gather: a prompt left open, a page. A pane id does stay, through every renumbering,
/// but another Claude may run in it by now. So this gathers again.
pub(crate) fn pane_to_kill(id: &str, seen: Option<&str>, nothing: &str) -> Result<String> {
    pane_holding(&gather_conversations(), id, seen, nothing)
}

fn pane_holding(
    reg: &ConversationRegistry,
    id: &str,
    seen: Option<&str>,
    nothing: &str,
) -> Result<String> {
    let short: String = id.chars().take(8).collect();
    let now = reg
        .conversations
        .get(id)
        .and_then(|c| c.placement.as_ref())
        .ok_or_else(|| anyhow!("{short} no longer runs in its window: {nothing}"))?;
    match &now.pane_id {
        Some(pane) if seen.is_none_or(|s| s == pane) => Ok(pane.clone()),
        _ => Err(anyhow!(
            "{short} has moved to window {} of '{}': {nothing}",
            now.window_index,
            now.session_name
        )),
    }
}

/// Close conversation `id`, last seen in `seen_pane`: kill its window. Its history stays on
/// disk. Refused when that pane no longer holds it. The caller checks that the conversation
/// is one of this machine.
pub fn close_window(id: &str, seen_pane: Option<&str>) -> Result<()> {
    let pane = pane_to_kill(id, seen_pane, "nothing was closed")?;
    let killed = crate::common::tmux::command()
        .args(["kill-window", "-t", &pane])
        .output()
        .is_ok_and(|o| o.status.success());
    if !killed {
        anyhow::bail!("tmux did not close the window of pane {pane}");
    }
    crate::common::asleep::forget(id)
        .map_err(|e| anyhow!("its window is closed, but it is still listed as asleep: {e}"))?;
    Ok(())
}

// ── Reopen (resume a closed conversation) ───────────────────────────────────

/// Resolve a conversation's target tmux session name from its logical parent: a
/// worktree parent ("project/branch") carries its own recorded session name; a
/// project parent maps to the project's generated session name. None when the
/// conversation has no resolvable parent (e.g. the "unassigned" group).
pub fn target_session(c: &Conversation) -> Option<String> {
    if c.is_remote() {
        return None; // its project and its session are another machine's
    }
    let parent = c.parent.as_ref()?;
    if parent.contains('/') {
        let wts = WorktreeState::load();
        let name = wts.worktrees.get(parent).map(|e| e.session_name.clone())?;
        return (!name.is_empty()).then_some(name);
    }
    let projects = ProjectRegistry::load();
    let config = projects.projects.get(parent)?;
    Some(ProjectRegistry::session_name(parent, config))
}

/// How long a reopened Claude is waited for, under the lock that keeps a second one away.
const SEEN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Bring conversation `id` back from wherever it is: woken, thawed or resumed, or found in the
/// window it has. Where it runs now. Moves no tmux client.
///
/// **One Claude, never two**: a link's popup and a page can ask for the same one at once, and a
/// click can be older than the conversation's state. So the lock of a wake is held around one
/// look and what follows from it, until the new Claude is seen or [`SEEN_WAIT`] is over.
pub fn bring_back(id: &str, fallback_session: Option<String>) -> Result<TmuxPlacement> {
    use crate::common::asleep;
    let _lock = asleep::locked(id)?;
    let short = crate::common::reports::short(id);
    let found = |reg: &ConversationRegistry| {
        let c = reg.conversations.get(id)?;
        c.placement.clone().filter(|_| !c.is_remote())
    };
    let reg = gather_conversations_since(ANY_AGE);
    let c = reg
        .conversations
        .get(id)
        .ok_or_else(|| anyhow!("conversation not found"))?;
    let session = if c.is_asleep() {
        asleep::wake_locked(id, &reg)?.session().to_string()
    } else if let Some(p) = found(&reg) {
        return Ok(p);
    } else {
        crate::common::foreman::check(id)?;
        if let Some(pid) = asleep::running_claude(id) {
            bail!("{short} runs already, in process {pid}, which is in no window of this tmux");
        }
        if !c.cwd.is_empty() && !std::path::Path::new(&c.cwd).is_dir() {
            bail!("{short} can't be reopened: its folder {} is gone", c.cwd);
        }
        let session = reopen_conversation(c, fallback_session)?;
        let since = std::time::Instant::now();
        while asleep::running_claude(id).is_none() && since.elapsed() < SEEN_WAIT {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        session
    };
    // The session's current window may be another one by now.
    Ok(
        found(&gather_conversations_since(ANY_AGE)).unwrap_or(TmuxPlacement {
            session_name: session,
            ..Default::default()
        }),
    )
}

/// Reopen a closed conversation: resume it (`claude --resume <id>`) in its
/// project/worktree session under its original auth profile — creating the
/// session if needed. Returns the target tmux session name. Does NOT switch or
/// attach the caller's tmux client (the TUI does that itself after; a web request
/// must not). `fallback_session` is used when the conversation has no resolvable
/// parent (the TUI passes the current tmux session; the web passes None).
///
/// One that sleeps with no window gets its view back, in its own session, and no Claude.
pub fn reopen_conversation(c: &Conversation, fallback_session: Option<String>) -> Result<String> {
    // Its transcript is on another machine. Resuming here would at best fail, and at worst
    // (the same id on this disk, from a copied project) continue a stale copy.
    if let Some(why) = c.remote_refusal("resume") {
        anyhow::bail!(why);
    }
    crate::common::foreman::check(c.id.as_str())?;
    crate::common::foreman::check_folder(&c.cwd)?;
    // Resuming work in a project un-archives it — same rule as opening an archived
    // conversation, one level up. Shared by the TUI and the web's /api/resume.
    if let Some(parent) = c.parent.as_deref() {
        activate_project(parent);
    }

    // Frozen conversations thaw through the existing frozen path, which recreates
    // the window/session, resumes (`--resume <id>` or `claude -c` for id-less
    // legacy entries), and removes the frozen.json entry.
    if c.is_frozen() {
        return crate::common::frozen::thaw_window(c.id.as_str());
    }

    // Its view comes back; Enter there, or a message, loads Claude.
    if c.is_asleep() {
        return crate::common::asleep::open_view(c);
    }

    let startup = format!(
        "claude{} --resume {}",
        crate::common::registry::tier_flags(
            crate::common::registry::ConversationSidecar::load()
                .conversations
                .get(c.id.as_str())
        ),
        c.id.as_str()
    );
    // Resume under the same auth profile the conversation was created in.
    let env: Vec<(String, String)> = match &c.auth_config_dir {
        Some(dir) => vec![("CLAUDE_CONFIG_DIR".to_string(), dir.clone())],
        None => Vec::new(),
    };

    let target = target_session(c)
        .or(fallback_session)
        .ok_or_else(|| anyhow!("no target session (no project match)"))?;

    // Exact match — a bare `-t` prefix-matches a longer session name (see `tmux::exact`),
    // which would resume the conversation inside a different project's session.
    let startup = match &c.auth_config_dir {
        Some(_) => startup,
        None => format!(
            "{}{startup}",
            crate::common::frozen::default_profile_prefix(&target)
        ),
    };
    let tmux_target = crate::common::tmux::exact(&target);
    let alive = crate::common::tmux::command()
        .args(["has-session", "-t", &tmux_target])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    // Named here: a resumed Claude fires no hook that sees its title before its next prompt.
    let window_name = c
        .title
        .as_deref()
        .and_then(crate::common::tmux::window_name_arg);
    if alive {
        // Add a window to the existing session and resume in it.
        let mut cmd = crate::common::tmux::command();
        cmd.args(["new-window", "-P", "-F", "#{pane_id}"]);
        cmd.args(["-t", &tmux_target, "-c", &c.cwd]);
        for (k, v) in &env {
            cmd.arg("-e").arg(format!("{k}={v}"));
        }
        if let Some(name) = &window_name {
            cmd.args(["-n", name]);
        }
        // Typed into the pane tmux names: another start may have made its own window the
        // session's current one by then.
        let pane = tmux_output(&mut cmd)
            .map_err(|e| anyhow!("failed to open a new window in '{target}': {e}"))?;
        let _ = crate::common::tmux::command()
            .args(["send-keys", "-t", &pane, &startup, "Enter"])
            .output();
    } else if !ensure_tmux_session_named(
        &target,
        &c.cwd,
        Some(&startup),
        &env,
        window_name.as_deref(),
    ) {
        return Err(anyhow!("failed to create session '{target}'"));
    }

    // Reports that arrived while it had no window are announced once Claude is up.
    crate::common::reports::deliver_after_reopen(c.id.as_str());
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::claude_sessions::{ClaudeSession, ClaudeSessionStatus};

    fn evidence<'a>(
        record: Option<(&'a str, bool)>,
        hook: Option<(&'a str, bool)>,
        resume: Option<&str>,
    ) -> WindowEvidence<'a> {
        WindowEvidence {
            record: record.map(|r| r.0),
            record_has_transcript: record.is_some_and(|r| r.1),
            hook: hook.map(|h| h.0),
            hook_from_cwd: hook.is_some_and(|h| h.1),
            resume: resume.map(str::to_string),
        }
    }

    #[test]
    fn a_first_message_is_never_an_option_or_a_subcommand() {
        assert_eq!(claude_with(None), "claude");
        assert_eq!(claude_with(Some("fix the bug")), "claude 'fix the bug'");
        assert_eq!(claude_with(Some("- buy milk")), "claude -- '- buy milk'");
        assert_eq!(claude_with(Some("update")), "claude 'update '");
        assert_eq!(claude_with(Some("update\n")), "claude 'update '");
        assert_eq!(claude_with(Some("--help")), "claude -- '--help '");
    }

    /// A Claude that just started names itself, and nothing else names it: not the
    /// directory's last hook entry (a child that closed there), not the recency guess.
    #[test]
    fn a_started_claude_with_no_transcript_is_its_own_conversation() {
        let e = evidence(Some(("new", false)), None, None);
        assert_eq!(e.known(), None);
        assert_eq!(e.unproven().as_deref(), Some("new"));
        assert!(e.is_fresh());

        let e = evidence(Some(("new", false)), Some(("closed-child", true)), None);
        assert_eq!(e.known(), None);
        assert_eq!(e.unproven().as_deref(), Some("new"));
    }

    /// The order that was there: the record with a transcript first (it follows
    /// `/clear`), then the pane's hook entry, then the launch id.
    #[test]
    fn what_is_certain_beats_a_record_without_a_transcript() {
        let e = evidence(Some(("b", true)), Some(("a", false)), Some("a"));
        assert_eq!(e.known().as_deref(), Some("b"));
        assert!(!e.is_fresh());
        // A Claude that writes no transcript at `/clear` (2.1.358 does): until the first
        // prompt still the conversation it left.
        let e = evidence(Some(("b", false)), Some(("a", false)), None);
        assert_eq!(e.known().as_deref(), Some("a"));
        let e = evidence(Some(("b", false)), None, Some("a"));
        assert_eq!(e.known().as_deref(), Some("a"));
        // No record at all: the directory's hook entry, as before.
        let e = evidence(None, Some(("a", true)), None);
        assert_eq!(e.known(), None);
        assert_eq!(e.unproven().as_deref(), Some("a"));
        assert!(!e.is_fresh());
    }

    fn claude(status: ClaudeSessionStatus) -> ClaudeSession {
        ClaudeSession {
            pid: 1,
            session_id: Some("a".into()),
            status: Some(status),
            started_at: None,
            status_updated_at: Some(1),
            waiting_for: None,
            job_id: None,
        }
    }

    fn no_summary() -> Option<String> {
        None
    }

    #[test]
    fn busy_overrides_whatever_we_inferred() {
        let s = reconcile_with_claude(
            &claude(ClaudeSessionStatus::Busy),
            Some(SessionStatus::PlanReview),
            no_summary,
        );
        assert_eq!(s, SessionStatus::Working);
    }

    #[test]
    fn idle_clears_a_permission_prompt_the_hook_never_retracted() {
        // state.json keeps the last status a hook reported. If Claude was answered
        // outside hive's view the entry can sit on NeedsPermission indefinitely,
        // pinning the conversation in the Blocked tier — a tier that never empties
        // is a tier that stops being read.
        let s = reconcile_with_claude(
            &claude(ClaudeSessionStatus::Idle),
            Some(SessionStatus::NeedsPermission {
                tool_name: "Bash".into(),
                description: None,
            }),
            no_summary,
        );
        assert_eq!(s, SessionStatus::Waiting);
        assert!(!s.blocks_human());
    }

    #[test]
    fn idle_clears_an_orphaned_background_launch() {
        // The bug this whole change exists for: a backgrounded dev server never
        // exits, so it never emits the `<task-notification>` the transcript pairing
        // waits for, and the conversation reads as busy forever. Claude's own task
        // table says otherwise.
        let s = reconcile_with_claude(
            &claude(ClaudeSessionStatus::Idle),
            Some(SessionStatus::RunningWorkflow {
                summary: "bg: dev server".into(),
            }),
            || Some("bg: dev server".into()),
        );
        assert_eq!(s, SessionStatus::Waiting);
    }

    #[test]
    fn waiting_keeps_the_specific_prompt_we_already_knew_about() {
        // Claude says "a human is needed"; only hive knows it's a plan.
        let s = reconcile_with_claude(
            &claude(ClaudeSessionStatus::Waiting),
            Some(SessionStatus::PlanReview),
            no_summary,
        );
        assert_eq!(s, SessionStatus::PlanReview);
    }

    #[test]
    fn waiting_with_nothing_inferred_still_blocks() {
        // The case that used to read as plain idle: hook entry pruned, prompt long
        // since scrolled out of the transcript tail. Losing this is losing the one
        // window that cannot move without you.
        let s = reconcile_with_claude(&claude(ClaudeSessionStatus::Waiting), None, no_summary);
        assert_eq!(s, SessionStatus::NeedsInput { reason: None });
        assert!(s.blocks_human());
    }

    #[test]
    fn waiting_discards_a_non_blocking_inference() {
        let s = reconcile_with_claude(
            &claude(ClaudeSessionStatus::Waiting),
            Some(SessionStatus::Working),
            no_summary,
        );
        assert!(s.blocks_human());
    }

    #[test]
    fn waiting_carries_claudes_reason_when_it_gives_one() {
        let mut c = claude(ClaudeSessionStatus::Waiting);
        c.waiting_for = Some("approve the migration".into());
        let s = reconcile_with_claude(&c, None, no_summary);
        assert_eq!(
            s,
            SessionStatus::NeedsInput {
                reason: Some("approve the migration".into())
            }
        );
    }

    #[test]
    fn shell_takes_its_summary_from_the_transcript() {
        let s = reconcile_with_claude(&claude(ClaudeSessionStatus::Shell), None, || {
            Some("bg: Start the API dev server on port 4000".into())
        });
        assert_eq!(
            s,
            SessionStatus::RunningWorkflow {
                summary: "bg: Start the API dev server on port 4000".into()
            }
        );
    }

    #[test]
    fn shell_still_reports_when_the_transcript_has_no_summary() {
        // The launch can have scrolled out of the 256KB tail. Claude says a shell is
        // running; not knowing which one is no reason to report the session as idle.
        let s = reconcile_with_claude(&claude(ClaudeSessionStatus::Shell), None, no_summary);
        assert_eq!(
            s,
            SessionStatus::RunningWorkflow {
                summary: "background shell".into()
            }
        );
    }

    #[test]
    fn the_transcript_tail_is_only_read_for_shell() {
        // Reading it is the expensive part of the status pass, and only one of the
        // four states can use the result. Measured on this machine: 2 of 11 live
        // conversations, rather than all 11 on every tick.
        for status in [
            ClaudeSessionStatus::Busy,
            ClaudeSessionStatus::Idle,
            ClaudeSessionStatus::Waiting,
        ] {
            let mut read = false;
            reconcile_with_claude(&claude(status), None, || {
                read = true;
                None
            });
            assert!(!read, "{status:?} must not read the transcript");
        }
    }

    #[test]
    fn the_transcript_is_skipped_only_where_it_cannot_change_the_row() {
        let settled = [
            ClaudeSessionStatus::Busy,
            ClaudeSessionStatus::Idle,
            ClaudeSessionStatus::Shell,
        ];
        for status in settled {
            let record = claude(status);
            assert!(!transcript_has_a_say(Some(&record), true), "{status:?}");
            // Its last entry is the only time of last use there is.
            assert!(transcript_has_a_say(Some(&record), false), "{status:?}");
            // What makes the skip safe: nothing a transcript can say survives.
            let unread = reconcile_with_claude(&record, None, no_summary);
            for said in [
                ClaudeStatus::Waiting,
                ClaudeStatus::PlanReview,
                ClaudeStatus::QuestionAsked,
                ClaudeStatus::EditApproval("a.rs".into()),
                ClaudeStatus::NeedsPermission("Bash: ls".into(), None),
                ClaudeStatus::Unknown,
            ] {
                let said = convert_claude_to_session_status(&said);
                assert_eq!(
                    reconcile_with_claude(&record, Some(said), no_summary),
                    unread
                );
            }
        }
        // `waiting` needs it for what is asked; without a record it is all there is.
        assert!(transcript_has_a_say(
            Some(&claude(ClaudeSessionStatus::Waiting)),
            true
        ));
        assert!(transcript_has_a_say(None, true));
    }

    #[test]
    fn a_window_whose_record_settles_it_costs_no_transcript_read() {
        let entry = "2026-12-04T16:39:47+00:00";
        // Whether the transcript was read, then the status and the time of last use.
        let row = |record: Option<ClaudeSessionStatus>, hook: bool, used: Option<&str>| {
            let mut c = remote_reg().conversations.into_values().next().unwrap();
            c.status = hook.then_some(ConversationStatus {
                status: SessionStatus::Working,
                needs_attention: false,
            });
            c.last_activity = used.map(str::to_string);
            let record = record.map(claude);
            let mut read = false;
            status_from_transcript(&mut c, record.as_ref(), |_| {
                read = true;
                Some(jsonl::JsonlStatus {
                    status: ClaudeStatus::PlanReview,
                    timestamp: Some(entry.parse().unwrap()),
                })
            });
            (read, c.status.map(|s| s.status), c.last_activity)
        };
        let used = Some("2026-12-01T10:00:00+00:00");
        let kept = used.map(str::to_string);
        let plan = Some(SessionStatus::PlanReview);
        use ClaudeSessionStatus::{Busy, Idle, Shell, Waiting};
        for settled in [Busy, Idle, Shell] {
            assert_eq!(row(Some(settled), false, used), (false, None, kept.clone()));
            // Nothing else gave a time of last use: the last entry does.
            let (read, _, last) = row(Some(settled), false, None);
            assert!(read, "{settled:?}");
            assert_eq!(last.as_deref(), Some(entry));
        }
        for open in [Some(Waiting), None] {
            assert_eq!(row(open, false, used), (true, plan.clone(), kept.clone()));
            // A hook status is never read over.
            assert!(!row(open, true, used).0);
        }
    }

    // ── The remote view: local actions never take a remote row ──

    fn remote_reg() -> ConversationRegistry {
        let wire = |id: &str, live: bool| -> Conversation {
            let mut v = serde_json::json!({
                "id": id, "cwd": "/p", "parent": "hive",
                "lifecycle": if live { "Live" } else { "Closed" },
                "last_activity": chrono::Utc::now().to_rfc3339(),
            });
            if live {
                v["placement"] = serde_json::json!({"session_name": "s", "window_index": "1", "window_name": "w"});
            }
            serde_json::from_value(v).unwrap()
        };
        let mut reg = ConversationRegistry::default();
        reg.conversations.insert("here".into(), wire("here", true));
        reg.merge_remote(
            "mini",
            vec![wire("there", true), wire("there-closed", false)],
            false,
            14,
            chrono::Utc::now(),
        );
        reg
    }

    #[test]
    fn remote_windows_never_enter_the_recovery_frame() {
        let seen = live_windows(&remote_reg());
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].claude_session_id, "here");
    }

    #[test]
    fn a_remote_conversation_is_never_resumed_here() {
        let reg = remote_reg();
        for id in ["there", "there-closed"] {
            let err = reopen_conversation(&reg.conversations[id], Some("s".into()))
                .unwrap_err()
                .to_string();
            assert!(err.contains("runs on mini, not here"), "{err}");
            assert_eq!(target_session(&reg.conversations[id]), None);
        }
    }
    #[test]
    fn last_used_is_the_entry_then_the_hook_then_the_mtime() {
        let (entry, hook, mtime) = (
            "2026-12-04T16:39:47+00:00",
            "2026-12-15T09:50:00+00:00",
            "2026-12-15T09:49:22+00:00",
        );
        // A newer hook stamp (a Notification) and a touched file both lose to the entry.
        assert_eq!(
            settle_last_activity(Some(entry), Some(hook.into()), Some(mtime)).as_deref(),
            Some(entry)
        );
        // No entry yet: the hook's stamp, and the mtime only when there is no hook.
        assert_eq!(
            settle_last_activity(None, Some(hook.into()), Some(mtime)).as_deref(),
            Some(hook)
        );
        assert_eq!(
            settle_last_activity(None, None, Some(mtime)).as_deref(),
            Some(mtime)
        );
        assert_eq!(settle_last_activity(None, None, None), None);
    }

    #[test]
    fn an_idle_conversation_is_never_newer_than_when_it_went_idle() {
        let idle_ms = chrono::DateTime::parse_from_rfc3339("2026-12-04T16:39:47Z")
            .unwrap()
            .timestamp_millis();
        let idle = Some("2026-12-04T16:39:47+00:00".to_string());
        // A hook stamp or a touched file's mtime from today is cut back.
        assert_eq!(
            cap_at_idle(Some("2026-12-15T09:49:22+00:00".into()), Some(idle_ms)),
            idle
        );
        // Nothing known, or unreadable: the transition is the answer.
        assert_eq!(cap_at_idle(None, Some(idle_ms)), idle);
        assert_eq!(cap_at_idle(Some("garbage".into()), Some(idle_ms)), idle);
        // An earlier time stands (a thawed window went "idle" when it started).
        let earlier = Some("2026-12-01T10:00:00+00:00".to_string());
        assert_eq!(cap_at_idle(earlier.clone(), Some(idle_ms)), earlier);
        // No transition time from Claude: nothing to cap with.
        let today = Some("2026-12-15T09:49:22+00:00".to_string());
        assert_eq!(cap_at_idle(today.clone(), None), today);
    }

    #[test]
    fn a_kill_goes_to_the_pane_that_was_seen_or_nowhere() {
        let at = |pane: &str| {
            let place = TmuxPlacement {
                session_name: "s".into(),
                window_index: "4".into(),
                window_name: String::new(),
                pane_id: Some(pane.into()),
            };
            ConversationRegistry::from_shadow(
                &HookState::default(),
                &[],
                &HashMap::from([("aaaaaaaa-1".to_string(), place)]),
                &ConversationSidecar::default(),
            )
        };
        let hit = |pane, id, seen| pane_holding(&at(pane), id, seen, "nothing was closed");
        assert_eq!(hit("%7", "aaaaaaaa-1", Some("%7")).unwrap(), "%7");
        assert_eq!(hit("%7", "aaaaaaaa-1", None).unwrap(), "%7");
        // Resumed in another window meanwhile.
        let why = hit("%9", "aaaaaaaa-1", Some("%7")).unwrap_err().to_string();
        assert!(why.contains("moved to window 4 of 's'"), "{why}");
        let why = hit("%7", "bbbbbbbb-1", Some("%7")).unwrap_err().to_string();
        assert!(why.contains("bbbbbbbb no longer runs"), "{why}");
        assert!(why.ends_with("nothing was closed"), "{why}");
    }
}
