//! `hive link`: an address for a conversation, and what a click on one does (docs/links.md).
//!
//! - **A click only shows.** A conversation with a window is brought in front of the client
//!   that clicked; any other one is shown in a popup, which reads its transcript and starts
//!   nothing. Enter there reopens it, and that is a person's key.
//! - **The address is untrusted** (`common/links.rs`): an id comes out of it or nothing does,
//!   and that id is looked up before anything happens.
//! - tmux runs `link-click` and `link-back` with `run-shell`, which shows what they print over the
//!   person's pane. So they print nothing, and say what there is to say on the status line.

use anyhow::{anyhow, bail, Result};
use serde_json::Value;

use crate::common::asleep::{hive_program, VIEW_COMMAND};
use crate::common::config::{is_hidden_session, HiveConfig};
use crate::common::conversations::{bring_back, gather_conversations_since, ANY_AGE};
use crate::common::links;
use crate::common::process::is_uuidish;
use crate::common::registry::{is_plain_id, ConversationRegistry, ConversationSidecar};
use crate::common::reports::short;
use crate::common::tmux::{self, sh_quote, ClientInfo};

// ── Making one ──────────────────────────────────────────────────────────────

/// `hive link [id…]`: one Markdown link a line, or none when one of the ids is wrong.
pub fn run_link(ids: Vec<String>) -> Result<()> {
    let wanted = match ids.is_empty() {
        true => vec![crate::cli::spawn::resolve_id(None, "hive link")?],
        false => ids,
    };
    let port = HiveConfig::load().web.port;
    let reg = gather_conversations_since(ANY_AGE);
    // A child asked on another machine has no row here, and its page here can show it.
    let overlays = ConversationSidecar::load().conversations;
    let away = overlays.iter().filter(|(_, o)| o.remote.is_some());
    let known: std::collections::BTreeSet<&str> = (reg.conversations.keys())
        .chain(away.map(|(id, _)| id))
        .map(String::as_str)
        .filter(|id| is_uuidish(id))
        .collect();
    let mut out = String::new();
    for id in &wanted {
        let id = one_of(&known, id.trim())?;
        let title = reg.conversations.get(id).and_then(|c| c.title.as_deref());
        out.push_str(&links::markdown(title.unwrap_or_default(), id, port));
        out.push('\n');
    }
    print!("{out}");
    Ok(())
}

/// The full id that `wanted`, an id or the start of one, means.
fn one_of<'a>(known: &std::collections::BTreeSet<&'a str>, wanted: &str) -> Result<&'a str> {
    if !is_plain_id(wanted) {
        bail!("'{wanted}' is not a conversation id, nor the start of one");
    }
    let mut hits = known.iter().filter(|id| id.starts_with(wanted));
    match (hits.next(), hits.next()) {
        (Some(id), None) => Ok(id),
        (Some(_), Some(_)) => bail!("'{wanted}' matches several conversations"),
        _ => bail!("no conversation '{wanted}' that hive can see"),
    }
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
    let api = format!("127.0.0.1:{port}");
    let answer = crate::common::federation::http_get_quick(&api, "/api/conversations").ok()?;
    let rows: Vec<Value> = serde_json::from_str(&answer).ok()?;
    host_of(&rows, id)
}

/// The `host` on the row of `id` in the dashboard's list of conversations.
fn host_of(rows: &[Value], id: &str) -> Option<String> {
    let row = rows.iter().find(|r| r["id"] == id)?;
    row["host"].as_str().map(str::to_string)
}

/// `hive link-click`: run by tmux, with the address under the mouse.
pub fn run_link_click(client: &str, address: &str) -> Result<()> {
    let port = HiveConfig::load().web.port;
    let Some(here) = client_at(client) else {
        return Ok(()); // it left meanwhile, and nobody is there to be told
    };
    let Some(id) = links::parse(address, port) else {
        let why = format!("hive: that is no link to a conversation of this hive (port {port})");
        tmux::tell_client(client, &why);
        return Ok(());
    };
    let reg = gather_conversations_since(ANY_AGE);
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
    let at = bring_back(id, Some(here.session.clone()))?;
    let session = &at.session_name;
    let moved = match &at.pane_id {
        Some(pane) => go(&here, |tty| tmux::switch_client_to_pane(tty, pane)),
        // Its Claude was not seen yet: the window that was made last is the current one.
        None => go(&here, |tty| tmux::switch_client_to(tty, session, None)),
    };
    if !moved {
        bail!("it runs in '{session}', but this terminal could not be moved there");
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
// option of the tmux server named after the client's tty. It lasts as long as the server, so it can
// name a pane that is closed by now, or one that an earlier client on that tty left.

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
    } else if pane == here.pane_id {
        tmux::tell_client(client, "hive: you are where the link was");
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
    fn the_dashboards_list_names_the_machine() {
        let list = [
            json!({"id": "x", "host": "pc"}),
            json!({"id": ID, "host": "box"}),
        ];
        assert_eq!(host_of(&list, ID).as_deref(), Some("box"));
        assert_eq!(host_of(&[json!({"id": ID})], ID), None);
        assert_eq!(host_of(&[], ID), None);
    }

    #[test]
    fn the_start_of_an_id_names_one_conversation_or_fails() {
        let other = "38139292-0000-47ff-8169-51a81aae73fa";
        let known = [ID, other].into_iter().collect();
        for w in [ID, "38139292-4"] {
            assert_eq!(one_of(&known, w).unwrap(), ID);
        }
        for (w, why) in [
            ("38139292", "several"),
            ("ffff", "no conversation"),
            ("", "not a conversation id"),
            ("P proj#1", "not a conversation id"),
        ] {
            let said = one_of(&known, w).unwrap_err().to_string();
            assert!(said.contains(why), "{w}: {said}");
        }
    }

    #[test]
    fn the_way_back_is_kept_per_client() {
        assert_eq!(back_option("/dev/ttys054"), "@hive_back_dev_ttys054");
        assert_eq!(back_option("/dev/pts/3"), "@hive_back_dev_pts_3");
    }
}
