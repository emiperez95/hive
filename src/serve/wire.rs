//! What an answer costs on the wire. The phone page polls all day, often over mobile data,
//! so an answer goes out in full only when the client doesn't have it yet:
//!
//! - **Nothing changed → `304`, no body.** Every answer has an `ETag`; the page sends back the
//!   one it holds. For the lists the tag covers what a person reads, not the figures that move
//!   every second ([`sessions_tag`]). For those the page asks for the full list from time to
//!   time: `/api/active` every 15 s, the others every 60 s.
//! - **A chat grew → only its new messages.** The answer names checkpoints, "the first `n`
//!   messages hash to `h`" ([`Parts::checkpoints`]), and the page sends them back. Where one
//!   still holds here, the messages before it are left out. Nothing is remembered per client,
//!   and a transcript that is another one, or was changed further back, fails the hash and
//!   goes out whole.
//! - **The rest is compressed**, once per body, not once per request ([`gzipped`]).
//!
//! All of it is asked for in request headers. An older page, the sidebar and another machine's
//! hive don't send the tags or checkpoints and get the full answer (a browser's compressed).

use crate::common::jsonl;
use crate::ipc::messages::SessionStatus;
use crate::serve::web_types::{BoardCard, ConversationMessage, ConversationView, SessionView};
use serde::Serialize;
use std::collections::hash_map::DefaultHasher;
use std::collections::VecDeque;
use std::hash::Hasher;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;
use tiny_http::{Header, Method, Request, Response};

/// Checkpoints of the messages a chat client holds; it repeats what it was last sent.
const HAVE: &str = "X-Hive-Have";
/// The body starts at this message; the client keeps the ones before it.
const FROM: &str = "X-Hive-From";
/// The phone page that this server has now ([`content_id`]), on the list that the page polls.
const PAGE: &str = "X-Hive-Page";

/// Below this, compression saves less than a packet.
const GZIP_MIN: usize = 1024;
/// How many compressed bodies are kept: the pages, the slow lists and a few chats.
const GZIP_KEPT: usize = 16;
/// How many transcripts are kept as read.
const CHATS_KEPT: usize = 4;
/// How far before the end the checkpoints are. The last message can still change (a publish's
/// link is written into its card), an earlier one rarely does.
const STEPS_BACK: [usize; 3] = [1, 16, 256];

const JSON: &str = "application/json";

/// What the client said it can take.
#[derive(Default)]
struct Asked {
    etags: String,
    have: String,
    gzip: bool,
}

impl Asked {
    fn of(request: &Request) -> Self {
        let header = |name: &'static str| {
            request
                .headers()
                .iter()
                .find(|h| h.field.equiv(name))
                .map(|h| h.value.as_str().to_string())
                .unwrap_or_default()
        };
        Asked {
            // An action has been done by the time it is answered: "you have that" would hide it.
            etags: match request.method() {
                Method::Get | Method::Head => header("If-None-Match"),
                _ => String::new(),
            },
            have: header(HAVE),
            gzip: takes_gzip(&header("Accept-Encoding")),
        }
    }

    fn holds(&self, tag: &str) -> bool {
        let bare = |t: &str| t.trim().trim_start_matches("W/").to_string();
        self.etags.split(',').any(|t| bare(t) == bare(tag))
    }
}

fn takes_gzip(accept: &str) -> bool {
    accept.split(',').any(|part| {
        let mut words = part.split(';').map(str::trim);
        words.next().is_some_and(|w| w.eq_ignore_ascii_case("gzip"))
            && !words.any(|q| {
                q.strip_prefix("q=")
                    .and_then(|v| v.parse::<f32>().ok())
                    .is_some_and(|v| v == 0.0)
            })
    })
}

/// An answer before it is written.
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

/// `body` is only built when the client doesn't hold `tag`.
fn reply(
    asked: &Asked,
    mime: &str,
    cache: &str,
    tag: String,
    body: impl FnOnce() -> String,
) -> Reply {
    let held = asked.holds(&tag);
    // A weak tag is a list with figures that move: its next body is another one.
    let comes_again = !tag.starts_with("W/");
    let mut headers = vec![
        ("ETag", tag),
        ("Cache-Control", cache.to_string()),
        ("Vary", "Accept-Encoding".to_string()),
    ];
    if held {
        return Reply {
            status: 304,
            headers,
            body: Vec::new(),
        };
    }
    headers.push(("Content-Type", mime.to_string()));
    let body = body();
    if asked.gzip && body.len() >= GZIP_MIN {
        if let Some(small) = gzipped(body.as_bytes(), comes_again) {
            headers.push(("Content-Encoding", "gzip".to_string()));
            return Reply {
                status: 200,
                headers,
                body: small.to_vec(),
            };
        }
    }
    Reply {
        status: 200,
        headers,
        body: body.into_bytes(),
    }
}

fn write(request: Request, reply: Reply) {
    let mut response = Response::from_data(reply.body).with_status_code(reply.status);
    for (name, value) in reply.headers {
        if let Ok(h) = Header::from_bytes(name, value) {
            response.add_header(h);
        }
    }
    let _ = request.respond(response);
}

/// A JSON answer, tagged by its content.
pub fn json(request: Request, body: String) {
    let tag = exact_tag(&body);
    json_as(request, tag, || body);
}

/// A JSON answer whose tag the caller computed. `no-store`: the page keeps its own copy and
/// sends the tag itself, so no browser cache (nor the iPhone app's) ever answers for hive.
pub fn json_as(request: Request, tag: String, body: impl FnOnce() -> String) {
    let r = reply(&Asked::of(&request), JSON, "no-store", tag, body);
    write(request, r);
}

/// [`json_as`], which also says what phone page this server has (`page`, its [`content_id`]): an
/// open page that is another one then loads itself anew. A header, so that an answer with nothing
/// new (`304`) says it too.
pub fn json_beside_page(
    request: Request,
    tag: String,
    page: String,
    body: impl FnOnce() -> String,
) {
    let mut r = reply(&Asked::of(&request), JSON, "no-store", tag, body);
    r.headers.push((PAGE, page));
    write(request, r);
}

/// A page, its styles or its script. `no-cache`: the browser may keep it, but asks each time
/// whether it is still the one, so a new build is never masked by an old copy.
///
/// Never shown inside another page: a site could lay hive's buttons under its own, and what is
/// pressed there comes from hive's page (`serve/guard.rs` can't tell).
pub fn page(request: Request, mime: &str, body: String) {
    let tag = exact_tag(&body);
    let mut r = reply(&Asked::of(&request), mime, "no-cache", tag, || body);
    r.headers.push(("X-Frame-Options", "DENY".to_string()));
    write(request, r);
}

/// The answer to a request [`crate::serve::guard`] refuses. The reason is under `error`,
/// where another machine's hive looks for it.
///
/// On its own thread, and only once the body has been read: tiny_http reads what is left of one
/// when the request is dropped, with no time limit. A page that sent 100 MB and was left hung
/// the request loop for good.
pub fn refused(mut request: Request, why: &'static str) {
    std::thread::spawn(move || {
        if request.body_length().is_some() {
            let _ = std::io::copy(request.as_reader(), &mut std::io::sink());
        }
        write_refusal(request, why);
    });
}

fn write_refusal(request: Request, why: &str) {
    let r = Reply {
        status: 403,
        headers: vec![("Content-Type", JSON.to_string())],
        body: serde_json::json!({ "error": why }).to_string().into_bytes(),
    };
    write(request, r);
}

// ── Tags ────────────────────────────────────────────────────────────────────

fn sum(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    h.write(bytes);
    h.finish()
}

/// Tells one text from another, and says nothing of this machine or build: `/api/active` gives the
/// phone page's to anyone who asks.
pub fn content_id(text: &str) -> String {
    format!("{:016x}", sum(text.as_bytes()))
}

fn exact_tag(body: &str) -> String {
    format!("\"{:x}-{:016x}\"", body.len(), sum(body.as_bytes()))
}

/// Weak: two bodies with this tag say the same to a person, not byte for byte.
fn weak_tag(view: &impl Serialize) -> String {
    let text = serde_json::to_string(view).unwrap_or_default();
    format!("W/{}", exact_tag(&text))
}

/// A busy row is stamped by every tool call. The lists show how long it has been busy
/// instead, so its last use and its cache may be as old as the last full list.
fn busy(status: Option<&SessionStatus>) -> bool {
    status.is_some_and(|s| *s != SessionStatus::Waiting)
}

/// `/api/active` without what moves by itself: CPU, memory, the seconds a state has been held
/// (the page counts those on) and a busy window's last tool call.
pub fn sessions_tag(sessions: &[SessionView]) -> String {
    let still: Vec<SessionView> = sessions
        .iter()
        .map(|s| {
            let mut s = s.clone();
            s.cpu = 0.0;
            s.mem_kb = 0;
            // The windows carry it; no list shows the session's own.
            s.last_activity = None;
            for w in &mut s.windows {
                w.cpu = 0.0;
                w.mem_kb = 0;
                // Known or not is a difference; how many is not.
                w.state_secs = w.state_secs.map(|_| 0);
                if busy(w.status.as_ref()) {
                    w.last_activity = None;
                    w.cache = None;
                }
            }
            s
        })
        .collect();
    weak_tag(&still)
}

/// The same for `/api/board`.
pub fn board_tag(cards: &[BoardCard]) -> String {
    let still: Vec<BoardCard> = cards
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.state_secs = c.state_secs.map(|_| 0);
            if busy(c.status.as_ref()) {
                c.last_activity = None;
                c.cache = None;
            }
            c
        })
        .collect();
    weak_tag(&still)
}

/// The same for `/api/conversations`.
pub fn conversations_tag(convs: &[ConversationView]) -> String {
    let still: Vec<ConversationView> = convs
        .iter()
        .map(|c| {
            let mut c = c.clone();
            c.cpu = 0.0;
            c.mem_kb = 0;
            if busy(c.status.as_ref()) {
                c.last_activity = None;
                c.cache = None;
            }
            c
        })
        .collect();
    weak_tag(&still)
}

// ── Compression ─────────────────────────────────────────────────────────────

type Kept = ((usize, u64), Arc<Vec<u8>>);

/// `body` compressed. With `keep` it is kept for the next one who asks: a page or a chat costs
/// one compression per change, however many ask.
fn gzipped(body: &[u8], keep: bool) -> Option<Arc<Vec<u8>>> {
    static KEPT: Mutex<VecDeque<Kept>> = Mutex::new(VecDeque::new());
    let key = (body.len(), sum(body));
    if let Ok(kept) = KEPT.lock() {
        if let Some((_, small)) = kept.iter().find(|(k, _)| *k == key) {
            return Some(Arc::clone(small));
        }
    }
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(body).ok()?;
    let small = Arc::new(z.finish().ok()?);
    if let Some(mut kept) = KEPT.lock().ok().filter(|_| keep) {
        kept.push_front((key, Arc::clone(&small)));
        kept.truncate(GZIP_KEPT);
    }
    Some(small)
}

// ── Chats ───────────────────────────────────────────────────────────────────

/// A chat's messages, each as its JSON, with a running hash: `sums[n]` covers the first `n`.
pub struct Parts {
    messages: Vec<String>,
    sums: Vec<u64>,
}

impl Parts {
    fn new(messages: Vec<String>) -> Self {
        let mut h = DefaultHasher::new();
        let mut sums = Vec::with_capacity(messages.len() + 1);
        sums.push(h.finish());
        for m in &messages {
            h.write_usize(m.len());
            h.write(m.as_bytes());
            sums.push(h.finish());
        }
        Parts { messages, sums }
    }

    /// From an answer of another machine's `/api/messages`. `None` when it is not a list.
    pub fn from_list(json: &str) -> Option<Self> {
        let rows: Vec<Box<serde_json::value::RawValue>> = serde_json::from_str(json).ok()?;
        Some(Self::new(
            rows.into_iter().map(|r| r.get().to_string()).collect(),
        ))
    }

    /// `"<n>.<hash of the first n messages>"`, longest first.
    fn checkpoints(&self) -> String {
        STEPS_BACK
            .iter()
            .filter_map(|back| self.messages.len().checked_sub(*back))
            .filter(|n| *n > 0)
            .map(|n| format!("{n}.{:016x}", self.sums[n]))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// How many of the first messages a client with these checkpoints holds unchanged.
    fn held(&self, have: &str) -> usize {
        have.split(',')
            .filter_map(|c| {
                let (n, hash) = c.trim().split_once('.')?;
                let n: usize = n.parse().ok()?;
                let hash = u64::from_str_radix(hash, 16).ok()?;
                (self.sums.get(n) == Some(&hash)).then_some(n)
            })
            .max()
            .unwrap_or(0)
    }
}

/// `extra` are the cards of what is still running: drawn after the last message, and never
/// part of a checkpoint.
fn chat_reply(asked: &Asked, parts: &Parts, extra: &[String]) -> Reply {
    let mut h = DefaultHasher::new();
    h.write_u64(parts.sums[parts.messages.len()]);
    for e in extra {
        h.write_usize(e.len());
        h.write(e.as_bytes());
    }
    let count = parts.messages.len() + extra.len();
    let tag = format!("\"{count:x}-{:016x}\"", h.finish());
    let from = parts.held(&asked.have);
    let mut r = reply(asked, JSON, "no-store", tag, || {
        let rest: Vec<&str> = parts.messages[from..]
            .iter()
            .chain(extra)
            .map(String::as_str)
            .collect();
        format!("[{}]", rest.join(","))
    });
    r.headers.push((HAVE, parts.checkpoints()));
    if from > 0 && r.status == 200 {
        r.headers.push((FROM, from.to_string()));
    }
    r
}

/// Answer `/api/messages` with what the client is missing.
pub fn chat(request: Request, parts: &Parts, extra: &[String]) {
    let r = chat_reply(&Asked::of(&request), parts, extra);
    write(request, r);
}

/// Answer `/api/messages` for a conversation on this machine. Call it on its own thread (a
/// long transcript that changed takes a while to read), and only for a session that is live:
/// the launch of a killed Claude never gets its notification and would read "running" forever.
pub fn local_chat(request: Request, cwd: &str, session_id: Option<&str>) {
    let parts = match jsonl::resolve_jsonl_path(cwd, session_id).map(|p| transcript_parts(&p)) {
        Some(Ok(parts)) => parts,
        // Not an empty chat: the page keeps what it shows when the answer is no list.
        Some(Err(e)) => {
            let error = format!("cannot read the transcript: {e}");
            return json(request, serde_json::json!({ "error": error }).to_string());
        }
        None => Arc::new(Parts::new(Vec::new())),
    };
    // In-flight launches have no transcript entry, so they ride along as synthetic trailing
    // entries: the live cards at the end of the chat. Read every time, since a workflow's
    // progress is in another file than the transcript.
    let running: Vec<String> = jsonl::get_running_tasks_for(cwd, session_id)
        .into_iter()
        .map(ConversationMessage::running_card)
        .filter_map(|m| serde_json::to_string(&m).ok())
        .collect();
    chat(request, &parts, &running);
}

struct ReadChat {
    path: PathBuf,
    stamp: (u64, SystemTime),
    parts: Arc<Parts>,
}

/// The messages of one transcript, read again only when the file changed. The lock is held
/// while it is read, so clients that ask for the same chat at once read it once. Another chat
/// waits meanwhile, as all of them did when this ran on the request loop. A failed read is
/// never kept: the next poll tries again.
fn transcript_parts(path: &Path) -> std::io::Result<Arc<Parts>> {
    static CHATS: Mutex<VecDeque<ReadChat>> = Mutex::new(VecDeque::new());
    let mut chats = CHATS.lock().unwrap_or_else(|e| e.into_inner());
    // Taken before the read: a line written meanwhile leaves an old stamp on new content,
    // which costs one more read, never a missed line.
    let meta = std::fs::metadata(path)?;
    let stamp = (meta.len(), meta.modified()?);
    if let Some(i) = chats.iter().position(|c| c.path == path) {
        if let Some(c) = chats.remove(i).filter(|c| c.stamp == stamp) {
            let parts = Arc::clone(&c.parts);
            chats.push_front(c);
            return Ok(parts);
        }
    }
    let messages = jsonl::read_conversation_messages(path)?;
    let parts = Arc::new(Parts::new(
        messages
            .into_iter()
            .map(ConversationMessage::from)
            .filter_map(|m| serde_json::to_string(&m).ok())
            .collect(),
    ));
    chats.push_front(ReadChat {
        path: path.to_path_buf(),
        stamp,
        parts: Arc::clone(&parts),
    });
    chats.truncate(CHATS_KEPT);
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn asked(etags: &str, have: &str, gzip: bool) -> Asked {
        Asked {
            etags: etags.to_string(),
            have: have.to_string(),
            gzip,
        }
    }

    fn header<'a>(r: &'a Reply, name: &str) -> Option<&'a str> {
        let mut all = r.headers.iter().filter(|(n, _)| *n == name);
        let found = all.next().map(|(_, v)| v.as_str());
        assert!(all.next().is_none(), "{name} is sent twice");
        found
    }

    fn text(r: &Reply) -> &str {
        std::str::from_utf8(&r.body).unwrap()
    }

    fn parts(messages: &[&str]) -> Parts {
        Parts::new(messages.iter().map(|m| format!("\"{m}\"")).collect())
    }

    #[test]
    fn an_answer_the_client_holds_is_not_built_again() {
        let first = reply(
            &asked("", "", false),
            JSON,
            "no-store",
            "\"a\"".into(),
            || "[1]".into(),
        );
        assert_eq!((first.status, text(&first)), (200, "[1]"));
        let tag = header(&first, "ETag").unwrap().to_string();
        // A proxy may weaken the tag, and a client may name several.
        for held in [tag.clone(), format!("W/{tag}"), format!("\"x\", {tag}")] {
            let again = reply(
                &asked(&held, "", true),
                JSON,
                "no-store",
                tag.clone(),
                || panic!("built for a client that has it"),
            );
            assert_eq!((again.status, again.body.len()), (304, 0));
            assert_eq!(header(&again, "ETag"), Some(tag.as_str()));
        }
        let other = reply(&asked("\"b\"", "", false), JSON, "no-store", tag, || {
            "[2]".into()
        });
        assert_eq!(other.status, 200);
    }

    #[test]
    fn a_large_answer_is_compressed_for_who_takes_it() {
        let body = "a long list ".repeat(500);
        let send = |gzip| {
            reply(
                &asked("", "", gzip),
                JSON,
                "no-store",
                exact_tag(&body),
                || body.clone(),
            )
        };
        let plain = send(false);
        assert_eq!(header(&plain, "Content-Encoding"), None);
        assert_eq!(text(&plain), body);
        let small = send(true);
        assert_eq!(header(&small, "Content-Encoding"), Some("gzip"));
        assert!(small.body.len() < body.len() / 10);
        let mut back = String::new();
        flate2::read::GzDecoder::new(&small.body[..])
            .read_to_string(&mut back)
            .unwrap();
        assert_eq!(back, body);
        let short = reply(
            &asked("", "", true),
            JSON,
            "no-store",
            "\"s\"".into(),
            || "[]".into(),
        );
        assert_eq!(header(&short, "Content-Encoding"), None);
    }

    #[test]
    fn the_same_body_is_compressed_once() {
        let body = "once ".repeat(1000);
        let first = gzipped(body.as_bytes(), true).unwrap();
        assert!(Arc::ptr_eq(
            &first,
            &gzipped(body.as_bytes(), true).unwrap()
        ));
        // One that never comes again takes no place from those that do.
        let body = "moving ".repeat(1000);
        let first = gzipped(body.as_bytes(), false).unwrap();
        assert!(!Arc::ptr_eq(
            &first,
            &gzipped(body.as_bytes(), false).unwrap()
        ));
    }

    #[test]
    fn accept_encoding_is_read_as_sent() {
        for yes in ["gzip", "gzip, deflate", "br;q=1.0, GZIP;q=0.8"] {
            assert!(takes_gzip(yes), "{yes}");
        }
        for no in ["", "identity", "gzip;q=0", "gzip; q=0.0, br", "xgzip"] {
            assert!(!takes_gzip(no), "{no}");
        }
    }

    #[test]
    fn a_chat_that_grew_sends_only_what_is_new() {
        let old = chat_reply(&asked("", "", false), &parts(&["a", "b", "c"]), &[]);
        assert_eq!(text(&old), r#"["a","b","c"]"#);
        assert_eq!(header(&old, FROM), None);
        let have = header(&old, HAVE).unwrap().to_string();
        let tag = header(&old, "ETag").unwrap().to_string();
        // The last message held goes again: it is the one that can still change.
        let new = chat_reply(
            &asked(&tag, &have, false),
            &parts(&["a", "b", "c", "d"]),
            &[],
        );
        assert_eq!((new.status, text(&new)), (200, r#"["c","d"]"#));
        assert_eq!(header(&new, FROM), Some("2"));
        let same = chat_reply(&asked(&tag, &have, false), &parts(&["a", "b", "c"]), &[]);
        assert_eq!((same.status, same.body.len()), (304, 0));
    }

    #[test]
    fn a_running_card_is_a_change_but_no_message() {
        let p = parts(&["a", "b"]);
        let none = chat_reply(&asked("", "", false), &p, &[]);
        let one = chat_reply(&asked("", "", false), &p, &["1".into()]);
        assert_eq!(text(&one), r#"["a","b",1]"#);
        assert_eq!(header(&one, HAVE), header(&none, HAVE));
        let tag = header(&one, "ETag").unwrap();
        assert_ne!(Some(tag), header(&none, "ETag"));
        let have = header(&one, HAVE).unwrap();
        // Its progress moved, then it ended.
        let moved = chat_reply(&asked(tag, have, false), &p, &["2".into()]);
        assert_eq!((moved.status, text(&moved)), (200, r#"["b",2]"#));
        let ended = chat_reply(&asked(tag, have, false), &p, &[]);
        assert_eq!((ended.status, text(&ended)), (200, r#"["b"]"#));
    }

    #[test]
    fn another_or_a_shorter_transcript_is_sent_whole() {
        let have = parts(&["a", "b", "c"]).checkpoints();
        for other in [&["x", "b", "c", "d"][..], &["a"], &[]] {
            let r = chat_reply(&asked("\"old\"", &have, false), &parts(other), &[]);
            assert_eq!(header(&r, FROM), None, "{other:?}");
            let list: Vec<String> = serde_json::from_slice(&r.body).unwrap();
            assert_eq!(list, other);
        }
        // Two messages are not one with the same letters.
        assert_ne!(parts(&["a", "b"]).sums[2], parts(&["ab"]).sums[1]);
        for junk in ["", "2", "2.zz", "9.0", "-1.0", "0.0,", "2.0000000000000000"] {
            assert_eq!(parts(&["a", "b", "c"]).held(junk), 0, "{junk}");
        }
    }

    #[test]
    fn a_change_some_messages_back_costs_those_messages() {
        let mut list: Vec<String> = (0..300).map(|i| i.to_string()).collect();
        let have = Parts::new(list.clone()).checkpoints();
        assert_eq!(have.split(',').count(), STEPS_BACK.len());
        // A publish's link is written into the card of its call.
        list[290] = "\"with its link\"".to_string();
        assert_eq!(Parts::new(list.clone()).held(&have), 284);
        list[100] = "\"older\"".to_string();
        assert_eq!(Parts::new(list).held(&have), 44);
    }

    #[test]
    fn another_machines_chat_is_split_as_it_came() {
        let body = r#"[{"role":"user","text":"é \" ]"}, {"z":1,"a":[2]}]"#;
        let p = Parts::from_list(body).unwrap();
        assert_eq!(p.messages[1], r#"{"z":1,"a":[2]}"#);
        let r = chat_reply(&asked("", "", false), &p, &[]);
        let sent: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(
            sent,
            serde_json::from_str::<serde_json::Value>(body).unwrap()
        );
        assert!(Parts::from_list(r#"{"error":"down"}"#).is_none());
    }

    #[test]
    fn a_transcript_is_read_again_when_it_grew() {
        let dir = std::env::temp_dir().join(format!("hive-wire-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let line = |t: &str| {
            format!("{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"{t}\"}}}}\n")
        };
        std::fs::write(&path, line("one")).unwrap();
        let first = transcript_parts(&path).unwrap();
        assert_eq!(first.messages.len(), 1);
        assert!(Arc::ptr_eq(&first, &transcript_parts(&path).unwrap()));
        std::fs::write(&path, line("one") + &line("two")).unwrap();
        let grown = transcript_parts(&path).unwrap();
        assert_eq!(grown.messages.len(), 2);
        assert_eq!(
            grown.held(&first.checkpoints()),
            0,
            "one message has no checkpoint"
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(transcript_parts(&path).is_err());
    }

    /// Kept as an empty chat, a failed read would blank it until the file changed.
    #[cfg(unix)]
    #[test]
    fn a_failed_read_is_an_error_and_is_tried_again() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("hive-wire-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
        )
        .unwrap();
        let mode = |m| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        // Root reads it all the same.
        if std::fs::read(&path).is_err() {
            assert!(transcript_parts(&path).is_err());
        }
        mode(0o600);
        assert_eq!(transcript_parts(&path).unwrap().messages.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_action_is_answered_whatever_tag_is_sent() {
        let of = |method| {
            let request: Request = tiny_http::TestRequest::new()
                .with_method(method)
                .with_header(Header::from_bytes("If-None-Match", "\"a\"").unwrap())
                .into();
            Asked::of(&request).holds("\"a\"")
        };
        assert!(of(Method::Get));
        assert!(!of(Method::Post));
    }

    /// `row` with `fields` written over it.
    fn with(row: &serde_json::Value, fields: serde_json::Value) -> serde_json::Value {
        let mut row = row.clone();
        for (k, v) in fields.as_object().unwrap() {
            row[k] = v.clone();
        }
        row
    }

    #[test]
    fn the_boards_tag_covers_the_card_and_not_its_clock() {
        use serde_json::json;
        let tag = |row: serde_json::Value| {
            board_tag(&[serde_json::from_value::<BoardCard>(row).unwrap()])
        };
        let idle = json!({
            "id": "i", "short_id": "i", "stage": "now", "kind": "live", "attention": 2,
            "status": "Waiting", "state_secs": 3, "last_activity": "2026-12-01T00:00:00Z",
        });
        let busy = with(&idle, json!({"status": "Working"}));
        let used = json!({"last_activity": "2026-12-02T00:00:00Z"});
        assert_eq!(
            tag(idle.clone()),
            tag(with(&idle, json!({"state_secs": 9})))
        );
        assert_eq!(tag(busy.clone()), tag(with(&busy, used.clone())));
        for change in [
            used,
            json!({"status": "Working"}),
            json!({"title": "t"}),
            json!({"stage": "waiting"}),
            json!({"stage_note": "n"}),
            json!({"mode": "ship"}),
            json!({"kind": "frozen"}),
            json!({"unseen": true}),
            json!({"attention": 1}),
            json!({"attention_rank": 1}),
        ] {
            assert_ne!(
                tag(idle.clone()),
                tag(with(&idle, change.clone())),
                "{change}"
            );
        }
    }

    #[test]
    fn the_conversations_tag_covers_the_row_and_not_its_load() {
        use serde_json::json;
        let tag = |row: serde_json::Value| {
            conversations_tag(&[serde_json::from_value::<ConversationView>(row).unwrap()])
        };
        let idle = json!({
            "id": "i", "short_id": "i", "lifecycle": "live", "status": "Waiting",
            "last_activity": "2026-12-01T00:00:00Z",
        });
        let busy = with(&idle, json!({"status": "Working"}));
        let used = json!({"last_activity": "2026-12-02T00:00:00Z"});
        let load = json!({"cpu": 9.0, "mem_kb": 9});
        assert_eq!(tag(idle.clone()), tag(with(&idle, load)));
        assert_eq!(tag(busy.clone()), tag(with(&busy, used.clone())));
        for change in [
            used,
            json!({"status": "Working"}),
            json!({"title": "t"}),
            json!({"lifecycle": "closed"}),
            json!({"frozen": true}),
            json!({"frozen_note": "n"}),
            json!({"note": "n"}),
            json!({"parent": "p"}),
        ] {
            assert_ne!(
                tag(idle.clone()),
                tag(with(&idle, change.clone())),
                "{change}"
            );
        }
    }

    fn session(status: &str) -> SessionView {
        serde_json::from_value(serde_json::json!({
            "name": "s", "status": status, "cpu": 1.0, "mem_kb": 1, "ports": [],
            "processes": [{"pid": 1, "name": "claude", "cpu_percent": 1.0, "memory_kb": 1,
                           "command": "claude --a-long-line"}],
            "cwd": "/w", "last_activity": "2026-12-01T00:00:00Z", "attached": false, "pane": null,
            "windows": [{
                "pane_id": "%1", "window_index": "1", "window_name": "w", "status": status,
                "cpu": 1.0, "mem_kb": 1, "ports": [], "cwd": "/w", "state_secs": 3,
                "last_activity": "2026-12-01T00:00:00Z", "pane": null,
            }],
        }))
        .unwrap()
    }

    /// The tag of a session after `change`.
    fn tag_after(status: &str, change: impl FnOnce(&mut SessionView)) -> String {
        let mut s = session(status);
        change(&mut s);
        sessions_tag(&[s])
    }

    #[test]
    fn the_lists_tag_ignores_what_moves_by_itself() {
        for status in ["Working", "Waiting"] {
            let before = tag_after(status, |_| {});
            let after = tag_after(status, |s| {
                s.cpu = 55.0;
                s.mem_kb = 99;
                s.processes.clear();
                s.windows[0].cpu = 55.0;
                s.windows[0].mem_kb = 99;
                s.windows[0].state_secs = Some(4);
            });
            assert_eq!(before, after, "{status}");
        }
        let tool_call = |s: &mut SessionView| {
            s.windows[0].last_activity = Some("2026-12-02T00:00:00Z".into());
        };
        assert_eq!(
            tag_after("Working", |_| {}),
            tag_after("Working", tool_call)
        );
    }

    #[test]
    fn the_lists_tag_covers_what_a_person_reads() {
        type Change = fn(&mut SessionView);
        let changes: [(&str, Change); 17] = [
            ("status", |s| {
                s.windows[0].status = Some(SessionStatus::NeedsPermission {
                    tool_name: "Bash".into(),
                    description: None,
                })
            }),
            ("tier", |s| s.windows[0].attention = 1),
            ("rank", |s| s.windows[0].attention_rank = Some(4)),
            ("place in the Recent view", |s| {
                s.windows[0].recent_rank = Some(4)
            }),
            ("its day, at midnight", |s| s.windows[0].recent_day = 1),
            ("its heading, after an hour", |s| {
                s.windows[0].recent_group = Some(2)
            }),
            ("why it stays awake", |s| {
                s.windows[0].kept_awake = Some(Default::default())
            }),
            ("why it is active", |s| {
                s.windows[0].active_why = vec!["wakes at 15:40".into()]
            }),
            ("may be hidden", |s| s.windows[0].hideable = true),
            ("finished", |s| {
                s.windows[0].finished = Some(Default::default())
            }),
            ("finished, its Claude ended", |s| {
                s.finished = Some(Default::default())
            }),
            ("ping", |s| s.windows[0].unseen = true),
            ("title", |s| s.windows[0].title = Some("t".into())),
            ("idle since", |s| {
                s.windows[0].last_activity = Some("2026-12-02T00:00:00Z".into())
            }),
            ("age now known", |s| s.windows[0].state_secs = None),
            ("todos", |s| s.todo_count = 2),
            ("window gone", |s| s.windows.clear()),
        ];
        let before = tag_after("Waiting", |_| {});
        for (what, change) in changes {
            assert_ne!(before, tag_after("Waiting", change), "{what}");
        }
        // Two prompts of the same kind are two questions.
        let prompt = |tool: &str| {
            let tool_name = tool.to_string();
            tag_after("Waiting", |s| {
                s.windows[0].status = Some(SessionStatus::NeedsPermission {
                    tool_name,
                    description: None,
                })
            })
        };
        assert_ne!(prompt("Bash"), prompt("Write"));
    }

    #[test]
    fn the_list_goes_out_without_processes_but_with_the_field() {
        // Builds before this one read the field as required.
        let sent = serde_json::to_value(session("Waiting")).unwrap();
        assert_eq!(sent["processes"], serde_json::json!([]));
        let read: SessionView = serde_json::from_value(sent).unwrap();
        assert!(read.processes.is_empty());
    }
}
