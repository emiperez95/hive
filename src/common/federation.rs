//! The remote view: other machines' conversations as rows on this one, and the requests
//! that have a machine act on its own conversations ([`proxy_post`], [`proxy_get`]).
//!
//! Each `[[remotes]]` entry with an `api` gets one poller thread. It asks that machine's
//! dashboard for `GET /api/registry` once a second, bounded at 300 ms to connect and 800 ms
//! to read, and stores the answer. **The gather never touches the network**: it merges
//! whatever the pollers last stored ([`merge_into`]). A machine that is slow or down costs
//! the 1 s tick nothing.
//!
//! The last good answer of each remote is also kept on disk (`cache/remote-<name>.json`).
//! A process that just started shows those rows at once, and a machine that stops answering
//! keeps its rows, marked unreachable, rather than losing them: where a conversation lives
//! does not depend on a process being up. The file goes when the remote is removed.
//!
//! Only the long-running loops merge (the TUI and the web data thread, through
//! `gather_conversations_federated`). A one-shot command that ACTS (`hive freeze`, `close`,
//! `stage`, `fork`) uses the plain gather and so cannot pick a remote row by accident;
//! [`host_of`] lets one say *why* an id is not here. The cycle keys read the dashboard's
//! merged list instead, and open a remote row rather than act on it. One that only lists
//! (`hive overview`) adds the saved rows with [`merge_snapshots`].
//!
//! The wire is the registry's own [`Conversation`], not the web views: those are
//! projections for a page (no parent, no placement). What arrives is data — see
//! `ConversationRegistry::merge_remote` for what is kept of it.

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use crate::common::config::{valid_remote_name, HiveConfig};
use crate::common::registry::{Conversation, ConversationRegistry};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const READ_TIMEOUT: Duration = Duration::from_millis(800);
const POLL_EVERY: Duration = Duration::from_secs(1);
/// How often the set of pollers is checked against `config.toml`, so `hive remote add` /
/// `remove` reach a server that is already running.
const RECONFIGURE_EVERY: Duration = Duration::from_secs(3);
/// A remote is marked unreachable on its second failed poll in a row: one slow answer is
/// not "down".
const FAILS_BEFORE_DOWN: u32 = 2;
/// The snapshot is rewritten when the answer changed, at most this often (a busy remote's
/// CPU figures change every second) …
const SNAPSHOT_MIN_GAP: Duration = Duration::from_secs(5);
/// … and at least this often while it answers, so the recorded time stays honest.
const SNAPSHOT_MAX_GAP: Duration = Duration::from_secs(60);
/// A snapshot older than this was not refreshed when it should have been (twice
/// [`SNAPSHOT_MAX_GAP`]): what it says is the last thing seen, not the present.
const SNAPSHOT_STALE: chrono::Duration = chrono::Duration::seconds(120);
/// A registry answer is a few KB per conversation. Anything past this is not one.
const MAX_BODY: u64 = 16 * 1024 * 1024;

/// What is known about one remote right now.
#[derive(Debug, Clone, Default)]
pub struct RemoteState {
    pub name: String,
    /// `None` until a poll has settled it; `Some(false)` = not answering.
    pub up: Option<bool>,
    /// Its rows as it sent them (not yet tagged with a host).
    pub conversations: Vec<Conversation>,
    /// When it last answered (RFC3339). `None` = never, as far as this machine knows.
    pub fetched_at: Option<String>,
}

/// `cache/remote-<name>.json`.
#[derive(Debug, Serialize, Deserialize)]
struct Snapshot {
    name: String,
    fetched_at: String,
    #[serde(default)]
    conversations: Vec<serde_json::Value>,
}

#[derive(Default)]
struct Shared {
    remotes: BTreeMap<String, RemoteState>,
    /// name → api of every poller that should be running.
    polling: HashMap<String, String>,
    closed_days: i64,
}

static SHARED: OnceLock<Mutex<Shared>> = OnceLock::new();
static STARTED: Once = Once::new();

fn shared() -> &'static Mutex<Shared> {
    SHARED.get_or_init(|| {
        Mutex::new(Shared {
            closed_days: 14,
            ..Default::default()
        })
    })
}

// ── The wire ────────────────────────────────────────────────────────────────

/// `http://host[:port]` → (host, port). Plain HTTP only, like the dashboard itself.
pub fn split_api(api: &str) -> Option<(String, u16)> {
    let rest = api
        .strip_prefix("http://")
        .unwrap_or(api)
        .trim_end_matches('/');
    if rest.contains('/') || rest.contains(char::is_whitespace) {
        return None;
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (rest, 80),
    };
    (!host.is_empty()).then(|| (host.to_string(), port))
}

/// One bounded `GET` (HTTP/1.0, so the body is never chunked and the server closes).
/// Anything but a 200 is an error: read as an empty list it would remove every row.
pub fn http_get(api: &str, path: &str) -> Result<String> {
    http_request(api, "GET", path, None)
}

/// An action takes longer than a poll (a resume creates a session there), and it is not
/// on the 1 s tick.
const ACTION_TIMEOUT: Duration = Duration::from_secs(8);

/// A read that must answer fast or not at all: a keypress waits on it (`Ctrl+g`).
pub fn http_get_quick(api: &str, path: &str) -> Result<String> {
    request(api, "GET", path, None, READ_TIMEOUT)
}

/// One bounded request to another machine's dashboard.
pub fn http_request(api: &str, method: &str, path: &str, body: Option<&str>) -> Result<String> {
    let poll = method == "GET" && path == "/api/registry";
    let wait = if poll { READ_TIMEOUT } else { ACTION_TIMEOUT };
    request(api, method, path, body, wait)
}

fn request(
    api: &str,
    method: &str,
    path: &str,
    body: Option<&str>,
    read_timeout: Duration,
) -> Result<String> {
    let (host, port) = split_api(api).ok_or_else(|| anyhow!("bad api url '{api}'"))?;
    // Every address the name resolves to, in order: a `.local` name often gives an IPv6
    // address first, and `hive web` listens on IPv4 unless told otherwise.
    let mut stream = None;
    let mut last = anyhow!("cannot resolve {host}");
    for addr in (host.as_str(), port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last = anyhow!("{host}: {e}"),
        }
    }
    let Some(mut stream) = stream else {
        return Err(last);
    };
    stream.set_read_timeout(Some(read_timeout))?;
    stream.set_write_timeout(Some(READ_TIMEOUT))?;
    let req = match body {
        Some(body) => format!(
            "{method} {path} HTTP/1.0\r\nHost: {host}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        ),
        None => format!("{method} {path} HTTP/1.0\r\nHost: {host}\r\n\r\n"),
    };
    stream.write_all(req.as_bytes())?;
    let mut buf = Vec::new();
    stream.take(MAX_BODY).read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed response from {host}"))?;
    let code = head.split_whitespace().nth(1).unwrap_or("");
    if code != "200" {
        // Its own reason, when it gave one (`{"error": "…"}`): "answered 400" alone tells
        // the person nothing.
        let reason = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string));
        match reason {
            Some(r) => bail!("{host} answered {code}: {r}"),
            None => bail!("{host} answered {code}"),
        }
    }
    Ok(body.to_string())
}

/// `host`'s dashboard, when it is a configured remote that has one.
pub fn api_of(host: &str) -> Result<String> {
    HiveConfig::load_quiet()
        .unwrap_or_default()
        .remote(host)
        .and_then(|r| r.api.clone())
        .ok_or_else(|| anyhow!("remote '{host}' has no dashboard address"))
}

/// Have `host` do something to one of ITS OWN conversations, through the same API its own
/// dashboard and phone page use: there is nothing new to implement on that side. The body
/// must already name things as that machine does (bare session name, its own pane id).
/// An `{"error": …}` answer is an error here too.
pub fn proxy_post(host: &str, path: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
    let text = http_request(&api_of(host)?, "POST", path, Some(&body.to_string()))?;
    let v: serde_json::Value = serde_json::from_str(&text)?;
    if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
        bail!("{host}: {e}");
    }
    Ok(v)
}

/// A read from `host`'s dashboard, returned as it came.
pub fn proxy_get(host: &str, path: &str) -> Result<String> {
    http_get(&api_of(host)?, path)
}

/// Percent-encode a query value (session names carry spaces, emoji and brackets).
pub fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Ask `host` once, now, and return its row for `id` — for a caller that just changed
/// something there and cannot wait for the next poll to see it.
pub fn fetch_one(host: &str, id: &str) -> Option<Conversation> {
    let rows = fetch_registry(&api_of(host).ok()?).ok()?;
    let mut reg = ConversationRegistry::default();
    // No bound on how long ago a closed row was active: the caller asks for this exact
    // id. (Divided so the day count cannot overflow where it is compared.)
    reg.merge_remote(host, rows, false, i64::MAX / 1_000_000, chrono::Utc::now());
    reg.conversations.remove(id)
}

/// A registry answer → its rows. The two machines may run different builds, so a row is
/// read on its own: one this build cannot read (a status it has no name for) is retried
/// without its status, then left out, and never costs the other rows. A body that is not a
/// list at all is an error.
pub fn parse_registry(body: &str) -> Result<Vec<Conversation>> {
    let rows: Vec<serde_json::Value> = serde_json::from_str(body)?;
    Ok(rows.into_iter().filter_map(parse_row).collect())
}

fn parse_row(mut row: serde_json::Value) -> Option<Conversation> {
    if let Ok(c) = serde_json::from_value::<Conversation>(row.clone()) {
        return Some(c);
    }
    row.as_object_mut()?.remove("status");
    serde_json::from_value(row).ok()
}

pub fn fetch_registry(api: &str) -> Result<Vec<Conversation>> {
    parse_registry(&http_get(api, "/api/registry")?)
}

// ── The snapshot on disk ────────────────────────────────────────────────────

fn snapshot_path(name: &str) -> Option<PathBuf> {
    // The name becomes a file name; a config edited by hand can hold anything.
    if !valid_remote_name(name) {
        return None;
    }
    crate::common::persistence::cache_dir().map(|c| c.join(format!("remote-{name}.json")))
}

fn save_snapshot(name: &str, fetched_at: &str, conversations: &[Conversation]) {
    let Some(path) = snapshot_path(name) else {
        return;
    };
    let snap = Snapshot {
        name: name.to_string(),
        fetched_at: fetched_at.to_string(),
        conversations: conversations
            .iter()
            .filter_map(|c| serde_json::to_value(c).ok())
            .collect(),
    };
    let Ok(text) = serde_json::to_string(&snap) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Two processes (the TUI and the web server) poll the same remote: each writes its own
    // temporary file, and the rename is atomic.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The last good answer on disk, if there is one this build can read. (Installs from
/// before the remote view may hold an unrelated `remote-*.json`: unreadable → nothing.)
fn load_snapshot(name: &str) -> Option<RemoteState> {
    let text = std::fs::read_to_string(snapshot_path(name)?).ok()?;
    let snap: Snapshot = serde_json::from_str(&text).ok()?;
    Some(RemoteState {
        name: name.to_string(),
        up: None,
        conversations: snap
            .conversations
            .into_iter()
            .filter_map(parse_row)
            .collect(),
        fetched_at: Some(snap.fetched_at),
    })
}

/// Drop a remote's snapshot (`hive remote remove`).
pub fn forget(name: &str) {
    if let Some(path) = snapshot_path(name) {
        let _ = std::fs::remove_file(path);
    }
}

// ── The pollers ─────────────────────────────────────────────────────────────

fn still_wanted(name: &str, api: &str) -> bool {
    shared()
        .lock()
        .map(|s| s.polling.get(name).is_some_and(|a| a == api))
        .unwrap_or(false)
}

fn poll_loop(name: String, api: String) {
    let mut fails = 0u32;
    let mut written: Option<(Instant, String)> = None;
    while still_wanted(&name, &api) {
        match fetch_registry(&api) {
            Ok(conversations) => {
                fails = 0;
                let fetched_at = chrono::Utc::now().to_rfc3339();
                let body = serde_json::to_string(&conversations).unwrap_or_default();
                let due = match &written {
                    None => true,
                    Some((at, last)) => {
                        at.elapsed() >= SNAPSHOT_MAX_GAP
                            || (*last != body && at.elapsed() >= SNAPSHOT_MIN_GAP)
                    }
                };
                if due && still_wanted(&name, &api) {
                    save_snapshot(&name, &fetched_at, &conversations);
                    written = Some((Instant::now(), body));
                }
                if let Ok(mut s) = shared().lock() {
                    if s.polling.get(&name) == Some(&api) {
                        s.remotes.insert(
                            name.clone(),
                            RemoteState {
                                name: name.clone(),
                                up: Some(true),
                                conversations,
                                fetched_at: Some(fetched_at),
                            },
                        );
                    }
                }
            }
            Err(_) => {
                fails += 1;
                if fails >= FAILS_BEFORE_DOWN {
                    // The rows stay: they are the last state that was seen.
                    if let Ok(mut s) = shared().lock() {
                        if let Some(r) = s.remotes.get_mut(&name) {
                            r.up = Some(false);
                        }
                    }
                }
            }
        }
        std::thread::sleep(POLL_EVERY);
    }
}

/// Bring the pollers in line with `config.toml`: start one for each remote that has an
/// `api`, and retire the ones whose remote was removed or re-pointed.
fn reconfigure() {
    // A config that cannot be read right now (saved half-written) changes nothing: read
    // as "no remotes" it would drop every row and every snapshot.
    let Some(cfg) = HiveConfig::load_quiet() else {
        return;
    };
    let wanted: HashMap<String, String> = cfg
        .remotes
        .iter()
        .filter(|r| valid_remote_name(&r.name))
        .filter_map(|r| Some((r.name.clone(), r.api.clone()?)))
        .collect();
    let mut start = Vec::new();
    if let Ok(mut s) = shared().lock() {
        s.closed_days = i64::from(cfg.web.export_closed_days);
        let gone: Vec<String> = s
            .polling
            .iter()
            .filter(|(name, api)| wanted.get(*name) != Some(*api))
            .map(|(name, _)| name.clone())
            .collect();
        for name in gone {
            s.polling.remove(&name);
            s.remotes.remove(&name);
            // `hive remote remove` deletes the snapshot too; a poller of this process may
            // have written it again since.
            if !wanted.contains_key(&name) {
                forget(&name);
            }
        }
        for (name, api) in wanted {
            if s.polling.contains_key(&name) {
                continue;
            }
            // Until the first answer, show what was last seen of it.
            let state = load_snapshot(&name).unwrap_or_else(|| RemoteState {
                name: name.clone(),
                ..Default::default()
            });
            s.remotes.insert(name.clone(), state);
            s.polling.insert(name.clone(), api.clone());
            start.push((name, api));
        }
    }
    for (name, api) in start {
        std::thread::spawn(move || poll_loop(name, api));
    }
}

fn start() {
    STARTED.call_once(|| {
        // Once here, so the first gather already has the snapshots; then on a timer.
        reconfigure();
        std::thread::spawn(|| loop {
            std::thread::sleep(RECONFIGURE_EVERY);
            reconfigure();
        });
    });
}

/// Fold every remote's last known rows into `reg`. Starts the pollers on first use; after
/// that it only reads what they stored. Call it last in a gather, so nothing local (parent
/// settling, bounding, the resource sample, the recovery frame's source) ever runs over a
/// row that is not on this machine.
pub fn merge_into(reg: &mut ConversationRegistry) {
    start();
    let Ok(s) = shared().lock() else { return };
    let now = chrono::Utc::now();
    for r in s.remotes.values() {
        reg.merge_remote(
            &r.name,
            r.conversations.clone(),
            r.up == Some(false),
            s.closed_days,
            now,
        );
    }
}

/// [`merge_into`] for a one-shot command that only LISTS: the rows of the snapshots on
/// disk, with no poller and no network. Returns each polled remote with when its snapshot
/// was taken (`None`: there is none to read), or `None` when the config can't be read. A
/// snapshot that is not [`fresh`] marks its rows unreachable: either that machine is
/// silent, or nothing here has been polling it.
pub fn merge_snapshots(
    reg: &mut ConversationRegistry,
    closed_days: i64,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<Vec<(String, Option<String>)>> {
    let mut seen = Vec::new();
    for r in HiveConfig::load_quiet()?.remotes {
        // Without an `api` it lists nothing, by choice.
        if r.api.is_none() {
            continue;
        }
        let at = load_snapshot(&r.name).map(|state| {
            let at = state.fetched_at.unwrap_or_default();
            let down = !fresh(&at, now);
            reg.merge_remote(&r.name, state.conversations, down, closed_days, now);
            at
        });
        seen.push((r.name, at));
    }
    Some(seen)
}

/// Is a snapshot taken at `at` still the present?
fn fresh(at: &str, now: chrono::DateTime<chrono::Utc>) -> bool {
    chrono::DateTime::parse_from_rfc3339(at)
        .is_ok_and(|t| now - t.with_timezone(&chrono::Utc) < SNAPSHOT_STALE)
}

/// The remotes that are not answering, with when each last did: the title bar's
/// `@name ✗`. Only meaningful in a process that merges (it does not start the pollers).
pub fn down_remotes() -> Vec<(String, Option<String>)> {
    shared()
        .lock()
        .map(|s| {
            s.remotes
                .values()
                .filter(|r| r.up == Some(false))
                .map(|r| (r.name.clone(), r.fetched_at.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// What is running on the machines that ARE answering: their names, and each running
/// conversation's window as the lists name it (`"<session> @<host>"`, window index).
/// A machine that is silent, or not polled yet, is in neither: nothing is known of it now.
pub fn answering_windows() -> (
    std::collections::HashSet<String>,
    std::collections::HashSet<(String, String)>,
) {
    let mut hosts = std::collections::HashSet::new();
    let mut windows = std::collections::HashSet::new();
    if let Ok(s) = shared().lock() {
        for r in s.remotes.values().filter(|r| r.up == Some(true)) {
            hosts.insert(r.name.clone());
            for c in &r.conversations {
                if let Some(p) = c.placement.as_ref().filter(|_| c.host.is_none()) {
                    windows.insert((
                        crate::common::registry::remote_session_name(&p.session_name, &r.name),
                        p.window_index.clone(),
                    ));
                }
            }
        }
    }
    (hosts, windows)
}

/// `"3m"`, `"2h"`, `"5d"` since an RFC3339 time; empty when it cannot be read.
pub fn age_of(rfc3339: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(rfc3339) else {
        return String::new();
    };
    let secs = (now - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

/// `" @pc ✗ 5m"` for every silent remote, for a title bar; empty when all answer.
pub fn down_label() -> String {
    let now = chrono::Utc::now();
    down_remotes()
        .into_iter()
        .map(|(name, seen)| {
            let age = seen.map(|t| age_of(&t, now)).unwrap_or_default();
            if age.is_empty() {
                format!(" @{name} ✗")
            } else {
                format!(" @{name} ✗ {age}")
            }
        })
        .collect()
}

/// For a one-shot command that was handed an id it cannot find here: the remote that
/// reported it, from the snapshots on disk. No network. `id` may be a prefix; an ambiguous
/// one names nobody.
pub fn host_of(id: &str) -> Option<(String, String)> {
    reported(id).map(|(c, host)| (c.id.as_str().to_string(), host))
}

/// [`host_of`], with the row as that machine sent it.
pub fn reported(id: &str) -> Option<(Conversation, String)> {
    if id.len() < 4 {
        return None;
    }
    let mut found: Vec<(Conversation, String)> = Vec::new();
    for r in HiveConfig::load_quiet().unwrap_or_default().remotes {
        let Some(state) = load_snapshot(&r.name) else {
            continue;
        };
        for c in state.conversations {
            if c.host.is_none() && c.id.as_str().starts_with(id) {
                found.push((c, r.name.clone()));
            }
        }
    }
    (found.len() == 1).then(|| found.remove(0))
}

/// `"abc12345 runs on pc, not here"` when a snapshot knows `id`, for the error of a
/// one-shot command that looked for it locally.
pub fn elsewhere_note(id: &str) -> Option<String> {
    let (full, host) = host_of(id)?;
    let short: String = full.chars().take(8).collect();
    Some(format!("{short} runs on {host}, not here"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn a_snapshot_is_the_present_for_two_minutes() {
        let now = chrono::Utc::now();
        let at = |secs| (now - chrono::Duration::seconds(secs)).to_rfc3339();
        assert!(fresh(&at(119), now));
        assert!(!fresh(&at(121), now));
        assert!(!fresh("", now), "unreadable is not fresh");
    }

    #[test]
    fn api_urls_split_into_host_and_port() {
        assert_eq!(
            split_api("http://mini.local:8375"),
            Some(("mini.local".into(), 8375))
        );
        assert_eq!(
            split_api("http://mini.local/"),
            Some(("mini.local".into(), 80))
        );
        assert_eq!(split_api("10.0.0.2:9"), Some(("10.0.0.2".into(), 9)));
        assert_eq!(split_api("http://:80"), None);
        assert_eq!(split_api("http://host:8375/api"), None, "a base url only");
        assert_eq!(split_api("http://host:port"), None);
    }

    /// Serve one canned response on an ephemeral port.
    fn serve_once(response: &'static str) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = l.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(response.as_bytes());
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    #[test]
    fn fetch_parses_a_peers_registry() {
        let api = serve_once("HTTP/1.0 200 OK\r\n\r\n[]");
        assert!(fetch_registry(&api).unwrap().is_empty());
    }

    #[test]
    fn a_non_200_is_an_error_not_an_empty_registry() {
        let api = serve_once("HTTP/1.0 500 Oops\r\n\r\n[]");
        assert!(fetch_registry(&api).is_err());
        // An older build with no such endpoint answers 404.
        let api = serve_once("HTTP/1.0 404 Not Found\r\n\r\nNot found");
        assert!(fetch_registry(&api).is_err());
    }

    #[test]
    fn an_answer_that_is_not_a_list_is_an_error() {
        assert!(parse_registry(r#"{"error":"nope"}"#).is_err());
        assert!(parse_registry("<html>").is_err());
    }

    #[test]
    fn an_unreachable_remote_fails_fast() {
        // Nothing listens on port 1; the bound is the connect timeout, not the OS default.
        let t = Instant::now();
        assert!(fetch_registry("http://127.0.0.1:1").is_err());
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    /// A row as the earlier build (`hive-boxes`) sends it: runtime fields on the wire, and
    /// fields this build has no use for (`location`, `home_unreachable`).
    const OLD_BUILD_ROW: &str = r#"{
        "id": "0b6f3c1e-1111-4222-8333-444455556666", "cwd": "/Users/me/argus",
        "lifecycle": "Live",
        "status": {"status": "Waiting", "needs_attention": false},
        "last_activity": "2026-11-20T10:00:00Z",
        "placement": {"session_name": "🛰 Argus", "window_index": "2",
                      "window_name": "build", "pane_id": "%7"},
        "parent": "argus", "note": "", "pinned": false, "archived": false,
        "cpu": 1.5, "mem_kb": 2048, "ports": [3000], "pids": [501, 502],
        "status_since_ms": 1795000000000,
        "location": "elsewhere", "home_unreachable": false, "some_future_field": {"a": 1}
    }"#;

    #[test]
    fn a_row_from_another_build_is_read_and_unknown_fields_are_ignored() {
        let rows = parse_registry(&format!("[{OLD_BUILD_ROW}]")).unwrap();
        assert_eq!(rows.len(), 1);
        let c = &rows[0];
        assert_eq!(c.ports, vec![3000]);
        assert_eq!(c.mem_kb, 2048);
        assert_eq!(c.placement.as_ref().unwrap().window_index, "2");
        assert!(c.host.is_none());
    }

    #[test]
    fn a_row_with_an_unknown_status_keeps_its_place_and_costs_no_other_row() {
        let odd = OLD_BUILD_ROW.replace(
            r#"{"status": "Waiting", "needs_attention": false}"#,
            r#"{"status": {"SomethingNew": {"x": 1}}, "needs_attention": true}"#,
        );
        let junk = r#"{"no_id": true}"#;
        let rows = parse_registry(&format!("[{odd}, {junk}, {OLD_BUILD_ROW}, 7, \"x\"]")).unwrap();
        assert_eq!(rows.len(), 2, "the two readable rows");
        assert!(rows[0].status.is_none(), "listed, without the status");
        assert!(rows[1].status.is_some());
    }

    #[test]
    fn fields_missing_from_an_older_export_default() {
        let rows = parse_registry(r#"[{"id":"abc","cwd":"/p","lifecycle":"Closed"}]"#).unwrap();
        assert_eq!(rows[0].cpu, 0.0);
        assert!(rows[0].pids.is_empty() && rows[0].status_since_ms.is_none());
    }

    #[test]
    fn what_is_sent_is_what_is_read_back() {
        let sent = parse_registry(&format!("[{OLD_BUILD_ROW}]")).unwrap();
        let back = parse_registry(&serde_json::to_string(&sent).unwrap()).unwrap();
        assert_eq!(sent, back);
    }

    #[test]
    fn ages_read_short() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-28T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(age_of("2026-11-28T11:59:30Z", now), "30s");
        assert_eq!(age_of("2026-11-28T11:55:00Z", now), "5m");
        assert_eq!(age_of("2026-11-28T09:00:00Z", now), "3h");
        assert_eq!(age_of("2026-11-25T12:00:00Z", now), "3d");
        assert_eq!(age_of("garbage", now), "");
    }
}
