//! Hook event processing from stdin.

use anyhow::Result;

use crate::common::persistence::{
    is_globally_muted, load_auto_approve_sessions, load_muted_projects, load_muted_sessions,
};
use crate::common::tmux::get_current_tmux_session;
use crate::daemon::hooks::handle_hook_event;
use crate::daemon::notifier::notify_needs_attention;
use crate::ipc::messages::{HookEvent, HookState, SessionStatus};

/// Should this needs-attention event ring?
///
/// Mute has three coarse levels (global `M`, project, session) and one fine
/// escape hatch: a conversation's `notify_override`, which wins over all of them.
/// That's the whole point — silence everything, then let one conversation through.
pub(crate) fn should_notify(
    global_mute: bool,
    project_muted: bool,
    session_muted: bool,
    notify_override: bool,
) -> bool {
    notify_override || !(global_mute || project_muted || session_muted)
}

/// The link of the Artifact a PostToolUse payload just published, if it did.
///
/// Only a page publish counts (not a read, a list or an asset upload), and only
/// one whose result carries the link: a refused publish opened nothing.
fn published_artifact_url(json: &serde_json::Value) -> Option<String> {
    let input = json.get("tool_input");
    let action = input.and_then(|i| i.get("action")).and_then(|v| v.as_str());
    let asset = input
        .and_then(|i| i.get("asset"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if asset || action.is_some_and(|a| a != "publish") {
        return None;
    }
    // Measured: the hook gets the tool's STRUCTURED result (`{"url": …, "seq": 3,
    // "updated": true, …}`), not the text the model reads. The text forms are kept
    // for a version that sends them.
    let response = json.get("tool_response")?;
    if let Some(url) = response.get("url").and_then(|v| v.as_str()) {
        return crate::common::chrome::artifact_id(url).map(|_| url.to_string());
    }
    let text = match response {
        serde_json::Value::String(s) => s.clone(),
        other => {
            let t = crate::common::jsonl::tool_result_text(other);
            if t.is_empty() {
                other.to_string()
            } else {
                t
            }
        }
    };
    crate::common::jsonl::artifact_outcome(&text).0
}

/// Claude opens a tab for an Artifact it publishes, even when one is already
/// open. `hive open --dedupe` waits for that tab and closes it in favour of the
/// older one. Detached: the tab may take seconds to appear and a hook must not.
fn collapse_duplicate_tabs(url: &str) {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = Command::new(exe)
        .args(["open", "--dedupe", url])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn();
}

/// Hand Claude text to add to the model's context, the documented hook output shape.
fn print_context(event: &str, text: &str) {
    println!(
        "{}",
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": event,
                "additionalContext": text,
            }
        })
    );
}

/// Process a hook event from stdin
pub fn run_hook(event_type: &str) -> Result<()> {
    use std::io::BufRead;

    // Read JSON from stdin
    let stdin = std::io::stdin();
    let mut input = String::new();
    let reader = stdin.lock();
    if let Some(line) = reader.lines().next() {
        let line = line?;
        input.push_str(&line);
    }

    if input.trim().is_empty() {
        return Ok(());
    }

    // Parse the input JSON
    let json: serde_json::Value =
        serde_json::from_str(&input).unwrap_or_else(|_| serde_json::json!({}));

    let session_id = json
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let cwd = json
        .get("cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // The hook runs inside the Claude pane, so TMUX_PANE identifies which tmux pane
    // this session_id lives in. Recording it lets the TUI/web tell apart multiple
    // Claude instances that share a working directory (one per window/pane).
    let session_id_for_pane = session_id.clone();
    let cwd_for_record = cwd.clone();
    let tmux_pane = std::env::var("TMUX_PANE").ok().filter(|s| !s.is_empty());

    // SessionEnd is a lifecycle event, not a status change: log the close and, only when the
    // user ended the session on purpose, drop the window from the recovery frame. A reboot
    // fires this in every running Claude at once with `reason: "other"`, and those must leave
    // the frame alone — it is the list of what to reopen (see
    // `activity::session_end_drops_window`). Handled here since it has no HookEvent variant.
    if event_type == "SessionEnd" {
        use crate::common::activity;
        let reason = json.get("reason").and_then(|v| v.as_str());
        // First: Claude gives this hook about a second, and the next one reads it.
        if reason == Some("clear") {
            crate::common::modes::note_cleared(&session_id);
        }
        let session_name = activity::OpenWindowsState::load()
            .windows
            .get(&session_id)
            .map(|w| w.session_name.clone())
            .unwrap_or_default();
        if activity::session_end_drops_window(reason) {
            activity::remove_window(&session_id);
            // The same deliberate exit, for a spawned child that never reported: its
            // manager is told, and woken if it was waiting. A signal (`other`) says
            // nothing here: a reboot sends it to every Claude at once, and a freeze
            // kills the window the same way.
            crate::common::reports::note_ended(&session_id, "exited");
        }
        activity::log_window_close(&session_id, &session_name, reason);
        return Ok(());
    }

    // A Claude that starts or takes a prompt is awake, however it was started.
    if matches!(event_type, "SessionStart" | "UserPromptSubmit") {
        crate::common::asleep::seen_running(&session_id);
    }

    // Modes (`common/modes.rs`): a SessionStart has no HookEvent of its own — it only
    // re-injects a mode's protocol (whole after a compact or a resume, the first time
    // otherwise). After `/clear` this is a new conversation, which first takes the mode of
    // the one it replaces. A prompt gets the protocol, a one-line reminder, or the off notice.
    if event_type == "SessionStart" {
        let source = json.get("source").and_then(|v| v.as_str()).unwrap_or("");
        let fresh = matches!(source, "compact" | "resume");
        if source == "clear" {
            crate::common::modes::carry_over(&session_id);
        }
        if let Some(text) = crate::common::modes::hook_context(&session_id, fresh) {
            print_context("SessionStart", &text);
        }
        return Ok(());
    }
    if event_type == "UserPromptSubmit" {
        if let Some(text) = crate::common::modes::hook_context(&session_id, false) {
            print_context("UserPromptSubmit", &text);
        }
    }

    // The permission mode of a conversation hive started in one. At the moments it can
    // change or that end a turn, not on every tool call.
    let switches_plan = || {
        matches!(
            json.get("tool_name").and_then(|v| v.as_str()),
            Some("ExitPlanMode" | "EnterPlanMode")
        )
    };
    if matches!(event_type, "UserPromptSubmit" | "Stop")
        || (event_type == "PostToolUse" && switches_plan())
    {
        if let Some(mode) = json.get("permission_mode").and_then(|v| v.as_str()) {
            crate::common::registry::note_permission_mode(&session_id, mode);
        }
    }

    // Build HookEvent based on event type
    let hook_event = match event_type {
        "Stop" => HookEvent::Stop { session_id, cwd },
        "PreToolUse" => {
            let tool_name = json
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let tool_input = json.get("tool_input").cloned();
            HookEvent::PreToolUse {
                session_id,
                cwd,
                tool_name,
                tool_input,
            }
        }
        "PostToolUse" => {
            let tool_name = json
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            if tool_name == "Artifact" {
                if let Some(url) = published_artifact_url(&json) {
                    collapse_duplicate_tabs(&url);
                }
            }
            HookEvent::PostToolUse {
                session_id,
                cwd,
                tool_name,
            }
        }
        "PermissionRequest" => {
            let tool_name = json
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let tool_input = json.get("tool_input").cloned();
            HookEvent::PermissionRequest {
                session_id,
                cwd,
                tool_name,
                tool_input,
            }
        }
        "UserPromptSubmit" => HookEvent::UserPromptSubmit { session_id, cwd },
        "Notification" => {
            let message = json
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            HookEvent::Notification {
                session_id,
                cwd,
                message,
            }
        }
        _ => {
            eprintln!("Unknown hook event type: {}", event_type);
            return Ok(());
        }
    };

    // Load state, process event, save state
    let mut state = HookState::load();

    // Check auto-approve before notifications so we can skip alerting for auto-approved requests
    // Skip auto-approve for plans (ExitPlanMode) and questions (AskUserQuestion) — those need human input
    let mut auto_approved = false;
    let tool_name_str = json.get("tool_name").and_then(|v| v.as_str()).unwrap_or("");
    let is_human_input = tool_name_str == "ExitPlanMode" || tool_name_str == "AskUserQuestion";
    if event_type == "PermissionRequest" && !is_human_input {
        if let Some(tmux_session) = get_current_tmux_session() {
            let auto_approve = load_auto_approve_sessions();
            if auto_approve.contains(&tmux_session) {
                auto_approved = true;
                println!(
                    "{}",
                    serde_json::json!({
                        "hookSpecificOutput": {
                            "hookEventName": "PermissionRequest",
                            "decision": {
                                "behavior": "allow"
                            }
                        }
                    })
                );
            }
        }
    }

    let updated = handle_hook_event(&mut state, hook_event);

    // Record which tmux pane this session is running in (pane-id → session_id link).
    if let Some(pane) = &tmux_pane {
        if let Some(session) = state.sessions.get_mut(&session_id_for_pane) {
            session.tmux_pane = Some(pane.clone());
        }
        // Mirror the Claude conversation title (set by `/rename` or auto-generated) into the
        // tmux window name. The hook runs inside the Claude pane, so this is event-driven —
        // every hook fire keeps the window name current without polling.
        crate::common::tmux::sync_window_name_for_pane(pane);

        // Record this window into the "currently open" snapshot so it can be recovered after
        // a machine restart. Query the pane (post-sync, so #{window_name} carries the latest
        // Claude title) for its session + window identity; the auth profile comes from this
        // hook process's own env (inherited from the Claude pane).
        if let Some(info) = crate::common::tmux::display_message_for_pane(
            pane,
            "#{session_name}\t#{window_index}\t#{window_name}",
        ) {
            let mut parts = info.splitn(3, '\t');
            if let (Some(session_name), Some(window_index), Some(window_name)) =
                (parts.next(), parts.next(), parts.next())
            {
                crate::common::activity::record_window_seen(&crate::common::activity::WindowSeen {
                    claude_session_id: session_id_for_pane.clone(),
                    session_name: session_name.to_string(),
                    window_index: window_index.to_string(),
                    window_name: window_name.to_string(),
                    cwd: cwd_for_record.clone(),
                    claude_config_dir: std::env::var("CLAUDE_CONFIG_DIR")
                        .ok()
                        .filter(|s| !s.is_empty()),
                });
            }
        }
    }

    if let Some(updated_session) = updated {
        // Send notification if session needs attention, not muted, and not auto-approved
        if updated_session.needs_attention && !auto_approved {
            let muted = load_muted_sessions();
            let global_mute = is_globally_muted();

            // Try to find the tmux session name by matching cwd
            let session_name = updated_session
                .cwd
                .rsplit('/')
                .next()
                .unwrap_or(&updated_session.session_id);

            // Project-level mute (a remembered preference): resolve the cwd's
            // project and suppress if it's muted. Guarded so the common case (no
            // muted projects) pays nothing beyond a tiny file read.
            let project_muted = {
                let muted_projects = load_muted_projects();
                !muted_projects.is_empty()
                    && crate::common::registry::resolve_parent(
                        &updated_session.cwd,
                        &crate::common::worktree::WorktreeState::load(),
                        &crate::common::projects::ProjectRegistry::load(),
                    )
                    .map(|p| p.split('/').next().unwrap_or(&p).to_string())
                    .map(|k| muted_projects.contains(&k))
                    .unwrap_or(false)
            };

            // The per-conversation override beats every mute level. Only consulted
            // when something would otherwise silence this event, so the unmuted
            // common path never touches conversations.json.
            let session_muted = muted.contains(session_name);
            let override_notify = (global_mute || project_muted || session_muted)
                && crate::common::registry::ConversationSidecar::load()
                    .notify_override(&updated_session.session_id);

            if should_notify(global_mute, project_muted, session_muted, override_notify) {
                let status_text = match &updated_session.status {
                    SessionStatus::NeedsPermission { tool_name, .. } => {
                        format!("needs permission: {}", tool_name)
                    }
                    SessionStatus::EditApproval { filename } => {
                        format!("edit approval: {}", filename)
                    }
                    SessionStatus::PlanReview => "plan ready".to_string(),
                    SessionStatus::QuestionAsked => "question asked".to_string(),
                    _ => "needs attention".to_string(),
                };
                // Say so when the only reason this rang is the override — otherwise a
                // notification arriving under global mute reads like a bug.
                let status_text = if override_notify {
                    format!("🔔 {status_text}")
                } else {
                    status_text
                };
                notify_needs_attention(session_name, &status_text);
            }
        }
    }

    // Clean up stale sessions (>10 minutes inactive)
    state.cleanup_stale_sessions(600);

    // Save state atomically
    state.save()?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{published_artifact_url, should_notify};

    #[test]
    fn test_notifies_when_nothing_is_muted() {
        assert!(should_notify(false, false, false, false));
    }

    #[test]
    fn test_each_mute_level_silences() {
        assert!(!should_notify(true, false, false, false)); // global
        assert!(!should_notify(false, true, false, false)); // project
        assert!(!should_notify(false, false, true, false)); // session
    }

    #[test]
    fn test_override_beats_every_mute_level() {
        // The point of the override: silence everything, let one conversation ring.
        assert!(should_notify(true, false, false, true));
        assert!(should_notify(false, true, false, true));
        assert!(should_notify(false, false, true, true));
        assert!(should_notify(true, true, true, true));
    }

    #[test]
    fn a_publish_result_names_the_artifact_and_nothing_else_does() {
        let payload = |input: serde_json::Value, response: serde_json::Value| serde_json::json!({"tool_name": "Artifact", "tool_input": input, "tool_response": response});
        let ok =
            "Published /tmp/p.html at https://claude.ai/artifact/abc (Version 2, version id 1-a)";
        let url = Some("https://claude.ai/artifact/abc".to_string());
        // `action` omitted means publish; the response may be text or blocks.
        assert_eq!(
            published_artifact_url(&payload(
                serde_json::json!({"file_path": "/tmp/p.html"}),
                ok.into()
            )),
            url
        );
        assert_eq!(
            published_artifact_url(&payload(
                serde_json::json!({"action": "publish"}),
                serde_json::json!([{"type": "text", "text": ok}])
            )),
            url
        );
        // What Claude actually sends: the structured result.
        assert_eq!(
            published_artifact_url(&payload(
                serde_json::json!({"file_path": "/tmp/p.html"}),
                serde_json::json!({"url": "https://claude.ai/artifact/abc", "seq": 3, "updated": true})
            )),
            url
        );
        assert_eq!(
            published_artifact_url(&payload(
                serde_json::json!({}),
                serde_json::json!({"url": "https://example.com/not-an-artifact"})
            )),
            None
        );
        // A read mentions the link too, and opened no tab.
        assert_eq!(
            published_artifact_url(&payload(serde_json::json!({"action": "read"}), ok.into())),
            None
        );
        assert_eq!(
            published_artifact_url(&payload(serde_json::json!({"asset": true}), ok.into())),
            None
        );
        // A refused publish carries no link.
        assert_eq!(
            published_artifact_url(&payload(
                serde_json::json!({}),
                "Refused: read it first".into()
            )),
            None
        );
    }
}
