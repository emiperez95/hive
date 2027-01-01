//! `hive link`: an address for a conversation, and what a click on one does (docs/links.md).
//!
//! - **A click only shows.** A conversation with a window is brought in front of the client
//!   that clicked; any other one is shown in a popup, which reads its transcript and starts
//!   nothing. Enter there reopens it, and that is a person's key.
//! - **The address is untrusted** (`common/links.rs`): an id comes out of it or nothing does,
//!   and that id is looked up before anything happens.
//! - tmux runs the hidden commands with `run-shell`, which shows what they print over the
//!   person's pane. So they print nothing, and say what there is to say on the status line.

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use crate::common::asleep::{self, hive_program, VIEW_COMMAND};
use crate::common::config::{is_hidden_session, HiveConfig};
use crate::common::conversations::{gather_conversations_since, reopen_conversation};
use crate::common::links;
use crate::common::process::is_uuidish;
use crate::common::registry::{ConversationRegistry, ConversationSidecar};
use crate::common::reports::short;
use crate::common::tmux::{self, sh_quote, ClientInfo};

/// A link may be old: a closed conversation that no project claims is listed for this long.
const DAYS: i64 = 3650;

// ── Making one ──────────────────────────────────────────────────────────────

/// `hive link [id…]`: one Markdown link a line.
pub fn run_link(ids: Vec<String>) -> Result<()> {
    let wanted = match ids.is_empty() {
        true => vec![None],
        false => ids.into_iter().map(Some).collect(),
    };
    let ids = wanted
        .into_iter()
        .map(|id| crate::cli::spawn::resolve_id(id, "hive link"))
        .collect::<Result<Vec<String>>>()?;
    let port = HiveConfig::load().web.port;
    let reg = gather_conversations_since(DAYS);
    let overlays = ConversationSidecar::load().conversations;
    for id in &ids {
        let title = match reg.conversations.get(id) {
            Some(c) => c.title.clone(),
            // A child asked on another machine: only its page here can show it.
            None if overlays.get(id).is_some_and(|o| o.remote.is_some()) => None,
            None => bail!("no conversation '{id}' that hive can see"),
        };
        println!("{}", links::markdown(&title.unwrap_or_default(), id, port));
    }
    Ok(())
}

// ── Following one ───────────────────────────────────────────────────────────

/// What a click on a link to a conversation shows.
#[derive(Debug, PartialEq)]
enum Shows {
    /// The window it is in, by the id of its pane: Claude, or the view of a sleeping one.
    Window(String),
    /// It is in no window: its quick view, in a popup.
    Popup,
    /// Nothing, and why.
    Nothing(String),
}

/// `elsewhere` names the machine that has it, when this one doesn't know it.
fn shows(
    id: &str,
    reg: &ConversationRegistry,
    elsewhere: impl FnOnce() -> Option<String>,
) -> Shows {
    let name = short(id);
    let on = |host: &str| Shows::Nothing(format!("{name} is on {host}, not on this machine"));
    let Some(c) = reg.conversations.get(id) else {
        return match elsewhere() {
            Some(host) => on(&host),
            None => Shows::Nothing(format!("no conversation {name} that hive can see")),
        };
    };
    if let Some(host) = &c.host {
        return on(host);
    }
    if let Some(p) = &c.placement {
        return match &p.pane_id {
            Some(pane) if !is_hidden_session(&p.session_name) => Shows::Window(pane.clone()),
            _ => Shows::Nothing(format!("the window of {name} is not known")),
        };
    }
    if let Some(key) = &c.foreman {
        return Shows::Nothing(format!("{name} is in foreman ({key}): go on with it there"));
    }
    Shows::Popup
}

/// The machine that has `id`: of a child asked there, or by the running dashboard, which
/// holds the other machines' rows. Only for the message.
fn elsewhere(id: &str, port: u16) -> Option<String> {
    let overlay = ConversationSidecar::load().conversations.remove(id);
    if let Some(remote) = overlay.and_then(|o| o.remote) {
        return Some(remote);
    }
    ["/api/active", "/api/conversations"]
        .iter()
        .find_map(|path| {
            let api = format!("127.0.0.1:{port}");
            let answer = crate::common::federation::http_get_quick(&api, path).ok()?;
            host_of(&serde_json::from_str(&answer).ok()?, id)
        })
}

/// The `host` on the row of `id` in a list of the dashboard.
fn host_of(rows: &Value, id: &str) -> Option<String> {
    match rows {
        Value::Array(all) => all.iter().find_map(|r| host_of(r, id)),
        Value::Object(row) => {
            let named = |key: &str| row.get(key).and_then(Value::as_str);
            if named("id") == Some(id) || named("session_id") == Some(id) {
                return named("host").map(str::to_string);
            }
            row.get("windows").and_then(|w| host_of(w, id))
        }
        _ => None,
    }
}

/// `hive link-click`: run by tmux, with the address under the mouse.
pub fn run_link_click(client: &str, address: &str) -> Result<()> {
    let port = HiveConfig::load().web.port;
    let (Some(id), Some(here)) = (links::parse(address, port), client_at(client)) else {
        return Ok(());
    };
    let reg = gather_conversations_since(DAYS);
    match shows(id, &reg, || elsewhere(id, port)) {
        Shows::Window(pane) if pane == here.pane_id => {
            tmux::tell_client(client, "hive: that link is to this conversation");
        }
        Shows::Window(pane) => {
            if !go(&here, |tty| tmux::switch_client_to_pane(tty, &pane)) {
                tmux::tell_client(client, "hive: its window is gone");
            }
        }
        Shows::Popup => popup(id, client),
        Shows::Nothing(why) => tmux::tell_client(client, &format!("hive: {why}")),
    }
    Ok(())
}

/// The quick view of `id` over what the client shows. Returns when it is closed.
fn popup(id: &str, client: &str) {
    let view = format!(
        "{} {VIEW_COMMAND} {} --peek {}",
        sh_quote(&hive_program().to_string_lossy()),
        sh_quote(id),
        sh_quote(client)
    );
    let _ = tmux::command()
        .args([
            "display-popup",
            "-c",
            client,
            "-E",
            "-w",
            "90%",
            "-h",
            "85%",
        ])
        .arg(&view)
        .output();
}

/// `hive link-open`: Enter in that popup. An error is shown there.
pub fn run_link_open(client: &str, id: &str) -> Result<()> {
    if !is_uuidish(id) {
        bail!("'{id}' is not a conversation id");
    }
    let here = client_at(client).ok_or_else(|| anyhow!("its terminal is gone"))?;
    let gone = || anyhow!("no conversation {} that hive can see", short(id));
    let asleep = |reg: &ConversationRegistry| {
        let c = reg.conversations.get(id);
        c.map(|c| c.is_asleep() && c.placement.is_none())
    };
    let session = if asleep(&gather_conversations_since(DAYS)).ok_or_else(gone)? {
        // Its view is on the screen already, so Claude it is. That window is opened behind the
        // session's current one, so it is looked up.
        let session = asleep::wake(id)?.session().to_string();
        let reg = gather_conversations_since(DAYS);
        let now = reg.conversations.get(id).and_then(|c| c.placement.as_ref());
        if let Some(pane) = now.and_then(|p| p.pane_id.as_deref()) {
            if go(&here, |tty| tmux::switch_client_to_pane(tty, pane)) {
                return Ok(());
            }
        }
        session
    } else {
        // Looked at again under the lock: it may run by now, and a second Claude must not
        // write the same transcript.
        let _lock = asleep::locked(id)?;
        let reg = gather_conversations_since(DAYS);
        let c = reg.conversations.get(id).ok_or_else(gone)?;
        match c.placement.as_ref().and_then(|p| p.pane_id.clone()) {
            Some(pane) => {
                if !go(&here, |tty| tmux::switch_client_to_pane(tty, &pane)) {
                    bail!("its window is gone");
                }
                return Ok(());
            }
            None => reopen_conversation(c, Some(here.session.clone()))?,
        }
    };
    if !go(&here, |tty| tmux::switch_client_to(tty, &session, None)) {
        bail!("it runs again in '{session}', but this terminal could not be moved there");
    }
    Ok(())
}

/// The client at `tty`, where it is now. What names no client is nobody's click.
fn client_at(tty: &str) -> Option<ClientInfo> {
    let all = tmux::list_clients();
    all.into_iter().find(|c| !c.control && c.tty == tty)
}

// ── And back ────────────────────────────────────────────────────────────────
//
// tmux's own ways back are two: `switch-client -l` between sessions and `last-window` inside
// one, and neither knows which of them a click was. So the pane that was left is kept, in an
// option of the tmux server, which ends with the panes it names.

fn back_option(tty: &str) -> String {
    let name = tty.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    format!("@hive_back{name}")
}

/// Move the client, and remember the pane it was on.
fn go(here: &ClientInfo, switch: impl FnOnce(&str) -> bool) -> bool {
    let moved = switch(&here.tty);
    if moved {
        let _ = tmux::command()
            .args(["set-option", "-s", &back_option(&here.tty), &here.pane_id])
            .output();
    }
    moved
}

/// `hive link-back`: to where the last link was followed, and from there forth again.
pub fn run_link_back(client: &str) -> Result<()> {
    let Some(here) = client_at(client) else {
        return Ok(());
    };
    let pane = tmux::command()
        .args(["show-options", "-sqv", &back_option(client)])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if pane.is_empty() {
        tmux::tell_client(client, "hive: no link was followed here yet");
    } else if !go(&here, |tty| tmux::switch_client_to_pane(tty, &pane)) {
        tmux::tell_client(client, "hive: the window you came from is closed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::registry::Conversation;
    use serde_json::json;

    const ID: &str = "38139292-442c-47ff-8169-51a81aae73fa";

    /// What a click shows of a conversation with these fields.
    fn click(fields: Value) -> Shows {
        let mut row = json!({"id": ID, "cwd": "/w", "lifecycle": "Closed"});
        for (k, v) in fields.as_object().unwrap() {
            row[k] = v.clone();
        }
        let c: Conversation = serde_json::from_value(row).unwrap();
        let mut reg = ConversationRegistry::default();
        reg.conversations.insert(ID.into(), c);
        shows(ID, &reg, || panic!("it is known here"))
    }

    fn says(s: Shows) -> String {
        match s {
            Shows::Nothing(why) => why,
            other => panic!("{other:?}"),
        }
    }

    fn placed(session: &str) -> Value {
        json!({"session_name": session, "window_index": "3", "window_name": "w", "pane_id": "%7"})
    }

    #[test]
    fn each_kind_of_conversation() {
        let window = Shows::Window("%7".into());
        assert_eq!(click(json!({"placement": placed("P proj")})), window);
        // Asleep with its view, and one foreman holds that a window here has open as well.
        let now = "2026-01-01T00:00:00Z";
        for (k, v) in [("asleep", now), ("foreman", "hive/x")] {
            assert_eq!(click(json!({"placement": placed("P proj"), k: v})), window);
        }
        assert_eq!(click(json!({})), Shows::Popup);
        assert_eq!(click(json!({"asleep": now})), Shows::Popup);
        let held = says(click(json!({"foreman": "hive/x"})));
        assert!(held.contains("in foreman (hive/x)"), "{held}");
        let far = json!({"host": "pc", "placement": placed("P proj @pc")});
        assert!(says(click(far)).contains("is on pc"));
        let hidden = json!({"placement": placed("__hive_web")});
        assert!(says(click(hidden)).contains("not known"));
    }

    #[test]
    fn an_unknown_one_says_where_it_is_or_that_nobody_knows() {
        let reg = ConversationRegistry::default();
        assert!(says(shows(ID, &reg, || None)).contains("no conversation 38139292"));
        assert!(says(shows(ID, &reg, || Some("pc".into()))).contains("is on pc"));
    }

    #[test]
    fn the_dashboards_lists_name_the_machine() {
        let active = json!([{"name": "x", "windows": [{"session_id": "o"}]},
            {"name": "y", "host": "pc", "windows": [{"session_id": ID, "host": "pc"}]}]);
        assert_eq!(host_of(&active, ID).as_deref(), Some("pc"));
        let list = json!([{"id": ID, "host": "box"}]);
        assert_eq!(host_of(&list, ID).as_deref(), Some("box"));
        assert_eq!(host_of(&json!([{"id": ID}]), ID), None);
        assert_eq!(host_of(&json!({"error": "x"}), ID), None);
    }

    #[test]
    fn the_way_back_is_kept_per_client() {
        assert_eq!(back_option("/dev/ttys054"), "@hive_back_dev_ttys054");
        assert_eq!(back_option("/dev/pts/3"), "@hive_back_dev_pts_3");
    }
}
