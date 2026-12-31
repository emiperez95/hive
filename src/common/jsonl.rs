//! JSONL parsing for Claude status detection.

use crate::common::cache_warmth::{CacheInfo, CacheScan};
use crate::common::debug::{debug_log, is_debug_enabled};
use crate::common::types::{truncate_command, ClaudeStatus};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Partial structure for parsing jsonl entries - we only need specific fields
#[derive(Debug, Deserialize)]
pub struct JsonlEntry {
    #[serde(rename = "type")]
    pub entry_type: String,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub message: Option<JsonlMessage>,
    #[serde(default)]
    pub data: Option<JsonlProgressData>,
    /// Injected by the harness (a skill's text, a caveat), not typed by anyone.
    #[serde(default, rename = "isMeta")]
    pub is_meta: bool,
    /// The summary a compact leaves at the top of the new context.
    #[serde(default, rename = "isCompactSummary")]
    pub is_compact_summary: bool,
    /// A subagent's message, in transcripts that carry them inline.
    #[serde(default, rename = "isSidechain")]
    pub is_sidechain: bool,
}

#[derive(Debug, Deserialize)]
pub struct JsonlMessage {
    #[serde(default)]
    pub content: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
pub struct JsonlProgressData {
    #[serde(rename = "hookEvent")]
    #[serde(default)]
    pub hook_event: Option<String>,
    #[serde(rename = "hookName")]
    #[serde(default)]
    pub hook_name: Option<String>, // e.g., "PreToolUse:Write" - contains tool name
}

#[derive(Debug, Deserialize)]
pub struct ToolUse {
    #[serde(rename = "type")]
    pub content_type: String,
    #[serde(default)]
    pub name: Option<String>,
    /// The tool_use block id (e.g. "toolu_…"). Used to correlate a background launch
    /// with its later `<task-notification>` (whose `<tool-use-id>` is this same id).
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub input: Option<serde_json::Value>,
}

/// Extract filename from a full path
fn extract_filename(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// Result of parsing jsonl for Claude status
#[derive(Debug)]
pub struct JsonlStatus {
    pub status: ClaudeStatus,
    pub timestamp: Option<DateTime<Utc>>,
}

/// Convert a project working directory to the Claude projects path (primary: ~/.claude/projects/).
pub fn cwd_to_claude_projects_path(cwd: &str) -> PathBuf {
    let home = dirs::home_dir().unwrap_or_default();
    let encoded = cwd.replace('/', "-");
    home.join(".claude").join("projects").join(encoded)
}

/// Return all candidate Claude projects paths for a cwd across all config profiles.
/// Searches `~/.claude/projects/<slug>` and `~/.claude-*/projects/<slug>` (e.g. `~/.claude-work`).
/// Only returns paths that actually exist.
pub fn candidate_projects_paths(cwd: &str) -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let encoded = cwd.replace('/', "-");
    let mut paths: Vec<PathBuf> = Vec::new();

    // Primary profile
    paths.push(home.join(".claude").join("projects").join(&encoded));

    // Alt profiles: ~/.claude-*/projects/<slug>
    if let Ok(entries) = fs::read_dir(&home) {
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(".claude-") && entry.path().is_dir() {
                paths.push(entry.path().join("projects").join(&encoded));
            }
        }
    }

    paths.into_iter().filter(|p| p.exists()).collect()
}

/// Scan the given directories for `<session_id>.jsonl` files and return their
/// basenames (session ids), deduplicated and sorted. Path-injectable so the
/// registry's existence scan is unit-testable without touching a real home dir.
pub fn scan_conversation_ids_in(dirs: &[PathBuf]) -> Vec<String> {
    let mut ids = std::collections::BTreeSet::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    ids.insert(stem.to_string());
                }
            }
        }
    }
    ids.into_iter().collect()
}

/// All `~/.claude*/projects/<slug>` directories across every auth profile.
fn claude_slug_dirs() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let mut slug_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(&home) {
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            let is_profile = name_str == ".claude" || name_str.starts_with(".claude-");
            if is_profile && entry.path().is_dir() {
                let projects = entry.path().join("projects");
                if let Ok(slugs) = fs::read_dir(&projects) {
                    for slug in slugs.filter_map(|e| e.ok()) {
                        if slug.path().is_dir() {
                            slug_dirs.push(slug.path());
                        }
                    }
                }
            }
        }
    }
    slug_dirs
}

/// Enumerate every Claude conversation id on disk across all auth profiles
/// (`~/.claude/projects/<slug>/<uuid>.jsonl` + `~/.claude-*/projects/...`).
/// On-disk existence is the source of truth for Closed/remote sessions.
pub fn scan_all_conversation_ids() -> Vec<String> {
    scan_conversation_ids_in(&claude_slug_dirs())
}

/// A conversation discovered on disk, enriched with the cwd (read from the
/// transcript) and the last-activity time needed to place + bound a Closed session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskConversation {
    pub id: String,
    pub cwd: Option<String>,
    /// Timestamp of the last real entry (see [`real_entry_time`]), when the bounded
    /// tail read found one: when the conversation was last USED.
    #[serde(default)]
    pub last_entry: Option<String>,
    /// The file's mtime when it was scanned. The cache's REUSE key ("did the file
    /// change?") and nothing else: it is not an activity time.
    #[serde(default)]
    pub mtime: Option<String>,
    /// Conversation title: the user's `custom-title`, else Claude's `ai-title`.
    pub title: Option<String>,
    /// CLAUDE_CONFIG_DIR (auth profile) the transcript lives under; None = default `~/.claude`.
    pub config_dir: Option<String>,
    /// A one-shot headless run (`claude -p`, an SDK call), not a conversation anyone
    /// held: every entry seen says `"entrypoint":"sdk-cli"` (see [`Entrypoints`]).
    #[serde(default)]
    pub headless: bool,
    /// When its prompt cache expires; `None` = unknown (see [`crate::common::cache_warmth`]).
    #[serde(default)]
    pub cache: Option<CacheInfo>,
}

impl DiskConversation {
    /// When the conversation was last used: `last_entry`, else the file's mtime. Never
    /// the mtime when an entry time is known — Claude Code touches the transcript of
    /// every running session in bulk (measured 2026-12-15: 16 files re-stamped within
    /// one second, hourly, their last message days old).
    pub fn last_activity(&self) -> Option<&str> {
        self.last_entry.as_deref().or(self.mtime.as_deref())
    }
}

/// Which `entrypoint` values a transcript's entries carry. Measured over this machine's
/// transcripts (2026-12-15): only `cli` (interactive) and `sdk-cli` (`claude -p`, the
/// SDK) occur; metadata lines (`queue-operation`, snapshots) carry none.
///
/// Headless = `sdk-cli` was seen and NOTHING else was. A value this build has no name
/// for, a mix (`claude --resume <id> -p` appends to an interactive conversation), or no
/// marker at all counts as a conversation: wrong in that direction is "still listed".
#[derive(Default)]
struct Entrypoints {
    sdk: bool,
    other: bool,
}

impl Entrypoints {
    fn see(&mut self, v: &serde_json::Value) {
        match v.get("entrypoint").and_then(|e| e.as_str()) {
            Some("sdk-cli") => self.sdk = true,
            Some(_) => self.other = true,
            None => {}
        }
    }

    fn headless(&self) -> bool {
        self.sdk && !self.other
    }
}

/// What one bounded read of a transcript yields (see [`read_conversation_meta_full`]).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ConversationMeta {
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub headless: bool,
    /// Timestamp (RFC 3339, UTC) of the last real entry in the tail, if any.
    pub last_entry: Option<String>,
    pub cache: Option<CacheInfo>,
}

/// The timestamp of a transcript line that is real activity: a `user` or `assistant`
/// entry of the main thread (a prompt, a reply, a tool call or its result).
///
/// Everything else is bookkeeping and must not move a conversation's age: `system`
/// lines (`turn_duration`, `away_summary`, written minutes after the turn),
/// `queue-operation` (an artifact watch enqueues one hours later), `isMeta` user
/// lines, sidechain (subagent) entries, and the untimestamped state lines Claude
/// rewrites at the end of the file (`artifact-autoreact-ledger`, `mode`, …).
fn real_entry_time(v: &serde_json::Value) -> Option<DateTime<Utc>> {
    if !matches!(
        v.get("type").and_then(|t| t.as_str()),
        Some("user" | "assistant")
    ) {
        return None;
    }
    let flag = |k: &str| v.get(k).and_then(|b| b.as_bool()).unwrap_or(false);
    if flag("isMeta") || flag("isSidechain") {
        return None;
    }
    let ts = v.get("timestamp").and_then(|t| t.as_str())?;
    DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// One pass over the wide tail: the latest [`real_entry_time`], and the cache clock.
fn scan_wide_tail(path: &Path) -> (Option<DateTime<Utc>>, CacheScan) {
    let mut last = None;
    let mut cache = CacheScan::default();
    read_tail_lines(&path.to_path_buf(), WIDE_TAIL_BYTES)
        .iter()
        // Cheap reject before a JSON parse: tails hold multi-100KB request blobs.
        .filter(|l| l.contains("\"timestamp\""))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .for_each(|v| {
            last = last.max(real_entry_time(&v));
            cache.see(&v);
        });
    (last, cache)
}

/// The `CLAUDE_CONFIG_DIR` for a slug dir `<profile>/projects/<slug>`, or None for
/// the default `~/.claude` (which needs no explicit env). This is how we resume a
/// conversation under the same auth profile it was created in.
fn profile_config_dir(slug_dir: &Path) -> Option<String> {
    let profile_root = slug_dir.parent()?.parent()?; // <slug> → projects → <profile>
    let name = profile_root.file_name()?.to_str()?;
    if name == ".claude" {
        None
    } else {
        Some(profile_root.to_string_lossy().into_owned())
    }
}

/// Read `(cwd, title)` from a transcript, scanning both the head (cwd + early
/// titles) and the tail (titles set deep in a long conversation), so the most
/// recent title wins. Title prefers the user's `custom-title`, falling back to
/// Claude's auto-generated `ai-title`. Bounded reads keep it cheap.
pub fn read_conversation_meta(path: &Path) -> (Option<String>, Option<String>) {
    let m = read_conversation_meta_full(path);
    (m.cwd, m.title)
}

/// [`read_conversation_meta`] plus whether the transcript is a headless run. The
/// entrypoint is read from the same lines as the cwd and the titles, so it costs no
/// extra I/O. That window is the head — about the first 40 lines once the cwd is known —
/// and the last 64KB; an interactive stretch that sits only between the two is the one
/// mix this cannot see.
pub fn read_conversation_meta_full(path: &Path) -> ConversationMeta {
    let mut cwd = None;
    let mut entry = Entrypoints::default();
    let mut custom = None; // user-set `custom-title`
    let mut ai = None; // Claude's auto-generated `ai-title`

    // Head: cwd (stamped on early entries) + any titles set near the start
    // (resumed sessions re-stamp their title at the top of the transcript).
    //
    // Bounded by BYTES, not by a line count. A transcript can open with a long
    // metadata preamble — `file-history-snapshot`, `mode`, `agent-name` and friends
    // carry no cwd — and a fixed window then misses the cwd entirely. That was real:
    // one conversation's first cwd sat on line 45 behind 35 snapshot entries, so it
    // scanned as cwd-less, which leaves it unplaceable (no parent → "(unassigned)")
    // and unrecoverable (nothing to `-c` into). Keep reading past the preamble, but
    // stop as soon as the cwd is known and the title window is behind us.
    //
    // `HEAD_BYTES` bounds the search for titles only, never the one for the cwd: a fork
    // of a long conversation opened with 22 snapshots, 384KB before its first cwd, and
    // could not be reopened ("no target session"). Every transcript names its cwd at some
    // point, so `PREAMBLE_BYTES` is only there for a file that isn't one.
    const HEAD_BYTES: usize = 256 * 1024;
    const PREAMBLE_BYTES: usize = 32 * 1024 * 1024;
    const TITLE_LINES: usize = 40;
    if let Ok(file) = fs::File::open(path) {
        let mut read = 0usize;
        for (i, line) in BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .enumerate()
        {
            // Read the line BEFORE counting its bytes. Counting first meant a
            // single line bigger than the remaining budget was skipped whole rather
            // than ending the scan after it — and the first substantive entry is
            // exactly where the cwd lives. Measured: one transcript opens with a
            // 576KB line 4 carrying the cwd, against a 256KB budget, so it scanned
            // as cwd-less. That is not cosmetic: no cwd means no `resolve_parent`,
            // which puts the conversation under "(unassigned)" AND makes it
            // unrecoverable, since there is nothing to `-c` into.
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                entry.see(&v);
                if cwd.is_none() {
                    if let Some(c) = v.get("cwd").and_then(|c| c.as_str()) {
                        cwd = Some(c.to_string());
                    }
                }
                if let Some(t) = title_field(&v, "custom-title", "customTitle") {
                    custom = Some(t);
                }
                if let Some(t) = title_field(&v, "ai-title", "aiTitle") {
                    ai = Some(t);
                }
            }
            read += line.len() + 1;
            let done = match cwd {
                Some(_) => i >= TITLE_LINES || read >= HEAD_BYTES,
                None => read >= PREAMBLE_BYTES,
            };
            if done {
                break;
            }
        }
    }

    // Tail: a title set/updated deep in a long conversation lands well past the
    // head window — scan the tail so the most recent one wins. The same lines give
    // the last real entry's time.
    let mut last_entry: Option<DateTime<Utc>> = None;
    let mut cache = CacheScan::default();
    for line in read_tail_lines(&path.to_path_buf(), TAIL_BYTES) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        entry.see(&v);
        cache.see(&v);
        if let Some(t) = real_entry_time(&v) {
            last_entry = last_entry.max(Some(t));
        }
        if let Some(t) = title_field(&v, "custom-title", "customTitle") {
            custom = Some(t);
        }
        if let Some(t) = title_field(&v, "ai-title", "aiTitle") {
            ai = Some(t);
        }
    }

    // A tail of nothing but bookkeeping (request blobs run to hundreds of KB): look
    // once more, further back, before the caller has to fall back to the mtime. Same for
    // the cache clock: one large tool result pushes the reply, or the prompt its clock
    // starts at, out of the 64KB. Not for a file the first read already covered whole.
    let longer = fs::metadata(path).is_ok_and(|m| m.len() > TAIL_BYTES);
    let no_clock = !cache.settled() && !entry.headless();
    if longer && (last_entry.is_none() || no_clock) {
        let (wide_entry, wide_cache) = scan_wide_tail(path);
        last_entry = last_entry.or(wide_entry);
        cache = wide_cache;
    }

    // Prefer the user's title; fall back to Claude's auto-generated one.
    ConversationMeta {
        cwd,
        title: custom.or(ai),
        headless: entry.headless(),
        last_entry: last_entry.map(|t| t.to_rfc3339()),
        // A one-shot run has no next message to warn about.
        cache: cache.finish().filter(|_| !entry.headless()),
    }
}

/// The tail the scan reads for titles and the last real entry.
const TAIL_BYTES: u64 = 65_536;

/// How far back the scan looks for a real entry when the usual 64KB tail has none.
const WIDE_TAIL_BYTES: u64 = 2 * 1024 * 1024;

/// The non-empty title string carried by an entry of the given `entry_type`
/// (e.g. `("custom-title", "customTitle")` or `("ai-title", "aiTitle")`).
fn title_field(v: &serde_json::Value, entry_type: &str, field: &str) -> Option<String> {
    if v.get("type").and_then(|t| t.as_str()) != Some(entry_type) {
        return None;
    }
    v.get(field)
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .map(str::to_string)
}

/// Read just the cwd from a transcript (see [`read_conversation_meta`]).
pub fn read_cwd_from_jsonl(path: &Path) -> Option<String> {
    read_conversation_meta(path).0
}

/// Scan one transcript, or reuse `cached` when the file has not changed since.
///
/// The mtime decides REUSE only. The activity time is the last real entry's, so a
/// touch that changes no content costs one re-parse and moves no age. When a re-parse
/// finds no entry (the last one is now behind more than the wide tail), the entry time
/// of the previous scan is kept: a transcript only grows, so that time is still a
/// lower bound, and better than an mtime any touch moves.
pub(crate) fn scan_one(
    path: &Path,
    id: String,
    config_dir: Option<String>,
    cached: Option<&DiskConversation>,
) -> DiskConversation {
    let mtime = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| DateTime::<Utc>::from(t).to_rfc3339());
    if let Some(c) = cached {
        if mtime.is_some() && c.mtime == mtime && c.config_dir == config_dir {
            return DiskConversation { id, ..c.clone() };
        }
    }
    let m = read_conversation_meta_full(path);
    DiskConversation {
        id,
        cwd: m.cwd,
        last_entry: m
            .last_entry
            .or_else(|| cached.and_then(|c| c.last_entry.clone())),
        mtime,
        title: m.title,
        config_dir,
        headless: m.headless,
        cache: m.cache,
    }
}

/// Scan the given dirs for `<id>.jsonl` transcripts, capturing id + cwd + activity time.
pub fn scan_disk_conversations_in(dirs: &[PathBuf]) -> Vec<DiskConversation> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        // Every conversation in this slug dir shares the dir's auth profile.
        let config_dir = profile_config_dir(dir);
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            out.push(scan_one(&path, id, config_dir.clone(), None));
        }
    }
    out
}

/// Like [`scan_all_conversation_ids`] but with cwd + activity time for each conversation.
pub fn scan_all_disk_conversations() -> Vec<DiskConversation> {
    scan_disk_conversations_in(&claude_slug_dirs())
}

/// Bump whenever the parse changes what a scan *yields* from an unchanged transcript.
///
/// Reuse is keyed on the transcript's mtime, which answers "did the file change?" — not
/// "did our reading of it change?". Without this, a parser fix is invisible on exactly the
/// conversations it repairs: the file is untouched, so the stale result is served forever.
/// (v2: the head scan is byte-bounded, so a cwd behind a long metadata preamble is found.)
/// (v3: the byte budget is spent AFTER reading a line, so a single line larger than the
/// budget is no longer skipped whole — one transcript's cwd sits on a 576KB line 4.)
/// (v4: the scan records `headless` — every entry says `sdk-cli` — which an unchanged
/// transcript scanned before would never gain.)
/// (v5: the scan records `last_entry`, the last real entry's time, and the mtime is
/// its own `mtime` field, the reuse key only.)
/// (v6: the scan records `cache`, when the prompt cache expires.)
/// (v7: the byte budget no longer ends the search for the cwd, only the one for titles.)
const SCAN_PARSER_VERSION: u32 = 7;

/// The on-disk scan cache: id → last scan result. Keyed reuse hinges on each entry's
/// `mtime`, so an unchanged transcript is never re-parsed.
#[derive(Default, Serialize, Deserialize)]
struct DiskScanCache {
    /// [`SCAN_PARSER_VERSION`] that produced `entries`; a mismatch discards them.
    #[serde(default)]
    version: u32,
    #[serde(default)]
    entries: std::collections::HashMap<String, DiskConversation>,
}

fn scan_cache_path() -> Option<PathBuf> {
    crate::common::persistence::cache_dir().map(|p| p.join("conversation-scan.json"))
}

fn load_scan_cache() -> DiskScanCache {
    let Some(path) = scan_cache_path() else {
        return DiskScanCache::default();
    };
    let Ok(content) = fs::read_to_string(&path) else {
        return DiskScanCache::default();
    };
    let cache: DiskScanCache = serde_json::from_str(&content).unwrap_or_default();
    // Results from an older parser are discarded wholesale — cheaper and more honest than
    // trying to work out which fields the change affected.
    if cache.version != SCAN_PARSER_VERSION {
        return DiskScanCache::default();
    }
    cache
}

fn save_scan_cache(cache: &DiskScanCache) {
    let Some(path) = scan_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(content) = serde_json::to_string(cache) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, &content).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

/// Cached counterpart of [`scan_all_disk_conversations`]: stats every transcript
/// (cheap) but only re-parses ones whose mtime changed since the last scan, so a
/// warm scan skips the ~230 head+tail reads. The cache is rebuilt from the current
/// file set each call, so deleted transcripts drop out (no unbounded growth).
pub fn scan_all_disk_conversations_cached() -> Vec<DiskConversation> {
    let dirs = claude_slug_dirs();
    let cache = load_scan_cache();
    let mut out = Vec::new();
    let mut next = DiskScanCache::default();
    let mut seen = std::collections::HashSet::new();

    for dir in &dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let config_dir = profile_config_dir(dir);
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_string)
            else {
                continue;
            };
            if !seen.insert(id.clone()) {
                continue;
            }
            // Reuse the cached parse only when the mtime is present and unchanged.
            let dc = scan_one(
                &path,
                id.clone(),
                config_dir.clone(),
                cache.entries.get(&id),
            );
            next.entries.insert(id, dc.clone());
            out.push(dc);
        }
    }
    next.version = SCAN_PARSER_VERSION;
    save_scan_cache(&next);
    out
}

/// Find the most recently modified jsonl file in a Claude projects directory
pub fn find_latest_jsonl(projects_path: &PathBuf) -> Option<PathBuf> {
    let entries = fs::read_dir(projects_path).ok()?;

    entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path()
                .extension()
                .map(|ext| ext == "jsonl")
                .unwrap_or(false)
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.path())
}

/// Find the most recently modified jsonl across all profile candidate dirs for a cwd.
pub fn find_latest_jsonl_for_cwd(cwd: &str) -> Option<PathBuf> {
    candidate_projects_paths(cwd)
        .iter()
        .filter_map(find_latest_jsonl)
        .max_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
}

/// Every transcript id (jsonl basename) for a cwd across all profile dirs, most
/// recently modified first. Used to assign the newest unclaimed conversation to a
/// live Claude window sharing a cwd, when its exact id can't be read from argv.
pub fn list_jsonls_for_cwd_by_recency(cwd: &str) -> Vec<String> {
    let mut entries: Vec<(String, std::time::SystemTime)> = Vec::new();
    for dir in candidate_projects_paths(cwd) {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "jsonl").unwrap_or(false) {
                if let (Some(stem), Ok(mtime)) = (
                    p.file_stem().map(|s| s.to_string_lossy().into_owned()),
                    e.metadata().and_then(|m| m.modified()),
                ) {
                    entries.push((stem, mtime));
                }
            }
        }
    }
    entries.sort_by_key(|a| std::cmp::Reverse(a.1));
    entries.into_iter().map(|(id, _)| id).collect()
}

/// Find a specific session's jsonl file (`<session_id>.jsonl`) across profile dirs for a cwd.
/// The Claude `session_id` is exactly the jsonl basename, so this resolves an instance to
/// its own conversation even when several Claude instances share the same working directory.
pub fn find_jsonl_by_session_id(cwd: &str, session_id: &str) -> Option<PathBuf> {
    let filename = format!("{session_id}.jsonl");
    candidate_projects_paths(cwd)
        .into_iter()
        .map(|dir| dir.join(&filename))
        .find(|p| p.is_file())
}

/// Find `<session_id>.jsonl` in any of `dirs`. Path-injectable half of
/// [`find_jsonl_by_session_id_anywhere`], so the cwd-independent lookup is unit-testable
/// without touching a real home dir.
pub fn find_jsonl_by_session_id_in(dirs: &[PathBuf], session_id: &str) -> Option<PathBuf> {
    let filename = format!("{session_id}.jsonl");
    dirs.iter()
        .map(|dir| dir.join(&filename))
        .find(|p| p.is_file())
}

/// Find `<session_id>.jsonl` anywhere under `~/.claude*/projects/`, ignoring the cwd.
///
/// The conversation id is stable; the cwd is not. Claude names the transcript's directory
/// after the dir it was *launched* in, but reports its *current* shell dir in hook payloads —
/// and the agent's own `cd` moves that. Once they diverge, every cwd-derived path is wrong
/// while the id still resolves. One `is_file()` per slug dir, so this is cheap enough to
/// run on the miss path.
pub fn find_jsonl_by_session_id_anywhere(session_id: &str) -> Option<PathBuf> {
    find_jsonl_by_session_id_in(&claude_slug_dirs(), session_id)
}

/// Every `<session_id>.jsonl` under `~/.claude*/projects/`: more than one when a fork
/// into another profile left a copy there.
pub fn transcripts_of(session_id: &str) -> Vec<PathBuf> {
    let filename = format!("{session_id}.jsonl");
    claude_slug_dirs()
        .iter()
        .map(|dir| dir.join(&filename))
        .filter(|p| p.is_file())
        .collect()
}

/// Resolve the jsonl path for a conversation.
///
/// With a known `session_id`: the cwd's own profile dirs first (the common case, one stat),
/// then the same id anywhere on disk (covers a cwd that has drifted from the launch dir).
/// A known id that resolves to nothing returns `None` — **never** the recency fallback, which
/// would silently serve a *different* conversation that happens to share the directory.
/// Without an id there's nothing to be exact about, so the newest transcript for the cwd stands.
pub fn resolve_jsonl_path(cwd: &str, session_id: Option<&str>) -> Option<PathBuf> {
    if let Some(sid) = session_id {
        return find_jsonl_by_session_id(cwd, sid)
            .or_else(|| find_jsonl_by_session_id_anywhere(sid));
    }
    find_latest_jsonl_for_cwd(cwd)
}

/// What [`read_last_lines`] reads first. The last 40 lines of half the transcripts fit in
/// 64 KB, of three quarters in 128 KB; the largest measured took 1.3 MB.
const LAST_LINES_STEP: u64 = 128 * 1024;

/// How far back [`read_last_lines`] goes at most: several times the longest line seen (3.4 MB).
const LAST_LINES_CAP: u64 = 32 * 1024 * 1024;

/// The last `n` lines of a file, newest first, read from its end: a transcript grows to
/// tens of MB and this runs on every refresh. Fewer than `n` when the file has fewer, or
/// when they don't fit in [`LAST_LINES_CAP`]; never a line without its beginning.
pub fn read_last_lines(path: &Path, n: usize) -> Vec<String> {
    fs::File::open(path)
        .and_then(|mut f| last_lines(&mut f, n, LAST_LINES_STEP, LAST_LINES_CAP))
        .unwrap_or_default()
}

/// [`read_last_lines`] over anything seekable. One line can be larger than any fixed tail
/// (an image, a long tool result), so it goes further back, twice as far each time, until
/// `n` lines are whole.
fn last_lines<F: Read + Seek>(
    file: &mut F,
    n: usize,
    mut step: u64,
    cap: u64,
) -> std::io::Result<Vec<String>> {
    let end = file.seek(SeekFrom::End(0))?;
    let floor = end.saturating_sub(cap);
    let mut start = end;
    let mut tail: Vec<u8> = Vec::new();
    // `n` lines are whole when `n` newlines stand before them. The file's last byte only
    // ends the last line, so it is not counted.
    let newlines = |tail: &[u8]| {
        let before_last = &tail[..tail.len().saturating_sub(1)];
        before_last.iter().filter(|b| **b == b'\n').count()
    };
    while start > floor && newlines(&tail) < n {
        let from = start.saturating_sub(step).max(floor);
        let mut chunk = vec![0; (start - from) as usize];
        file.seek(SeekFrom::Start(from))?;
        file.read_exact(&mut chunk)?;
        chunk.append(&mut tail);
        tail = chunk;
        start = from;
        step *= 2;
    }
    let mut lines = whole_lines(&tail, start > 0);
    lines.reverse();
    lines.truncate(n);
    Ok(lines)
}

/// The lines in the last bytes of a file. `cut`: the bytes start inside the file, so the
/// first line is partial and goes.
///
/// Bytes first, text second: a cut lands anywhere, a multibyte character included, and
/// goes with the partial line. Bytes that are not text cost only themselves; decoding that
/// stops at the first bad line would lose every line after it.
fn whole_lines(bytes: &[u8], cut: bool) -> Vec<String> {
    let mut rest = bytes;
    if cut {
        match rest.iter().position(|b| *b == b'\n') {
            Some(nl) => rest = &rest[nl + 1..],
            None => return Vec::new(),
        }
    }
    String::from_utf8_lossy(rest)
        .lines()
        .map(str::to_string)
        .collect()
}

/// Parse Claude status from a list of jsonl entries (pure function, testable)
/// Entries should be in chronological order (oldest first)
pub fn parse_status_from_entries(entries: &[JsonlEntry]) -> (ClaudeStatus, Option<DateTime<Utc>>) {
    // Find the last timestamp
    let timestamp = entries
        .iter()
        .rev()
        .find_map(|e| e.timestamp.as_ref())
        .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
        .map(|dt| dt.with_timezone(&Utc));

    // Find the last progress entry to check hook state
    let last_progress_entry = entries
        .iter()
        .rev()
        .find(|e| e.entry_type == "progress")
        .and_then(|e| e.data.as_ref());

    let hook_event = last_progress_entry.and_then(|d| d.hook_event.as_deref());

    // Extract tool name from hook_name (e.g., "PreToolUse:Write" -> "Write")
    let hook_tool_name = last_progress_entry
        .and_then(|d| d.hook_name.as_deref())
        .and_then(|name| name.split(':').nth(1));

    // Find the matching tool_use from assistant message for details (file path, command, etc.)
    let find_tool_use = |target_name: &str| -> Option<ToolUse> {
        entries
            .iter()
            .rev()
            .filter(|e| e.entry_type == "assistant")
            .filter_map(|e| e.message.as_ref())
            .filter_map(|m| m.content.as_ref())
            .filter_map(|c| c.as_array())
            .flat_map(|arr| arr.iter())
            .filter_map(|v| serde_json::from_value::<ToolUse>(v.clone()).ok())
            .find(|t| t.content_type == "tool_use" && t.name.as_deref() == Some(target_name))
    };

    // Determine status based on patterns
    let status = match (hook_event, hook_tool_name) {
        // Tool called, PreToolUse fired - use hook_tool_name as the authoritative source
        (Some("PreToolUse"), Some(tool_name)) => {
            match tool_name {
                "Bash" | "Task" => {
                    // Find matching Bash/Task tool_use for command details
                    let (cmd, desc) = find_tool_use(tool_name)
                        .and_then(|tool| tool.input)
                        .map(|input| {
                            let command = input
                                .get("command")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown command")
                                .to_string();
                            let description = input
                                .get("description")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            (
                                format!("Bash: {}", truncate_command(&command, 60)),
                                description,
                            )
                        })
                        .unwrap_or(("Bash: ...".to_string(), None));
                    ClaudeStatus::NeedsPermission(cmd, desc)
                }
                "Write" | "Edit" => {
                    let file = find_tool_use(tool_name)
                        .and_then(|tool| tool.input)
                        .and_then(|input| input.get("file_path").cloned())
                        .and_then(|v| v.as_str().map(|s| s.to_string()))
                        .map(|s| extract_filename(&s))
                        .unwrap_or_else(|| "file".to_string());
                    ClaudeStatus::EditApproval(file)
                }
                "ExitPlanMode" => ClaudeStatus::PlanReview,
                "AskUserQuestion" => ClaudeStatus::QuestionAsked,
                // Auto-approved tools (Read, Grep, Glob, etc.) - show as working
                "Read" | "Grep" | "Glob" | "LS" => ClaudeStatus::Unknown,
                _ => ClaudeStatus::NeedsPermission(format!("{}: ...", tool_name), None),
            }
        }
        // Turn completed, waiting for input
        (Some("Stop"), _) => ClaudeStatus::Waiting,
        (Some("PostToolUse"), _) => ClaudeStatus::Unknown, // Processing/working
        // No hook-event signal. Current native Claude transcripts no longer emit
        // `progress` entries, so fall back to inferring status from the conversation flow.
        _ => infer_status_from_conversation(entries),
    };

    (status, timestamp)
}

/// Infer status from the conversation flow when no hook-event `progress` entries
/// are present (the current native Claude transcript format).
///
/// - Last turn is an assistant message ending in a `text` block → the turn finished
///   and Claude is waiting for input → `Waiting`.
/// - Last turn ends in a `tool_use`, or the last message is a user/tool_result →
///   Claude is still working → `Unknown`.
///
/// - …except the two tools that only ever wait on a human: a plan and a question. Hook
///   state is pruned after 10 idle minutes, and a plan often waits longer than that.
///
/// Permission and edit prompts are intentionally not inferred here — whether a tool call
/// is asking or running shows only in live hook state (state.json).
fn infer_status_from_conversation(entries: &[JsonlEntry]) -> ClaudeStatus {
    // Find the last user/assistant message, skipping system/attachment/mode/etc. entries.
    let last_msg = entries
        .iter()
        .rev()
        .find(|e| e.entry_type == "user" || e.entry_type == "assistant");

    match last_msg {
        Some(e) if e.entry_type == "assistant" => {
            let last = e
                .message
                .as_ref()
                .and_then(|m| m.content.as_ref())
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.last());
            let field = |k: &str| last.and_then(|b| b.get(k)).and_then(|v| v.as_str());
            match (field("type"), field("name")) {
                (Some("text"), _) => ClaudeStatus::Waiting,
                // No result yet: the prompt is open.
                (Some("tool_use"), Some("ExitPlanMode")) => ClaudeStatus::PlanReview,
                (Some("tool_use"), Some("AskUserQuestion")) => ClaudeStatus::QuestionAsked,
                _ => ClaudeStatus::Unknown,
            }
        }
        // Last message is a user/tool_result (Claude is processing) or none found.
        _ => ClaudeStatus::Unknown,
    }
}

/// Read lines from the last `max_bytes` of a file (efficient tail read).
/// Skips the first partial line if we didn't start at offset 0.
fn read_tail_lines(path: &PathBuf, max_bytes: u64) -> Vec<String> {
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };

    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len == 0 {
        return Vec::new();
    }

    let seek_pos = len.saturating_sub(max_bytes);
    if seek_pos > 0 && file.seek(SeekFrom::Start(seek_pos)).is_err() {
        return Vec::new();
    }

    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    whole_lines(&bytes, seek_pos > 0)
}

/// A message in the conversation (user or assistant).
#[derive(Debug, Clone)]
pub struct ConversationMessage {
    pub role: String,
    pub text: String,
    pub tools: Vec<ToolSummary>,
    /// A parsed `<task-notification>`, when this user entry is the harness reporting a
    /// background launch's outcome. The raw XML is stripped from `text` — it is ~10KB
    /// of markup per notification and unreadable as a chat bubble.
    pub task: Option<TaskNotification>,
    /// When the entry was written (RFC3339), as the transcript has it.
    pub at: Option<String>,
    /// Not part of what the human and Claude said to each other: text the harness
    /// injected, a compact summary, a subagent's message.
    pub injected: bool,
}

/// Compact summary of a tool use.
#[derive(Debug, Clone)]
pub struct ToolSummary {
    pub name: String,
    pub summary: String,
    pub detail: String,
    /// Set for `Workflow` launches: the script's `meta` block, so the card can name the
    /// workflow and list its phases instead of showing 30KB of escaped JavaScript.
    pub workflow: Option<WorkflowMeta>,
    /// A page this call points at — today only an `Artifact` call's claude.ai link,
    /// from its input or (for a create, which has none yet) from its result.
    pub url: Option<String>,
    /// The `tool_use` block id, kept only to pair the call with its result.
    pub id: Option<String>,
}

/// A workflow's `export const meta = {…}`, read from the launch's script source.
#[derive(Debug, Clone, Default)]
pub struct WorkflowMeta {
    pub name: String,
    pub description: String,
    pub phases: Vec<WorkflowPhase>,
}

#[derive(Debug, Clone)]
pub struct WorkflowPhase {
    pub title: String,
    pub detail: String,
}

/// The harness's completion report for a background launch, parsed out of the
/// `<task-notification>` block it injects into the main transcript.
#[derive(Debug, Clone, Default)]
pub struct TaskNotification {
    pub task_id: String,
    /// Matches the launching `tool_use` block's id.
    pub tool_use_id: String,
    /// `completed` | `failed` | `killed` | …
    pub status: String,
    pub summary: String,
    /// The launch's return value — JSON for a workflow, plain text otherwise.
    pub result: String,
    /// Path holding the untruncated output, when the inline result was cut.
    pub output_file: String,
    pub usage: Option<TaskUsage>,
}

/// The `<usage>` block of a workflow notification. Everything here is otherwise
/// invisible in the UI — `agents_error` most of all: a workflow reports `completed`
/// while some of its agents died.
#[derive(Debug, Clone, Default)]
pub struct TaskUsage {
    pub agent_count: u32,
    pub agents_done: u32,
    pub agents_error: u32,
    pub agents_skipped: u32,
    pub subagent_tokens: u64,
    pub tool_uses: u32,
    pub duration_ms: u64,
}

/// A background launch with no `<task-notification>` yet — i.e. still running.
///
/// There is no transcript entry for it (the launch is wherever Claude called the tool,
/// often hundreds of messages back), so the web renders these as synthetic cards
/// appended after the last message: the only honest place for work with no end time.
#[derive(Debug, Clone)]
pub struct RunningTask {
    pub tool_use_id: String,
    pub kind: BackgroundKind,
    /// Workflow name from `meta`, or the launch description.
    pub label: String,
    pub description: String,
    /// ISO 8601 launch time. The elapsed clock is computed client-side from this —
    /// a server-rendered duration would change on every poll and defeat the chat's
    /// byte-comparison re-render guard.
    pub started_at: String,
    pub phases: Vec<WorkflowPhase>,
    /// Agents spawned / finished, counted from the run's journal. Absent for
    /// non-workflow launches and for a run whose journal isn't readable.
    pub agents_started: Option<u32>,
    pub agents_done: Option<u32>,
}

/// Extract text content from a JSONL content field.
/// Handles both plain strings (user messages) and arrays of content blocks (assistant messages).
fn extract_text_from_content(content: &serde_json::Value) -> Option<String> {
    // User messages can be plain strings
    if let Some(s) = content.as_str() {
        if s.is_empty() {
            return None;
        }
        return Some(s.to_string());
    }

    let arr = content.as_array()?;
    let mut text_parts = Vec::new();
    for block in arr {
        if block.get("type").and_then(|t| t.as_str()) == Some("text") {
            if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                text_parts.push(text.to_string());
            }
        }
    }
    if text_parts.is_empty() {
        None
    } else {
        Some(text_parts.join("\n\n"))
    }
}

/// Extract tool_use blocks from a JSONL content array into compact summaries.
fn extract_tools_from_content(content: &serde_json::Value) -> Vec<ToolSummary> {
    let arr = match content.as_array() {
        Some(a) => a,
        None => return Vec::new(),
    };

    let mut tools = Vec::new();
    for block in arr {
        if block.get("type").and_then(|t| t.as_str()) != Some("tool_use") {
            continue;
        }

        let name = block
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown")
            .to_string();
        let input = block.get("input");

        let (summary, detail) = match name.as_str() {
            "Bash" => {
                let cmd = input
                    .and_then(|i| i.get("command"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let desc = input
                    .and_then(|i| i.get("description"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let summary = if desc.is_empty() {
                    truncate_str(cmd, 80)
                } else {
                    desc.to_string()
                };
                (summary, cmd.to_string())
            }
            "Write" => {
                let path = input
                    .and_then(|i| i.get("file_path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let content_text = input
                    .and_then(|i| i.get("content"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                (
                    extract_filename(path),
                    format!("{}\n\n{}", path, truncate_str(content_text, 2000)),
                )
            }
            "Edit" => {
                let path = input
                    .and_then(|i| i.get("file_path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let old = input
                    .and_then(|i| i.get("old_string"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let new = input
                    .and_then(|i| i.get("new_string"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                (
                    extract_filename(path),
                    format!(
                        "{}\n\n--- old ---\n{}\n\n+++ new +++\n{}",
                        path,
                        truncate_str(old, 1000),
                        truncate_str(new, 1000)
                    ),
                )
            }
            "Read" => {
                let path = input
                    .and_then(|i| i.get("file_path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                (extract_filename(path), path.to_string())
            }
            "Grep" => {
                let pattern = input
                    .and_then(|i| i.get("pattern"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let path = input
                    .and_then(|i| i.get("path"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(".");
                (
                    format!("/{}/", truncate_str(pattern, 40)),
                    format!("pattern: {}\npath: {}", pattern, path),
                )
            }
            "Glob" => {
                let pattern = input
                    .and_then(|i| i.get("pattern"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                (pattern.to_string(), pattern.to_string())
            }
            "Agent" => {
                let desc = input
                    .and_then(|i| i.get("description"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let prompt = input
                    .and_then(|i| i.get("prompt"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                (desc.to_string(), truncate_str(prompt, 2000))
            }
            "Workflow" => {
                // The card names the workflow and lists its phases (see `workflow`
                // below); the detail is the script itself rather than the input JSON,
                // which renders as one escaped line tens of KB long.
                let meta = workflow_meta_from_input(input);
                let summary = if meta.description.is_empty() {
                    meta.name.clone()
                } else {
                    meta.description.clone()
                };
                (
                    summary,
                    input_str(input, "script").unwrap_or("").to_string(),
                )
            }
            "Artifact" => (
                artifact_summary(input),
                input
                    .map(|i| serde_json::to_string_pretty(i).unwrap_or_default())
                    .unwrap_or_default(),
            ),
            _ => {
                // Generic: show first string field from input as summary
                let summary = input
                    .and_then(|i| i.as_object())
                    .and_then(|obj| {
                        obj.values()
                            .find_map(|v| v.as_str().map(|s| truncate_str(s, 60)))
                    })
                    .unwrap_or_default();
                let detail = input
                    .map(|i| serde_json::to_string_pretty(i).unwrap_or_default())
                    .unwrap_or_default();
                (summary, detail)
            }
        };

        let workflow = (name == "Workflow").then(|| workflow_meta_from_input(input));
        let url = (name == "Artifact")
            .then(|| input_str(input, "url").and_then(artifact_url))
            .flatten();
        tools.push(ToolSummary {
            name,
            summary,
            detail,
            workflow,
            url,
            id: block.get("id").and_then(|v| v.as_str()).map(String::from),
        });
    }

    tools
}

/// The `https://claude.ai/artifact/<id>` link in `text`, if there is one. Only this
/// shape is ever handed to the page as a link: the text is a tool's input or result,
/// and the page turns what it gets into an anchor.
fn artifact_url(text: &str) -> Option<String> {
    const PREFIX: &str = "https://claude.ai/artifact/";
    let rest = &text[text.find(PREFIX)? + PREFIX.len()..];
    let id: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!id.is_empty()).then(|| format!("{PREFIX}{id}"))
}

/// What an `Artifact` call is doing, from its input: `Publish · <title or file>` for
/// the default action, `Asset · <file>` for an upload, else the action's name.
fn artifact_summary(input: Option<&serde_json::Value>) -> String {
    let action = input_str(input, "action").unwrap_or("publish");
    let file = input_str(input, "file_path").map(|p| p.rsplit('/').next().unwrap_or(p));
    if action != "publish" {
        return action.to_string();
    }
    let asset = input
        .and_then(|i| i.get("asset"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let what = input_str(input, "title").or(file).unwrap_or("");
    let verb = if asset { "Asset" } else { "Publish" };
    if what.is_empty() {
        verb.to_string()
    } else {
        format!("{verb} · {}", truncate_str(what, 60))
    }
}

/// What a publish's result says happened: the artifact's link and `created` /
/// `version N`. The result is the only place a NEW artifact's link appears.
pub fn artifact_outcome(result: &str) -> (Option<String>, Option<String>) {
    // Three wordings, all measured: `Created a new Artifact at <url>`, `Updated the
    // Artifact at <url>` (an Artifact made from a type) and `Published <file> at <url>`
    // (a plain page — the common case, and the one this used to miss). Anything else
    // that mentions a link, a refusal included, published nothing.
    let url = if result.starts_with("Published ") {
        result.find(" at https://").and_then(|i| {
            let rest = &result[i + " at ".len()..];
            rest.starts_with("https://claude.ai/artifact/")
                .then(|| artifact_url(rest))
                .flatten()
        })
    } else {
        result
            .find("Artifact at ")
            .and_then(|i| artifact_url(&result[i..]))
    };
    let version = result.find("(Version ").and_then(|i| {
        let n: String = result[i + "(Version ".len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        (!n.is_empty()).then(|| format!("version {n}"))
    });
    let outcome = if result.starts_with("Created a new Artifact") {
        Some("created".to_string())
    } else {
        version
    };
    (url, outcome)
}

/// Plain text of a `tool_result` block's `content` (a string, or text blocks).
pub fn tool_result_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Truncate a string to approximately `max` bytes, appending "..." if truncated.
/// Respects UTF-8 char boundaries.
fn truncate_str(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    // Find the last char boundary at or before `max`
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut result = s[..end].to_string();
    result.push_str("...");
    result
}

/// Extract conversation messages (user + assistant) from JSONL lines.
/// Returns messages in chronological order, limited to the last `max_messages`.
pub fn extract_conversation_messages(
    lines: &[String],
    max_messages: usize,
) -> Vec<ConversationMessage> {
    let mut messages: Vec<ConversationMessage> = Vec::new();
    // Artifact publishes waiting on their result: tool_use id → (message, tool).
    let mut artifact_calls: std::collections::HashMap<String, (usize, usize)> =
        std::collections::HashMap::new();

    for line in lines {
        let entry: JsonlEntry = match serde_json::from_str(line) {
            Ok(e) => e,
            Err(_) => continue,
        };

        if entry.entry_type != "assistant" && entry.entry_type != "user" {
            continue;
        }

        let injected = entry.is_meta || entry.is_compact_summary || entry.is_sidechain;
        let content = match entry.message.and_then(|m| m.content) {
            Some(c) => c,
            None => continue,
        };

        // A publish's result names the link (the only place a new artifact's appears)
        // and the version; fold both back into the call's card.
        if entry.entry_type == "user" && !artifact_calls.is_empty() {
            for block in content.as_array().map(Vec::as_slice).unwrap_or_default() {
                if block.get("type").and_then(|t| t.as_str()) != Some("tool_result") {
                    continue;
                }
                let Some((mi, ti)) = block
                    .get("tool_use_id")
                    .and_then(|v| v.as_str())
                    .and_then(|id| artifact_calls.remove(id))
                else {
                    continue;
                };
                let body = block
                    .get("content")
                    .map(tool_result_text)
                    .unwrap_or_default();
                let (url, outcome) = artifact_outcome(&body);
                let tool = &mut messages[mi].tools[ti];
                if tool.url.is_none() {
                    tool.url = url;
                }
                if let Some(outcome) = outcome {
                    tool.summary = format!("{} · {outcome}", tool.summary);
                }
            }
        }

        let mut text = extract_text_from_content(&content).unwrap_or_default();
        let tools = if entry.entry_type == "assistant" {
            extract_tools_from_content(&content)
        } else {
            Vec::new()
        };

        // A completion report, not something the user said: lift it into `task` and
        // drop the markup from `text`. In a workflow-heavy conversation these blocks
        // are ~10KB each and were being rendered verbatim as chat bubbles.
        let task = if entry.entry_type == "user" && text.contains("<task-notification>") {
            let parsed = parse_task_notification(&text);
            text = strip_task_notification(&text);
            parsed
        } else {
            None
        };

        // Skip entries with nothing to show
        if text.is_empty() && tools.is_empty() && task.is_none() {
            continue;
        }

        for (ti, tool) in tools.iter().enumerate() {
            if tool.name == "Artifact" && tool.summary.starts_with("Publish") {
                if let Some(id) = &tool.id {
                    artifact_calls.insert(id.clone(), (messages.len(), ti));
                }
            }
        }

        messages.push(ConversationMessage {
            role: entry.entry_type,
            text,
            tools,
            task,
            at: entry.timestamp,
            injected,
        });
    }

    // Keep only the last N messages
    if messages.len() > max_messages {
        messages.drain(..messages.len() - max_messages);
    }

    messages
}

/// Get conversation messages for a given project working directory.
/// Reads the full JSONL file and returns all messages.
/// Searches all auth profiles (`~/.claude/projects/` + `~/.claude-*/projects/`).
pub fn get_conversation_messages(cwd: &str) -> Vec<ConversationMessage> {
    get_conversation_messages_for(cwd, None)
}

/// Like [`get_conversation_messages`], but resolves the conversation for a specific Claude
/// `session_id` when known (so multiple instances sharing a cwd map to their own transcripts).
pub fn get_conversation_messages_for(
    cwd: &str,
    session_id: Option<&str>,
) -> Vec<ConversationMessage> {
    let jsonl_path = match resolve_jsonl_path(cwd, session_id) {
        Some(p) => p,
        None => return Vec::new(),
    };

    let file = match fs::File::open(&jsonl_path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };

    let reader = BufReader::new(file);
    let lines: Vec<String> = reader.lines().map_while(Result::ok).collect();
    extract_conversation_messages(&lines, usize::MAX)
}

/// Every message of one transcript file. Unlike [`get_conversation_messages_for`], a file
/// that can't be read is an error, not an empty conversation, and a line with bytes that
/// are not UTF-8 costs those bytes, not everything after it.
pub fn read_conversation_messages(path: &Path) -> std::io::Result<Vec<ConversationMessage>> {
    let bytes = fs::read(path)?;
    let lines: Vec<String> = bytes
        .split(|b| *b == b'\n')
        .map(|l| String::from_utf8_lossy(l).into_owned())
        .collect();
    Ok(extract_conversation_messages(&lines, usize::MAX))
}

/// The messages in the last `max_bytes` of a transcript, and whether that is all of it.
///
/// One line is held at a time, and of a tool call only its summary is kept: for a view that
/// stays open, where most of a transcript's bytes are tool results and Claude's own records.
/// (So a published Artifact's link and version, which stand in another line, are not filled in.)
pub fn read_tail_messages(
    path: &Path,
    max_bytes: u64,
) -> std::io::Result<(Vec<ConversationMessage>, bool)> {
    let mut file = fs::File::open(path)?;
    let from = file.metadata()?.len().saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(from))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut out = Vec::new();
    if from > 0 {
        reader.read_until(b'\n', &mut line)?; // began before `from`
    }
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok((out, from == 0));
        }
        let text = String::from_utf8_lossy(&line);
        if !text.contains("\"type\":\"user\"") && !text.contains("\"type\":\"assistant\"") {
            continue;
        }
        let messages = extract_conversation_messages(&[text.into_owned()], usize::MAX);
        out.extend(messages.into_iter().map(|mut m| {
            for t in &mut m.tools {
                t.detail = String::new();
                t.workflow = None;
            }
            if let Some(t) = &mut m.task {
                t.result = String::new();
            }
            m
        }));
    }
}

/// The transcript file of `id` with what a scan reads off it. The same id can be in two
/// auth profiles (a fork across profiles copies it): the one used last is the conversation.
pub fn latest_transcript(id: &str) -> Option<(PathBuf, DiskConversation)> {
    latest_transcript_in(&claude_slug_dirs(), id)
}

fn latest_transcript_in(dirs: &[PathBuf], id: &str) -> Option<(PathBuf, DiskConversation)> {
    dirs.iter()
        .filter_map(|dir| {
            let path = dir.join(format!("{id}.jsonl"));
            path.is_file().then(|| {
                let scanned = scan_one(&path, id.to_string(), profile_config_dir(dir), None);
                (path, scanned)
            })
        })
        .max_by_key(|(_, c)| {
            c.last_activity()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        })
}

/// Parse Claude status from jsonl file.
/// Searches all auth profiles (`~/.claude/projects/` + `~/.claude-*/projects/`).
pub fn get_claude_status_from_jsonl(cwd: &str) -> Option<JsonlStatus> {
    get_claude_status_from_jsonl_for(cwd, None)
}

/// Like [`get_claude_status_from_jsonl`], but resolves status for a specific Claude
/// `session_id` when known.
pub fn get_claude_status_from_jsonl_for(
    cwd: &str,
    session_id: Option<&str>,
) -> Option<JsonlStatus> {
    let jsonl_path = resolve_jsonl_path(cwd, session_id)?;

    // Read a generous tail: current transcripts interleave many system/attachment/mode
    // entries between conversational turns, so 10 lines can miss the last assistant message.
    let last_lines = read_last_lines(&jsonl_path, 40);
    if last_lines.is_empty() {
        return None;
    }

    // Parse entries (they're in reverse order from read_last_lines)
    let mut entries: Vec<JsonlEntry> = last_lines
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();

    // Reverse to get chronological order
    entries.reverse();

    let (status, timestamp) = parse_status_from_entries(&entries);

    // Debug logging
    if is_debug_enabled() {
        let session_name = cwd.rsplit('/').next().unwrap_or(cwd);
        let entry_summary: Vec<String> = entries
            .iter()
            .map(|e| {
                let hook_info = e
                    .data
                    .as_ref()
                    .map(|d| {
                        format!(
                            "{}:{}",
                            d.hook_event.as_deref().unwrap_or("-"),
                            d.hook_name.as_deref().unwrap_or("-")
                        )
                    })
                    .unwrap_or_default();
                format!("{}({})", e.entry_type, hook_info)
            })
            .collect();
        debug_log(&format!(
            "JSONL [{}]: entries=[{}] -> status={:?}",
            session_name,
            entry_summary.join(", "),
            status
        ));
    }

    Some(JsonlStatus { status, timestamp })
}

// ---------------------------------------------------------------------------
// Background task detection (workflows / background agents / background bash)
//
// Claude can launch work that runs in the background while the main thread goes
// idle (a `Workflow`, or an `Agent`/`Bash` tool call with `run_in_background`).
// When that happens the main transcript's last entries are the launch followed by
// a `Stop`, so naive status detection reports the session as idle even though work
// is in flight. The harness re-injects a `<task-notification>` into the main
// transcript when the task finishes.
//
// We pair each background launch (a `tool_use` whose name is `Workflow`, or whose
// input carries `run_in_background: true`) with its completion notification using
// the tool-use id: every `<task-notification>` carries a `<tool-use-id>` equal to
// the launching tool_use's id. A launch with no matching notification is still
// running. This is windowing-safe: a completion always follows its launch, so if a
// launch is present in the tail, its completion (if any) is too.
// ---------------------------------------------------------------------------

/// What kind of background work was launched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundKind {
    Workflow,
    Agent,
    Bash,
}

/// A background task launched from the main thread that has not yet reported completion.
#[derive(Debug, Clone)]
pub struct BackgroundTask {
    pub kind: BackgroundKind,
    /// Human-friendly label (workflow name / agent description / bash command).
    pub label: String,
}

/// Pull `<tag>…</tag>` inner values out of a text blob (all occurrences).
fn extract_tagged(text: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        match after.find(&close) {
            Some(j) => {
                out.push(after[..j].trim().to_string());
                rest = &after[j + close.len()..];
            }
            None => break,
        }
    }
    out
}

/// Best-effort searchable text for a message `content` value (string or block array).
fn content_search_text(content: &serde_json::Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    serde_json::to_string(content).unwrap_or_default()
}

/// The quoted string following the first `key` at or after `from` in a JS object
/// literal, plus the offset just past the closing quote (so a scan can continue).
/// Deliberately loose — this reads a `meta` block, not JavaScript.
fn js_string_field(src: &str, key: &str, from: usize) -> Option<(String, usize)> {
    let rel = src.get(from..)?.find(key)?;
    let mut i = from + rel + key.len();
    while i < src.len() && src.as_bytes()[i].is_ascii_whitespace() {
        i += 1;
    }
    let q = src[i..].chars().next()?;
    if q != '\'' && q != '"' && q != '`' {
        return None;
    }
    i += q.len_utf8();
    let end = src[i..].find(q)?;
    Some((src[i..i + end].trim().to_string(), i + end + q.len_utf8()))
}

/// Extract a workflow's `meta.name` from its script source (best effort).
fn extract_js_meta_name(script: &str) -> Option<String> {
    let (name, _) = js_string_field(script, "name:", 0)?;
    if name.is_empty() || name.len() > 80 {
        None
    } else {
        Some(name)
    }
}

/// Extract `meta.phases` — the workflow's plan, which is what makes a launch card
/// worth reading. Bounded to the first `]` after `phases:`; a detail string
/// containing a bracket just truncates the list, which beats scanning JS properly.
fn extract_js_meta_phases(script: &str) -> Vec<WorkflowPhase> {
    let Some(start) = script.find("phases:") else {
        return Vec::new();
    };
    let end = script[start..]
        .find(']')
        .map(|i| start + i)
        .unwrap_or(script.len());
    let slice = &script[start..end];

    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some((title, next)) = js_string_field(slice, "title:", cursor) {
        // A `detail` belongs to this phase only if it precedes the next `title`.
        let next_title = slice[next..].find("title:").map(|i| next + i);
        let detail_at = slice[next..].find("detail:").map(|i| next + i);
        let detail = match (detail_at, next_title) {
            (Some(d), Some(t)) if d > t => String::new(),
            (Some(_), _) => js_string_field(slice, "detail:", next)
                .map(|(v, _)| v)
                .unwrap_or_default(),
            (None, _) => String::new(),
        };
        out.push(WorkflowPhase { title, detail });
        cursor = next;
        if out.len() >= 16 {
            break;
        }
    }
    out
}

/// The workflow `meta` behind a `Workflow` launch's script input.
fn workflow_meta_from_input(input: Option<&serde_json::Value>) -> WorkflowMeta {
    let script = input_str(input, "script").unwrap_or("");
    WorkflowMeta {
        name: extract_js_meta_name(script)
            .or_else(|| input_str(input, "name").map(str::to_string))
            .unwrap_or_else(|| "workflow".to_string()),
        description: input_str(input, "description").unwrap_or("").to_string(),
        phases: extract_js_meta_phases(script),
    }
}

/// The first `<tag>…</tag>` value in `text`, untrimmed of inner markup.
fn tag_value(text: &str, tag: &str) -> Option<String> {
    extract_tagged(text, tag).into_iter().next()
}

fn tag_num<T: std::str::FromStr + Default>(text: &str, tag: &str) -> T {
    tag_value(text, tag)
        .and_then(|v| v.trim().parse::<T>().ok())
        .unwrap_or_default()
}

/// Parse a `<task-notification>` block. Returns None when `text` has no such block.
pub fn parse_task_notification(text: &str) -> Option<TaskNotification> {
    let block = tag_value(text, "task-notification")?;
    let usage = tag_value(&block, "usage").map(|u| TaskUsage {
        agent_count: tag_num(&u, "agent_count"),
        agents_done: tag_num(&u, "agents_done"),
        agents_error: tag_num(&u, "agents_error"),
        agents_skipped: tag_num(&u, "agents_skipped"),
        subagent_tokens: tag_num(&u, "subagent_tokens"),
        tool_uses: tag_num(&u, "tool_uses"),
        duration_ms: tag_num(&u, "duration_ms"),
    });
    Some(TaskNotification {
        task_id: tag_value(&block, "task-id").unwrap_or_default(),
        tool_use_id: tag_value(&block, "tool-use-id").unwrap_or_default(),
        status: tag_value(&block, "status").unwrap_or_default(),
        summary: tag_value(&block, "summary").unwrap_or_default(),
        result: tag_value(&block, "result").unwrap_or_default(),
        output_file: tag_value(&block, "output-file").unwrap_or_default(),
        usage,
    })
}

/// `text` with the `<task-notification>…</task-notification>` block removed. What's
/// left is whatever the harness wrote around it (usually nothing).
fn strip_task_notification(text: &str) -> String {
    let (Some(start), Some(end)) = (
        text.find("<task-notification>"),
        text.find("</task-notification>"),
    ) else {
        return text.to_string();
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..start]);
    out.push_str(&text[end + "</task-notification>".len()..]);
    out.trim().to_string()
}

fn input_str<'a>(input: Option<&'a serde_json::Value>, key: &str) -> Option<&'a str> {
    input.and_then(|i| i.get(key)).and_then(|v| v.as_str())
}

/// Classify a `tool_use` block as a background launch, returning the task if so.
fn background_task_from_tool_use(tool: &ToolUse) -> Option<BackgroundTask> {
    if tool.content_type != "tool_use" {
        return None;
    }
    let name = tool.name.as_deref().unwrap_or("");
    let run_in_background = tool
        .input
        .as_ref()
        .and_then(|i| i.get("run_in_background"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    if name == "Workflow" {
        let label = input_str(tool.input.as_ref(), "script")
            .and_then(extract_js_meta_name)
            .unwrap_or_else(|| "workflow".to_string());
        Some(BackgroundTask {
            kind: BackgroundKind::Workflow,
            label,
        })
    } else if run_in_background && name == "Bash" {
        let label = input_str(tool.input.as_ref(), "description")
            .or_else(|| input_str(tool.input.as_ref(), "command"))
            .map(|s| truncate_str(s, 50))
            .unwrap_or_else(|| "command".to_string());
        Some(BackgroundTask {
            kind: BackgroundKind::Bash,
            label,
        })
    } else if run_in_background {
        // Agent (the common case) or any other backgrounded tool.
        let label = input_str(tool.input.as_ref(), "description")
            .or_else(|| input_str(tool.input.as_ref(), "subagent_type"))
            .map(|s| truncate_str(s, 50))
            .unwrap_or_else(|| "agent".to_string());
        Some(BackgroundTask {
            kind: BackgroundKind::Agent,
            label,
        })
    } else {
        None
    }
}

/// Detect background tasks that are still running, given transcript entries in
/// chronological order. Pure (no IO) for testability.
pub fn detect_active_background_tasks(entries: &[JsonlEntry]) -> Vec<BackgroundTask> {
    use std::collections::HashSet;

    let mut launched: Vec<(String, BackgroundTask)> = Vec::new();
    let mut done: HashSet<String> = HashSet::new();

    for entry in entries {
        match entry.entry_type.as_str() {
            "assistant" => {
                let Some(blocks) = entry
                    .message
                    .as_ref()
                    .and_then(|m| m.content.as_ref())
                    .and_then(|c| c.as_array())
                else {
                    continue;
                };
                for block in blocks {
                    let Ok(tool) = serde_json::from_value::<ToolUse>(block.clone()) else {
                        continue;
                    };
                    if let (Some(id), Some(task)) =
                        (tool.id.clone(), background_task_from_tool_use(&tool))
                    {
                        launched.push((id, task));
                    }
                }
            }
            "user" => {
                let Some(content) = entry.message.as_ref().and_then(|m| m.content.as_ref()) else {
                    continue;
                };
                let text = content_search_text(content);
                if text.contains("<task-notification>") {
                    for id in extract_tagged(&text, "tool-use-id") {
                        done.insert(id);
                    }
                }
            }
            _ => {}
        }
    }

    launched
        .into_iter()
        .filter(|(id, _)| !done.contains(id))
        .map(|(_, task)| task)
        .collect()
}

/// One-line summary of in-flight background tasks (for status display).
/// The web page reads the prefix (`bg: ` / `agent: ` / `workflow: `, `N workflows`) to
/// label the row Shell / Agent / Workflow — `bgTask` in `web.html`. Change them together.
pub fn background_tasks_summary(tasks: &[BackgroundTask]) -> String {
    match tasks {
        [] => String::new(),
        [t] => match t.kind {
            BackgroundKind::Workflow => format!("workflow: {}", t.label),
            BackgroundKind::Agent => format!("agent: {}", t.label),
            BackgroundKind::Bash => format!("bg: {}", t.label),
        },
        many => {
            if many.iter().all(|t| t.kind == BackgroundKind::Workflow) {
                format!("{} workflows", many.len())
            } else {
                format!("{} background tasks", many.len())
            }
        }
    }
}

/// The run's transcript dir, named by the launch's tool_result stub:
/// `Workflow launched in background. Task ID: … \n Transcript dir: <path> \n Script file: …`.
/// This is the only place the runId appears while the workflow is still in flight —
/// the run record (`workflows/wf_<id>.json`) isn't written until it finishes.
fn transcript_dir_from_stub(body: &str) -> Option<String> {
    const KEY: &str = "Transcript dir:";
    let idx = body.find(KEY)?;
    let rest = &body[idx + KEY.len()..];
    // `body` may be a JSON-serialized block, so the line can end at an escaped
    // newline and carry a closing quote.
    let line = rest.lines().next()?;
    let line = line.split("\\n").next().unwrap_or(line);
    let dir = line.trim().trim_end_matches(['"', ',']).trim();
    (!dir.is_empty()).then(|| dir.to_string())
}

/// Agents spawned / finished for a workflow run, from its journal — one `started`
/// line per agent launched and one `result` line per agent that returned.
pub fn journal_progress(run_dir: &Path) -> Option<(u32, u32)> {
    let content = fs::read_to_string(run_dir.join("journal.jsonl")).ok()?;
    let (mut started, mut done) = (0, 0);
    for line in content.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match v.get("type").and_then(|t| t.as_str()) {
            Some("started") => started += 1,
            Some("result") => done += 1,
            _ => {}
        }
    }
    Some((started, done))
}

/// Background launches with no `<task-notification>` yet, enriched for display:
/// workflow name and phases from the script, launch time, and agent progress read
/// from the run's journal. Same launch/completion pairing as
/// [`detect_active_background_tasks`] — see that function for why it is windowing-safe.
pub fn detect_running_tasks(entries: &[JsonlEntry]) -> Vec<RunningTask> {
    use std::collections::{HashMap, HashSet};

    let mut launched: Vec<RunningTask> = Vec::new();
    let mut done: HashSet<String> = HashSet::new();
    let mut run_dirs: HashMap<String, String> = HashMap::new();

    for entry in entries {
        let Some(content) = entry.message.as_ref().and_then(|m| m.content.as_ref()) else {
            continue;
        };
        match entry.entry_type.as_str() {
            "assistant" => {
                let Some(blocks) = content.as_array() else {
                    continue;
                };
                for block in blocks {
                    let Ok(tool) = serde_json::from_value::<ToolUse>(block.clone()) else {
                        continue;
                    };
                    let (Some(id), Some(task)) =
                        (tool.id.clone(), background_task_from_tool_use(&tool))
                    else {
                        continue;
                    };
                    let input = tool.input.as_ref();
                    let (label, description, phases) = if task.kind == BackgroundKind::Workflow {
                        let meta = workflow_meta_from_input(input);
                        (meta.name, meta.description, meta.phases)
                    } else {
                        let desc = input_str(input, "description").unwrap_or("").to_string();
                        (task.label.clone(), desc, Vec::new())
                    };
                    launched.push(RunningTask {
                        tool_use_id: id,
                        kind: task.kind,
                        label,
                        description,
                        started_at: entry.timestamp.clone().unwrap_or_default(),
                        phases,
                        agents_started: None,
                        agents_done: None,
                    });
                }
            }
            "user" => {
                let text = content_search_text(content);
                if text.contains("<task-notification>") {
                    for id in extract_tagged(&text, "tool-use-id") {
                        done.insert(id);
                    }
                }
                let Some(blocks) = content.as_array() else {
                    continue;
                };
                for block in blocks {
                    if block.get("type").and_then(|t| t.as_str()) != Some("tool_result") {
                        continue;
                    }
                    let Some(id) = block.get("tool_use_id").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let body = block
                        .get("content")
                        .map(content_search_text)
                        .unwrap_or_default();
                    if let Some(dir) = transcript_dir_from_stub(&body) {
                        run_dirs.insert(id.to_string(), dir);
                    }
                }
            }
            _ => {}
        }
    }

    launched.retain(|t| !done.contains(&t.tool_use_id));
    for task in &mut launched {
        if let Some(dir) = run_dirs.get(&task.tool_use_id) {
            if let Some((started, finished)) = journal_progress(Path::new(dir)) {
                task.agents_started = Some(started);
                task.agents_done = Some(finished);
            }
        }
    }
    launched
}

/// Read the transcript tail and return in-flight background launches for display.
pub fn get_running_tasks_for(cwd: &str, session_id: Option<&str>) -> Vec<RunningTask> {
    let Some(path) = resolve_jsonl_path(cwd, session_id) else {
        return Vec::new();
    };
    // Same bounded tail as the status detection: a running launch is near the end by
    // definition, and this runs on every 2s chat poll.
    let lines = read_tail_lines(&path, 256 * 1024);
    let entries: Vec<JsonlEntry> = lines
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    detect_running_tasks(&entries)
}

/// Read the transcript tail and return in-flight background tasks for a conversation.
/// Resolves the jsonl by `session_id` when known, else the latest jsonl for `cwd`.
pub fn get_active_background_tasks_for(cwd: &str, session_id: Option<&str>) -> Vec<BackgroundTask> {
    let Some(path) = resolve_jsonl_path(cwd, session_id) else {
        return Vec::new();
    };
    // A running task's launch sits at the tail (main thread idle after it), so a
    // bounded byte-tail is sufficient and avoids reading huge transcripts in full.
    let lines = read_tail_lines(&path, 256 * 1024);
    if lines.is_empty() {
        return Vec::new();
    }
    let entries: Vec<JsonlEntry> = lines
        .iter()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    detect_active_background_tasks(&entries)
}

/// Convenience: a status summary string if a conversation has in-flight background
/// work, else `None`. Used to override an otherwise-idle status with a busy one.
pub fn background_running_summary(cwd: &str, session_id: Option<&str>) -> Option<String> {
    let tasks = get_active_background_tasks_for(cwd, session_id);
    if tasks.is_empty() {
        None
    } else {
        Some(background_tasks_summary(&tasks))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_entry(json: &str) -> JsonlEntry {
        serde_json::from_str(json).expect("Failed to parse test JSON")
    }

    /// Lines that are cut, not text, or no message cost only themselves, and what is kept of
    /// a tool call is what a list shows.
    #[test]
    fn the_tail_of_a_transcript_as_messages() {
        let path = std::env::temp_dir().join(format!("hive-tail-{}.jsonl", std::process::id()));
        let say = |t: &str| {
            format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{t}"}}]}}}}"#
            )
        };
        let call = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Bash","input":{"command":"ls -la","description":"List"}}]}}"#;
        let mut bytes = [say("first"), say("second"), call.into()]
            .join("\n")
            .into_bytes();
        bytes.extend(b"\n\xff\xfe\n");
        bytes.extend((say("third") + "\n").bytes());
        fs::write(&path, &bytes).unwrap();
        let texts = |max: u64| {
            let (m, whole) = read_tail_messages(&path, max).unwrap();
            (m.iter().map(|m| m.text.clone()).collect::<Vec<_>>(), whole)
        };
        assert_eq!(
            texts(u64::MAX),
            (
                vec![
                    "first".into(),
                    "second".into(),
                    String::new(),
                    "third".into()
                ],
                true
            )
        );
        let cut = bytes.len() as u64 - 10;
        assert_eq!(
            texts(cut),
            (vec!["second".into(), String::new(), "third".into()], false)
        );
        let (m, _) = read_tail_messages(&path, u64::MAX).unwrap();
        assert!(m[2].tools[0].detail.is_empty() && !m[2].tools[0].summary.is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn artifact_publish_card_takes_link_and_version_from_its_result() {
        let lines: Vec<String> = [
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Artifact","input":{"type_url":"https://claude.ai/artifact/TYPE1","title":"screens"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"Created a new Artifact at https://claude.ai/artifact/NEW1 (version 17-a) from the Artifact type https://claude.ai/artifact/TYPE1"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Artifact","input":{"url":"https://claude.ai/artifact/NEW1","file_path":"/tmp/x/page.html"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":[{"type":"text","text":"Updated the Artifact at https://claude.ai/artifact/NEW1 (Version 8, version id 1-c) with /tmp/x/page.html"}]}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t3","name":"Artifact","input":{"action":"read","url":"https://claude.ai/artifact/NEW1"}}]}}"#,
        ]
        .iter()
        .map(|l| l.to_string())
        .collect();
        let msgs = extract_conversation_messages(&lines, 50);
        let tools: Vec<&ToolSummary> = msgs.iter().flat_map(|m| &m.tools).collect();
        // A create has no link in its input: it comes from the result, never the type's.
        assert_eq!(tools[0].summary, "Publish · screens · created");
        assert_eq!(
            tools[0].url.as_deref(),
            Some("https://claude.ai/artifact/NEW1")
        );
        assert_eq!(tools[1].summary, "Publish · page.html · version 8");
        assert_eq!(
            tools[1].url.as_deref(),
            Some("https://claude.ai/artifact/NEW1")
        );
        assert_eq!(tools[2].summary, "read");
    }

    #[test]
    fn a_plain_page_publish_is_recognised() {
        let (url, outcome) = artifact_outcome(
            "Published /tmp/p.html at https://claude.ai/artifact/BDj8uw3U1a (Version 2, version id 1-a) Icon: \"flask\".",
        );
        assert_eq!(
            url.as_deref(),
            Some("https://claude.ai/artifact/BDj8uw3U1a")
        );
        assert_eq!(outcome.as_deref(), Some("version 2"));
        // A file named after a link is not the artifact's link.
        assert_eq!(
            artifact_outcome("Published /tmp/x at https://evil.example/artifact/a").0,
            None
        );
        assert_eq!(
            artifact_outcome(
                "Refused: the live version at https://claude.ai/artifact/abc is newer"
            )
            .0,
            None
        );
    }

    #[test]
    fn artifact_url_accepts_only_the_claude_ai_shape() {
        assert_eq!(artifact_url("javascript:alert(1)"), None);
        assert_eq!(artifact_url("https://evil.example/artifact/x"), None);
        assert_eq!(
            artifact_url("at https://claude.ai/artifact/Ab9\"><script>").as_deref(),
            Some("https://claude.ai/artifact/Ab9")
        );
    }

    #[test]
    fn test_cwd_to_claude_projects_path() {
        let path = cwd_to_claude_projects_path("/Users/test/project");
        let path_str = path.to_string_lossy();
        assert!(path_str.ends_with("-Users-test-project"));
        assert!(path_str.contains(".claude/projects"));
    }

    #[test]
    fn test_candidate_projects_paths_filters_nonexistent() {
        // With a cwd that definitely has no conversation history, we should get zero candidates
        // (the primary path doesn't exist either). This verifies the .exists() filter works.
        let paths = candidate_projects_paths("/definitely/does/not/exist/42");
        assert!(paths.is_empty(), "expected no candidates, got: {:?}", paths);
    }

    #[test]
    fn test_scan_returns_session_ids() {
        let dir = std::env::temp_dir().join(format!("hive-scan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("11111111-aaaa.jsonl"), "{}").unwrap();
        std::fs::write(dir.join("22222222-bbbb.jsonl"), "{}").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignore me").unwrap();

        let ids = scan_conversation_ids_in(std::slice::from_ref(&dir));
        std::fs::remove_dir_all(&dir).ok();

        // Only the two .jsonl basenames, sorted; the .txt file is ignored.
        assert_eq!(
            ids,
            vec!["11111111-aaaa".to_string(), "22222222-bbbb".to_string()]
        );
    }

    #[test]
    fn test_scan_disk_sessions_reads_cwd_and_mtime() {
        let dir = std::env::temp_dir().join(format!("hive-disk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("abc-123.jsonl"),
            "{\"type\":\"custom-title\",\"customTitle\":\"My Task\"}\n{\"type\":\"user\",\"cwd\":\"/home/u/hive\"}\n",
        )
        .unwrap();

        let sessions = scan_disk_conversations_in(std::slice::from_ref(&dir));
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "abc-123");
        assert_eq!(sessions[0].cwd.as_deref(), Some("/home/u/hive"));
        assert_eq!(sessions[0].title.as_deref(), Some("My Task"));
        // Nothing in it is timestamped: the mtime is the fallback, and marked as one.
        assert!(sessions[0].last_activity().is_some());
        assert_eq!(sessions[0].last_activity(), sessions[0].mtime.as_deref());
        assert!(sessions[0].last_entry.is_none());
    }

    #[test]
    fn only_a_transcript_whose_every_entry_is_sdk_cli_is_headless() {
        let dir = std::env::temp_dir().join(format!("hive-headless-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let read = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            read_conversation_meta_full(&path)
        };
        // As measured: two metadata lines with no entrypoint, then `sdk-cli` entries.
        let pre = "{\"type\":\"api-request-route\"}\n{\"type\":\"queue-operation\"}\n";
        let sdk = "{\"type\":\"user\",\"cwd\":\"/tmp/k\",\"entrypoint\":\"sdk-cli\"}\n";
        let cli = "{\"type\":\"user\",\"cwd\":\"/tmp/k\",\"entrypoint\":\"cli\"}\n";
        let unmarked = "{\"type\":\"user\",\"cwd\":\"/tmp/k\"}\n";
        let unknown = "{\"type\":\"user\",\"cwd\":\"/tmp/k\",\"entrypoint\":\"desktop\"}\n";

        let headless = read("sdk.jsonl", &format!("{pre}{sdk}{sdk}"));
        assert!(headless.headless);
        assert_eq!(headless.cwd.as_deref(), Some("/tmp/k"));

        assert!(!read("cli.jsonl", &format!("{pre}{cli}{cli}")).headless);
        assert!(!read("unmarked.jsonl", &format!("{pre}{unmarked}")).headless);
        assert!(!read("unknown.jsonl", &format!("{sdk}{unknown}")).headless);
        // `claude --resume <id> -p` appended to an interactive conversation…
        assert!(!read("mixed.jsonl", &format!("{cli}{sdk}{sdk}")).headless);
        // …and a headless run picked up interactively, far past the head window.
        let late = format!("{}{cli}", sdk.repeat(200));
        assert!(!read("late.jsonl", &late).headless);
        // The same, in a file larger than the 64KB tail, where the seek lands inside a
        // multibyte character: the tail must survive that.
        let wide = "{\"type\":\"user\",\"entrypoint\":\"sdk-cli\",\"t\":\"ééééé\"}\n";
        for pad in 0..2 {
            let body = format!("{sdk}{}{}{cli}", "x".repeat(pad), wide.repeat(3000));
            assert!(body.len() > 65_536 + 1024);
            assert!(!read("wide.jsonl", &body).headless, "pad {pad}");
        }
        // KNOWN LIMIT: an interactive stretch only between the head (about 40 lines)
        // and the last 64KB is not seen.
        let middle = format!("{}{cli}{}", sdk.repeat(50), sdk.repeat(2000));
        assert!(read("middle.jsonl", &middle).headless);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_read_conversation_meta_finds_late_title() {
        // A rename deep in a long conversation lands past the 40-line head window;
        // the tail scan must still pick it up (the "Market watcher" bug).
        let dir = std::env::temp_dir().join(format!("hive-latetitle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("late.jsonl");
        let mut body = String::new();
        for _ in 0..60 {
            body.push_str("{\"type\":\"user\",\"cwd\":\"/home/u/eve\"}\n");
        }
        body.push_str("{\"type\":\"custom-title\",\"customTitle\":\"Market watcher\"}\n");
        std::fs::write(&path, body).unwrap();

        let (cwd, title) = read_conversation_meta(&path);
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(cwd.as_deref(), Some("/home/u/eve"));
        assert_eq!(title.as_deref(), Some("Market watcher"));
    }

    #[test]
    fn test_read_conversation_meta_looks_past_a_metadata_preamble() {
        // A transcript can open with dozens of `file-history-snapshot` entries before the
        // first one carrying a cwd. Observed in the wild: the first cwd on line 45, behind
        // 35 snapshot entries — the old 40-line head window stopped just short, so the
        // conversation scanned as cwd-less and became unplaceable AND unrecoverable.
        let dir = std::env::temp_dir().join(format!("hive-preamble-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("preamble.jsonl");
        let mut body = String::new();
        body.push_str("{\"type\":\"ai-title\",\"aiTitle\":\"Claude code artifact review\"}\n");
        for _ in 0..44 {
            body.push_str("{\"type\":\"file-history-snapshot\",\"snapshot\":{}}\n");
        }
        body.push_str("{\"type\":\"user\",\"cwd\":\"/home/u/wt/live-avatar/voice-agent\"}\n");
        std::fs::write(&path, body).unwrap();

        let (cwd, title) = read_conversation_meta(&path);
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(
            cwd.as_deref(),
            Some("/home/u/wt/live-avatar/voice-agent"),
            "cwd must be found behind the preamble"
        );
        assert_eq!(title.as_deref(), Some("Claude code artifact review"));
    }

    /// The same preamble, past the byte budget too: a fork of a long conversation opened
    /// with 22 snapshots of 17KB, its first cwd 384KB in, and no reopen could place it.
    #[test]
    fn the_cwd_is_found_behind_a_preamble_larger_than_the_head_budget() {
        let dir = std::env::temp_dir().join(format!("hive-bigpreamble-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fork.jsonl");
        let snapshot = format!(
            "{{\"type\":\"file-history-snapshot\",\"snapshot\":\"{}\"}}\n",
            "x".repeat(17 * 1024)
        );
        let mut body = String::from("{\"type\":\"custom-title\",\"customTitle\":\"Summary\"}\n");
        body.push_str(&snapshot.repeat(22));
        assert!(body.len() > 256 * 1024);
        body.push_str("{\"type\":\"system\",\"cwd\":\"/home/u/wt/music/feat/audits\"}\n");
        // Far enough that the tail read can't be what finds the title.
        body.push_str(&snapshot.repeat(10));
        std::fs::write(&path, body).unwrap();

        let (cwd, title) = read_conversation_meta(&path);
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(cwd.as_deref(), Some("/home/u/wt/music/feat/audits"));
        assert_eq!(title.as_deref(), Some("Summary"));
    }

    #[test]
    fn test_read_conversation_meta_reads_a_line_larger_than_the_head_budget() {
        // A single entry can dwarf the whole head budget — a pasted file, a big tool
        // result. Observed: a transcript whose line 4 is 576KB against a 256KB budget,
        // and that line is the first one carrying a cwd. Spending the budget *before*
        // reading skipped it whole, so the conversation scanned as cwd-less: unplaceable
        // under "(unassigned)" and unrecoverable. The budget must bound how far the scan
        // CONTINUES, never which lines it looks at.
        let dir = std::env::temp_dir().join(format!("hive-bigline-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bigline.jsonl");

        let filler = "x".repeat(600 * 1024); // comfortably over the 256KB head budget
        let mut body = String::new();
        body.push_str("{\"type\":\"mode\",\"mode\":\"normal\"}\n");
        body.push_str(&format!(
            "{{\"type\":\"user\",\"cwd\":\"/home/u/projects/media\",\"pasted\":\"{filler}\"}}\n"
        ));
        body.push_str("{\"type\":\"ai-title\",\"aiTitle\":\"Message routing\"}\n");
        std::fs::write(&path, body).unwrap();

        let (cwd, title) = read_conversation_meta(&path);
        std::fs::remove_dir_all(&dir).ok();

        assert_eq!(
            cwd.as_deref(),
            Some("/home/u/projects/media"),
            "an oversized line must still be parsed, not skipped"
        );
        // The tail scan picks the title up even though the head budget ran out on the
        // big line, which is exactly the division of labour the two passes are for.
        assert_eq!(title.as_deref(), Some("Message routing"));
    }

    #[test]
    fn one_transcript_is_read_past_bad_bytes_and_a_missing_one_is_an_error() {
        let dir = std::env::temp_dir().join(format!("hive-read-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.jsonl");
        let line = |t: &str| format!(r#"{{"type":"user","message":{{"content":"{t}"}}}}"#);
        let mut bytes = line("one").into_bytes();
        bytes.extend(b"\n\xff\xfe\n");
        bytes.extend(line("two").into_bytes());
        fs::write(&file, bytes).unwrap();
        let texts: Vec<String> = read_conversation_messages(&file)
            .unwrap()
            .into_iter()
            .map(|m| m.text)
            .collect();
        assert_eq!(texts, ["one", "two"]);
        assert!(read_conversation_messages(&dir.join("none.jsonl")).is_err());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn of_two_copies_the_one_used_last_is_the_conversation() {
        let root = std::env::temp_dir().join(format!("hive-copies-{}", std::process::id()));
        let dirs: Vec<PathBuf> = [".claude", ".claude-work"]
            .iter()
            .map(|p| root.join(p).join("projects/x"))
            .collect();
        let write = |dir: &PathBuf, day: u32| {
            fs::create_dir_all(dir).unwrap();
            let line = format!(
                r#"{{"type":"user","cwd":"/x","timestamp":"2026-01-0{day}T00:00:00Z","message":{{"content":"hi"}}}}"#
            );
            fs::write(dir.join("a.jsonl"), line).unwrap();
        };
        for (first, second, want) in [(2, 1, &dirs[0]), (1, 2, &dirs[1])] {
            write(&dirs[0], first);
            write(&dirs[1], second);
            let (path, _) = latest_transcript_in(&dirs, "a").unwrap();
            assert_eq!(path.parent().unwrap(), want);
        }
        assert!(latest_transcript_in(&dirs, "b").is_none());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn test_scan_captures_auth_profile_config_dir() {
        let base = std::env::temp_dir().join(format!("hive-cfg-{}", std::process::id()));
        // Alt profile: <base>/.claude-work/projects/<slug>/<id>.jsonl
        let work_slug = base.join(".claude-work").join("projects").join("slugw");
        std::fs::create_dir_all(&work_slug).unwrap();
        std::fs::write(
            work_slug.join("w1.jsonl"),
            "{\"type\":\"user\",\"cwd\":\"/x\"}\n",
        )
        .unwrap();
        // Default profile: <base>/.claude/projects/<slug>/<id>.jsonl
        let def_slug = base.join(".claude").join("projects").join("slugd");
        std::fs::create_dir_all(&def_slug).unwrap();
        std::fs::write(
            def_slug.join("d1.jsonl"),
            "{\"type\":\"user\",\"cwd\":\"/y\"}\n",
        )
        .unwrap();

        let work = scan_disk_conversations_in(std::slice::from_ref(&work_slug));
        let def = scan_disk_conversations_in(std::slice::from_ref(&def_slug));
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(work.len(), 1);
        assert_eq!(
            work[0].config_dir.as_deref(),
            Some(base.join(".claude-work").to_string_lossy().as_ref())
        );
        assert_eq!(def.len(), 1);
        assert_eq!(def[0].config_dir, None); // default profile → no CLAUDE_CONFIG_DIR
    }

    #[test]
    fn test_parse_task_notification_reads_usage_and_ignores_prose() {
        let text = "<task-notification>\n<task-id>w1</task-id>\n<tool-use-id>toolu_a</tool-use-id>\
            \n<status>completed</status>\n<summary>Dynamic workflow \"Ship it\" completed</summary>\
            \n<result>{\"a\":1}</result>\n<usage><agent_count>5</agent_count><agents_done>4</agents_done>\
            <agents_error>1</agents_error><subagent_tokens>1274902</subagent_tokens>\
            <tool_uses>598</tool_uses><duration_ms>10327450</duration_ms></usage>\n</task-notification>";
        let n = parse_task_notification(text).expect("parses");
        assert_eq!(n.tool_use_id, "toolu_a");
        assert_eq!(n.status, "completed");
        assert_eq!(n.result, "{\"a\":1}");
        let u = n.usage.expect("usage block");
        assert_eq!(u.agent_count, 5);
        // Reported "completed" with a dead agent inside — the number with no other surface.
        assert_eq!(u.agents_error, 1);
        assert_eq!(u.subagent_tokens, 1_274_902);
        assert_eq!(u.duration_ms, 10_327_450);
        assert!(
            strip_task_notification(text).is_empty(),
            "markup leaves the bubble"
        );

        // A skill's instructions that merely *mention* the tag must not be mistaken for
        // one (the corpus has such a message): no closing tag, so nothing parses and
        // nothing is stripped.
        let prose = "the harness injects a <task-notification> when the task finishes";
        assert!(parse_task_notification(prose).is_none());
        assert_eq!(strip_task_notification(prose), prose);
    }

    #[test]
    fn test_detect_running_tasks_until_the_notification_arrives() {
        let launch = r#"{"type":"assistant","timestamp":"2026-08-14T01:00:00Z","message":{"content":[{"type":"tool_use","id":"toolu_wf1","name":"Workflow","input":{"description":"Sweep the rewrite","script":"export const meta = {\n  name: 'spa-sweep',\n  phases: [{ title: 'Build', detail: 'do it' }, { title: 'Review' }],\n}\n"}}]}}"#;
        // The launch's tool_result stub is the only place the run dir appears while the
        // workflow is in flight — the run record isn't written until it finishes.
        let stub = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_wf1","content":"Workflow launched in background. Task ID: w1\nTranscript dir: /tmp/hive-no-such-run\nScript file: /tmp/x.js"}]}}"#;
        let notif = r#"{"type":"user","message":{"content":"<task-notification><tool-use-id>toolu_wf1</tool-use-id><status>completed</status></task-notification>"}}"#;

        let running = detect_running_tasks(&[parse_entry(launch), parse_entry(stub)]);
        assert_eq!(running.len(), 1);
        let t = &running[0];
        assert_eq!(t.label, "spa-sweep", "name comes from the script's meta");
        assert_eq!(t.description, "Sweep the rewrite");
        assert_eq!(
            t.started_at, "2026-08-14T01:00:00Z",
            "the client's elapsed clock"
        );
        let titles: Vec<&str> = t.phases.iter().map(|p| p.title.as_str()).collect();
        assert_eq!(titles, ["Build", "Review"]);
        assert_eq!(t.phases[0].detail, "do it");
        assert_eq!(t.phases[1].detail, "", "a phase without a detail gets none");
        assert!(
            t.agents_started.is_none(),
            "no journal on disk → no agent counts"
        );

        let after =
            detect_running_tasks(&[parse_entry(launch), parse_entry(stub), parse_entry(notif)]);
        assert!(after.is_empty(), "a notified launch is no longer running");
    }

    #[test]
    fn test_journal_progress_counts_spawned_and_returned() {
        let dir = std::env::temp_dir().join(format!("hive-journal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("journal.jsonl"),
            "{\"type\":\"started\",\"agentId\":\"a1\"}\n\
             {\"type\":\"started\",\"agentId\":\"a2\"}\n\
             {\"type\":\"result\",\"agentId\":\"a1\",\"result\":{}}\n",
        )
        .unwrap();
        let got = journal_progress(&dir);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(got, Some((2, 1)), "2 spawned, 1 returned → 1 still running");
    }

    #[test]
    fn test_find_jsonl_by_session_id_in_survives_cwd_drift() {
        // The transcript is filed under the dir Claude was LAUNCHED in. When the agent cd's
        // into a subdir, the cwd-derived slug points at a sibling that holds no transcript —
        // but Claude does create a same-named *directory* there for its own sidecars, so the
        // lookup must insist on a file. (The `experiment-crisis-colombia` blank-page bug.)
        let base = std::env::temp_dir().join(format!("hive-drift-{}", std::process::id()));
        let launch = base.join(".claude").join("projects").join("-w-proj");
        let drifted = base.join(".claude").join("projects").join("-w-proj-sub");
        std::fs::create_dir_all(&launch).unwrap();
        std::fs::create_dir_all(drifted.join("conv-1.jsonl")).unwrap(); // a DIRECTORY
        std::fs::write(
            launch.join("conv-1.jsonl"),
            "{\"type\":\"user\",\"cwd\":\"/w/proj\"}\n",
        )
        .unwrap();

        // Drifted dir first: the id must still resolve to the real transcript behind it.
        let dirs = vec![drifted.clone(), launch.clone()];
        let found = find_jsonl_by_session_id_in(&dirs, "conv-1");
        let missing = find_jsonl_by_session_id_in(&dirs, "conv-2");
        std::fs::remove_dir_all(&base).ok();

        assert_eq!(found, Some(launch.join("conv-1.jsonl")));
        // A known id that isn't on disk resolves to nothing — it never substitutes the
        // neighbouring transcript, which is how the wrong conversation would get served.
        assert_eq!(missing, None);
    }

    #[test]
    fn test_ai_title_fallback_and_custom_precedence() {
        let dir = std::env::temp_dir().join(format!("hive-aititle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // Only an ai-title → used as the fallback.
        let ai_only = dir.join("ai.jsonl");
        std::fs::write(
            &ai_only,
            "{\"type\":\"user\",\"cwd\":\"/x\"}\n{\"type\":\"ai-title\",\"aiTitle\":\"Repo structure\"}\n",
        )
        .unwrap();
        assert_eq!(
            read_conversation_meta(&ai_only).1.as_deref(),
            Some("Repo structure")
        );

        // Both present → the user's custom title wins.
        let both = dir.join("both.jsonl");
        std::fs::write(
            &both,
            "{\"type\":\"ai-title\",\"aiTitle\":\"Auto name\"}\n{\"type\":\"custom-title\",\"customTitle\":\"My name\"}\n",
        )
        .unwrap();
        assert_eq!(read_conversation_meta(&both).1.as_deref(), Some("My name"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_waiting_status_stop_hook() {
        let progress =
            r#"{"type":"progress","data":{"hookEvent":"Stop"},"timestamp":"2026-01-29T10:00:00Z"}"#;
        let entries = vec![parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(matches!(status, ClaudeStatus::Waiting));
    }

    #[test]
    fn test_idle_inferred_from_trailing_assistant_text() {
        // Current native transcripts have no `progress` entries. An assistant message
        // ending in a text block means the turn finished → Waiting.
        let user = r#"{"type":"user","message":{"content":"do the thing"},"timestamp":"2026-01-29T10:00:00Z"}"#;
        let thinking =
            r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hmm"}]}}"#;
        let text = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"All done."}]},"timestamp":"2026-01-29T10:00:05Z"}"#;
        let system = r#"{"type":"system","timestamp":"2026-01-29T10:00:06Z"}"#;
        let entries = vec![
            parse_entry(user),
            parse_entry(thinking),
            parse_entry(text),
            parse_entry(system),
        ];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(
            matches!(status, ClaudeStatus::Waiting),
            "expected Waiting, got {:?}",
            status
        );
    }

    #[test]
    fn test_working_inferred_from_trailing_tool_use() {
        // No progress entries; last assistant block is a tool_use → still working.
        let text = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Let me check."}]}}"#;
        let tool = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#;
        let entries = vec![parse_entry(text), parse_entry(tool)];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(
            matches!(status, ClaudeStatus::Unknown),
            "expected Unknown/working, got {:?}",
            status
        );
    }

    #[test]
    fn test_working_inferred_from_trailing_user_message() {
        // No progress entries; last conversational message is a user/tool_result → working.
        let text = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;
        let user = r#"{"type":"user","message":{"content":"next request"}}"#;
        let entries = vec![parse_entry(text), parse_entry(user)];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(
            matches!(status, ClaudeStatus::Unknown),
            "expected Unknown/working, got {:?}",
            status
        );
    }

    #[test]
    fn test_needs_permission_bash() {
        let assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"pnpm exec prettier --write file.json","description":"Format JSON files"}}]}}"#;
        let progress =
            r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:Bash"}}"#;
        let entries = vec![parse_entry(assistant), parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        match status {
            ClaudeStatus::NeedsPermission(cmd, desc) => {
                assert!(cmd.contains("Bash:"));
                assert!(cmd.contains("prettier"));
                assert_eq!(desc, Some("Format JSON files".to_string()));
            }
            _ => panic!("Expected NeedsPermission, got {:?}", status),
        }
    }

    #[test]
    fn test_edit_approval_write() {
        let assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{"file_path":"/Users/test/project/test_file.txt","content":"test"}}]}}"#;
        let progress = r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:Write"}}"#;
        let entries = vec![parse_entry(assistant), parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        match status {
            ClaudeStatus::EditApproval(file) => {
                assert_eq!(file, "test_file.txt");
            }
            _ => panic!("Expected EditApproval, got {:?}", status),
        }
    }

    #[test]
    fn test_edit_approval_edit() {
        let assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"/path/to/main.rs","old_string":"foo","new_string":"bar"}}]}}"#;
        let progress =
            r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:Edit"}}"#;
        let entries = vec![parse_entry(assistant), parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        match status {
            ClaudeStatus::EditApproval(file) => {
                assert_eq!(file, "main.rs");
            }
            _ => panic!("Expected EditApproval, got {:?}", status),
        }
    }

    #[test]
    fn test_plan_review() {
        let assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"ExitPlanMode","input":{}}]}}"#;
        let progress = r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:ExitPlanMode"}}"#;
        let entries = vec![parse_entry(assistant), parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(matches!(status, ClaudeStatus::PlanReview));
    }

    #[test]
    fn an_open_plan_or_question_is_named_without_any_hook_entry() {
        let call = |name: &str| {
            parse_entry(&format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t","name":"{name}","input":{{}}}}]}}}}"#
            ))
        };
        let result = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}}"#;
        let status = |e: &[JsonlEntry]| parse_status_from_entries(e).0;
        assert!(matches!(
            status(&[call("ExitPlanMode")]),
            ClaudeStatus::PlanReview
        ));
        assert!(matches!(
            status(&[call("AskUserQuestion")]),
            ClaudeStatus::QuestionAsked
        ));
        assert!(matches!(status(&[call("Bash")]), ClaudeStatus::Unknown));
        // Answered.
        let done = [call("ExitPlanMode"), parse_entry(result)];
        assert!(matches!(status(&done), ClaudeStatus::Unknown));
    }

    #[test]
    fn test_question_asked() {
        let assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"AskUserQuestion","input":{"questions":[]}}]}}"#;
        let progress = r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:AskUserQuestion"}}"#;
        let entries = vec![parse_entry(assistant), parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(matches!(status, ClaudeStatus::QuestionAsked));
    }

    #[test]
    fn test_working_state_post_tool() {
        let progress = r#"{"type":"progress","data":{"hookEvent":"PostToolUse"}}"#;
        let entries = vec![parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(matches!(status, ClaudeStatus::Unknown));
    }

    #[test]
    fn test_no_progress_trailing_text_is_waiting() {
        // Without progress entries, a trailing assistant text block means the turn
        // finished and Claude is idle → Waiting (current native transcript format).
        let assistant =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hello"}]}}"#;
        let entries = vec![parse_entry(assistant)];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(matches!(status, ClaudeStatus::Waiting));
    }

    #[test]
    fn test_task_tool_needs_permission() {
        let assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Task","input":{"command":"run tests","description":"Run test suite"}}]}}"#;
        let progress =
            r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:Task"}}"#;
        let entries = vec![parse_entry(assistant), parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        match status {
            ClaudeStatus::NeedsPermission(cmd, desc) => {
                assert!(cmd.contains("Bash:"));
                assert_eq!(desc, Some("Run test suite".to_string()));
            }
            _ => panic!("Expected NeedsPermission, got {:?}", status),
        }
    }

    #[test]
    fn test_other_tool_needs_permission() {
        let assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"WebFetch","input":{"url":"https://example.com"}}]}}"#;
        let progress = r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:WebFetch"}}"#;
        let entries = vec![parse_entry(assistant), parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        match status {
            ClaudeStatus::NeedsPermission(cmd, _) => {
                assert!(cmd.contains("WebFetch:"));
            }
            _ => panic!("Expected NeedsPermission, got {:?}", status),
        }
    }

    #[test]
    fn test_timestamp_parsing() {
        let progress =
            r#"{"type":"progress","data":{"hookEvent":"Stop"},"timestamp":"2026-01-29T10:30:45Z"}"#;
        let entries = vec![parse_entry(progress)];
        let (_, timestamp) = parse_status_from_entries(&entries);
        assert!(timestamp.is_some());
        let ts = timestamp.unwrap();
        assert_eq!(ts.format("%Y-%m-%d").to_string(), "2026-01-29");
    }

    #[test]
    fn test_empty_entries() {
        let entries: Vec<JsonlEntry> = vec![];
        let (status, timestamp) = parse_status_from_entries(&entries);
        assert!(matches!(status, ClaudeStatus::Unknown));
        assert!(timestamp.is_none());
    }

    #[test]
    fn test_auto_approved_read_shows_working() {
        let assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/some/file.txt"}}]}}"#;
        let progress =
            r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:Read"}}"#;
        let entries = vec![parse_entry(assistant), parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(matches!(status, ClaudeStatus::Unknown));
    }

    #[test]
    fn test_auto_approved_grep_shows_working() {
        let progress =
            r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:Grep"}}"#;
        let entries = vec![parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(matches!(status, ClaudeStatus::Unknown));
    }

    #[test]
    fn test_hookname_prevents_false_edit_approval() {
        let old_assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{"file_path":"/old/file.txt"}}]}}"#;
        let progress =
            r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:Read"}}"#;
        let entries = vec![parse_entry(old_assistant), parse_entry(progress)];
        let (status, _) = parse_status_from_entries(&entries);
        assert!(matches!(status, ClaudeStatus::Unknown));
    }

    #[test]
    fn test_extract_conversation_messages_basic() {
        let lines = vec![
            r#"{"type":"user","message":{"content":[{"type":"text","text":"Hello"}]}}"#.to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hi there!"}]}}"#.to_string(),
            r#"{"type":"progress","data":{"hookEvent":"Stop"}}"#.to_string(),
            r#"{"type":"user","message":{"content":[{"type":"text","text":"Do something"}]}}"#.to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."},{"type":"tool_use","name":"Write","input":{"file_path":"/path/to/file.txt","content":"hello"}}]}}"#.to_string(),
        ];
        let msgs = extract_conversation_messages(&lines, 50);
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].text, "Hello");
        assert_eq!(msgs[1].role, "assistant");
        assert_eq!(msgs[1].text, "Hi there!");
        assert_eq!(msgs[2].role, "user");
        assert_eq!(msgs[3].role, "assistant");
        assert_eq!(msgs[3].text, "Done.");
        assert_eq!(msgs[3].tools.len(), 1);
        assert_eq!(msgs[3].tools[0].name, "Write");
        assert_eq!(msgs[3].tools[0].summary, "file.txt");
    }

    #[test]
    fn test_extract_conversation_messages_max_limit() {
        let lines = vec![
            r#"{"type":"user","message":{"content":[{"type":"text","text":"First"}]}}"#.to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reply 1"}]}}"#
                .to_string(),
            r#"{"type":"user","message":{"content":[{"type":"text","text":"Second"}]}}"#
                .to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reply 2"}]}}"#
                .to_string(),
        ];
        let msgs = extract_conversation_messages(&lines, 2);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[0].text, "Second");
        assert_eq!(msgs[1].role, "assistant");
        assert_eq!(msgs[1].text, "Reply 2");
    }

    #[test]
    fn test_extract_conversation_tool_only_assistant() {
        let lines = vec![
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test","description":"Run tests"}}]}}"#.to_string(),
        ];
        let msgs = extract_conversation_messages(&lines, 50);
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].text.is_empty());
        assert_eq!(msgs[0].tools.len(), 1);
        assert_eq!(msgs[0].tools[0].name, "Bash");
        assert_eq!(msgs[0].tools[0].summary, "Run tests");
        assert_eq!(msgs[0].tools[0].detail, "cargo test");
    }

    #[test]
    fn test_extract_conversation_bash_no_description() {
        let lines = vec![
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"ls -la /tmp"}}]}}"#.to_string(),
        ];
        let msgs = extract_conversation_messages(&lines, 50);
        assert_eq!(msgs[0].tools[0].summary, "ls -la /tmp");
    }

    // --- background task detection ---

    fn lines_to_entries(lines: &[&str]) -> Vec<JsonlEntry> {
        lines.iter().map(|l| parse_entry(l)).collect()
    }

    #[test]
    fn test_background_workflow_running() {
        let launch = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_wf1","name":"Workflow","input":{"script":"export const meta = {\n  name: 'audit-flows',\n}\n"}}]}}"#;
        let stop = r#"{"type":"user","message":{"content":"Workflow launched in background. Task ID: w5fpwhv2l\nSummary: audit"}}"#;
        let entries = lines_to_entries(&[launch, stop]);
        let tasks = detect_active_background_tasks(&entries);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].kind, BackgroundKind::Workflow);
        assert_eq!(tasks[0].label, "audit-flows");
        assert_eq!(background_tasks_summary(&tasks), "workflow: audit-flows");
    }

    #[test]
    fn test_background_workflow_completed_not_flagged() {
        let launch = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_wf1","name":"Workflow","input":{"script":"name: 'audit'"}}]}}"#;
        let notif = r#"{"type":"user","message":{"content":"<task-notification>\n<task-id>w5fpwhv2l</task-id>\n<tool-use-id>toolu_wf1</tool-use-id>\n<status>completed</status>\n</task-notification>"}}"#;
        let entries = lines_to_entries(&[launch, notif]);
        assert!(detect_active_background_tasks(&entries).is_empty());
    }

    #[test]
    fn test_background_agent_running() {
        let launch = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_ag1","name":"Agent","input":{"description":"Fix the build","run_in_background":true}}]}}"#;
        let entries = lines_to_entries(&[launch]);
        let tasks = detect_active_background_tasks(&entries);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].kind, BackgroundKind::Agent);
        assert_eq!(tasks[0].label, "Fix the build");
    }

    #[test]
    fn test_background_failed_status_marks_done() {
        // Any terminal status (failed/killed/completed) means the task is no longer running.
        let launch = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_ag1","name":"Agent","input":{"description":"x","run_in_background":true}}]}}"#;
        let notif = r#"{"type":"user","message":{"content":"<task-notification>\n<tool-use-id>toolu_ag1</tool-use-id>\n<status>failed</status>\n</task-notification>"}}"#;
        let entries = lines_to_entries(&[launch, notif]);
        assert!(detect_active_background_tasks(&entries).is_empty());
    }

    #[test]
    fn test_background_mixed_one_done_one_running() {
        let wf_done = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_wf1","name":"Workflow","input":{"script":"name: 'first'"}}]}}"#;
        let notif = r#"{"type":"user","message":{"content":"<task-notification><tool-use-id>toolu_wf1</tool-use-id><status>completed</status></task-notification>"}}"#;
        let wf_running = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_wf2","name":"Workflow","input":{"script":"name: 'second'"}}]}}"#;
        let entries = lines_to_entries(&[wf_done, notif, wf_running]);
        let tasks = detect_active_background_tasks(&entries);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].label, "second");
    }

    #[test]
    fn test_foreground_bash_ignored() {
        // A Bash call without run_in_background is foreground work, not a background task.
        let bash = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_b1","name":"Bash","input":{"command":"ls"}}]}}"#;
        let entries = lines_to_entries(&[bash]);
        assert!(detect_active_background_tasks(&entries).is_empty());
    }

    #[test]
    fn test_background_bash_running() {
        let bash = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_b1","name":"Bash","input":{"command":"npm run dev","description":"dev server","run_in_background":true}}]}}"#;
        let entries = lines_to_entries(&[bash]);
        let tasks = detect_active_background_tasks(&entries);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].kind, BackgroundKind::Bash);
        assert_eq!(background_tasks_summary(&tasks), "bg: dev server");
    }

    #[test]
    fn test_background_summary_multiple_workflows() {
        let tasks = vec![
            BackgroundTask {
                kind: BackgroundKind::Workflow,
                label: "a".into(),
            },
            BackgroundTask {
                kind: BackgroundKind::Workflow,
                label: "b".into(),
            },
        ];
        assert_eq!(background_tasks_summary(&tasks), "2 workflows");
    }

    #[test]
    fn test_hookname_matches_correct_tool() {
        let bash_assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"ls","description":"List files"}}]}}"#;
        let write_assistant = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{"file_path":"/new/file.txt"}}]}}"#;
        let progress = r#"{"type":"progress","data":{"hookEvent":"PreToolUse","hookName":"PreToolUse:Write"}}"#;
        let entries = vec![
            parse_entry(bash_assistant),
            parse_entry(write_assistant),
            parse_entry(progress),
        ];
        let (status, _) = parse_status_from_entries(&entries);
        match status {
            ClaudeStatus::EditApproval(file) => {
                assert_eq!(file, "file.txt");
            }
            _ => panic!("Expected EditApproval, got {:?}", status),
        }
    }
    // --- last activity = the last real entry, never the mtime ---

    /// A transcript file in its own temp dir, with the mtime set to `mtime_secs` (epoch).
    fn transcript_touched_at(tag: &str, body: &str, mtime_secs: u64) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hive-act-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("conv.jsonl");
        std::fs::write(&path, body).unwrap();
        touch(&path, mtime_secs);
        path
    }

    fn touch(path: &Path, mtime_secs: u64) {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime_secs);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    /// The shape measured on a live transcript: the last reply on 4 December, then
    /// system lines, an untimestamped ledger and a `queue-operation` an hour later.
    const OLD_TURN_THEN_BOOKKEEPING: &str = concat!(
        r#"{"type":"user","cwd":"/p","timestamp":"2026-12-04T16:39:19.700Z","message":{"role":"user","content":"hi"}}"#,
        "\n",
        r#"{"type":"assistant","timestamp":"2026-12-04T16:39:47.501Z","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}"#,
        "\n",
        r#"{"type":"system","subtype":"turn_duration","timestamp":"2026-12-04T16:39:47.607Z"}"#,
        "\n",
        r#"{"type":"system","subtype":"away_summary","timestamp":"2026-12-04T16:45:00.000Z"}"#,
        "\n",
        r#"{"type":"user","isMeta":true,"timestamp":"2026-12-04T16:50:00.000Z","message":{"role":"user","content":"caveat"}}"#,
        "\n",
        r#"{"type":"assistant","isSidechain":true,"timestamp":"2026-12-04T16:55:00.000Z","message":{"role":"assistant","content":[]}}"#,
        "\n",
        r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-12-04T17:36:04.689Z"}"#,
        "\n",
        r#"{"type":"artifact-autoreact-ledger","entries":[]}"#,
        "\n",
    );

    const DEC_15: u64 = 1_797_324_562; // 2026-12-15, the bulk touch

    #[test]
    fn last_activity_is_the_last_real_entry_not_the_bookkeeping_after_it() {
        let path = transcript_touched_at("book", OLD_TURN_THEN_BOOKKEEPING, DEC_15);
        let d = scan_one(&path, "a".into(), None, None);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();

        assert_eq!(d.last_activity(), Some("2026-12-04T16:39:47.501+00:00"));
        assert!(d.mtime.as_deref().unwrap().starts_with("2026-12-15"));
    }

    #[test]
    fn a_touch_with_unchanged_content_keeps_the_age() {
        let path = transcript_touched_at("touch", OLD_TURN_THEN_BOOKKEEPING, DEC_15);
        let first = scan_one(&path, "a".into(), None, None);

        // Unchanged mtime: the cached entry is handed back as it is.
        let mut marked = first.clone();
        marked.title = Some("from the cache".into());
        let reused = scan_one(&path, "a".into(), None, Some(&marked));
        assert_eq!(reused.title.as_deref(), Some("from the cache"));

        // An hour later the file is touched: re-parsed, new key, same age.
        touch(&path, DEC_15 + 3600);
        let again = scan_one(&path, "a".into(), None, Some(&marked));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();

        assert_eq!(again.title, None, "a changed mtime re-parses");
        assert_ne!(again.mtime, first.mtime);
        assert_eq!(again.last_activity(), first.last_activity());
    }

    #[test]
    fn last_activity_falls_back_to_mtime_when_nothing_real_is_timestamped() {
        let body = concat!(
            r#"{"type":"user","cwd":"/p","message":{"role":"user","content":"no timestamp"}}"#,
            "\n",
            r#"{"type":"system","subtype":"turn_duration","timestamp":"2026-12-04T16:39:47.607Z"}"#,
            "\n",
        );
        let path = transcript_touched_at("fallback", body, DEC_15);
        let d = scan_one(&path, "a".into(), None, None);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();

        assert!(d.last_entry.is_none());
        assert_eq!(d.last_activity(), d.mtime.as_deref());
        assert!(d.last_activity().unwrap().starts_with("2026-12-15"));
    }

    #[test]
    fn a_real_entry_behind_a_tail_of_bookkeeping_is_still_found() {
        // 100KB of request blob after the reply: past the 64KB tail, inside the wide one.
        let blob = format!(
            "{{\"type\":\"api-request-blob\",\"data\":\"{}\"}}\n",
            "x".repeat(100_000)
        );
        let body = format!(
            "{}{blob}",
            r#"{"type":"assistant","cwd":"/p","timestamp":"2026-12-04T16:39:47.501Z","message":{"role":"assistant","content":[]}}"#.to_owned() + "\n"
        );
        let path = transcript_touched_at("wide", &body, DEC_15);
        let d = scan_one(&path, "a".into(), None, None);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        assert_eq!(
            d.last_entry.as_deref(),
            Some("2026-12-04T16:39:47.501+00:00")
        );
    }

    #[test]
    fn a_re_parse_that_finds_no_entry_keeps_the_one_known_before() {
        let body = "{\"type\":\"mode\",\"cwd\":\"/p\"}\n";
        let path = transcript_touched_at("kept", body, DEC_15);
        let mut before = scan_one(&path, "a".into(), None, None);
        assert!(before.last_entry.is_none());
        before.last_entry = Some("2026-12-04T16:39:47.501+00:00".into());
        touch(&path, DEC_15 + 3600);
        let d = scan_one(&path, "a".into(), None, Some(&before));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        assert_eq!(d.last_activity(), Some("2026-12-04T16:39:47.501+00:00"));
    }

    #[test]
    fn the_cache_clock_is_read_behind_a_tool_result_larger_than_the_tail() {
        let reply = r#"{"type":"assistant","cwd":"/p","timestamp":"2026-12-04T16:00:09Z","message":{"id":"m","usage":{"input_tokens":2,"cache_read_input_tokens":10,"cache_creation_input_tokens":5,"cache_creation":{"ephemeral_1h_input_tokens":5,"ephemeral_5m_input_tokens":0}}}}"#;
        let body = format!(
            "{{\"type\":\"user\",\"timestamp\":\"2026-12-04T16:00:00Z\",\"message\":{{\"content\":\"{}\"}}}}\n{reply}\n",
            "x".repeat(100_000)
        );
        let path = transcript_touched_at("cache", &body, DEC_15);
        let d = scan_one(&path, "a".into(), None, None);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        let c = d.cache.unwrap();
        let end: DateTime<Utc> = "2026-12-04T17:00:00Z".parse().unwrap();
        assert_eq!(c.expires_ms, end.timestamp_millis(), "from the request");
        assert_eq!((c.ttl_secs, c.tokens), (3600, 17));
    }

    #[test]
    fn a_headless_run_has_no_cache_clock() {
        let body = r#"{"type":"assistant","entrypoint":"sdk-cli","cwd":"/p","timestamp":"2026-12-04T16:00:09Z","message":{"id":"m","usage":{"cache_creation_input_tokens":5,"cache_creation":{"ephemeral_1h_input_tokens":5}}}}"#;
        let path = transcript_touched_at("cache-sdk", body, DEC_15);
        let d = scan_one(&path, "a".into(), None, None);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        assert!(d.headless);
        assert_eq!(d.cache, None);
    }

    /// What `read_last_lines` did before: the whole file, then its last lines.
    fn last_lines_of_whole(text: &str, n: usize) -> Vec<String> {
        BufReader::new(text.as_bytes())
            .lines()
            .map_while(Result::ok)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .take(n)
            .collect()
    }

    /// A file that counts the bytes read from it.
    struct Counted(std::io::Cursor<Vec<u8>>, usize);

    impl Read for Counted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let got = self.0.read(buf)?;
            self.1 += got;
            Ok(got)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(pos)
        }
    }

    #[test]
    fn the_last_lines_read_from_the_end_are_those_of_the_whole_file() {
        let huge = "é".repeat(300);
        let texts = [
            String::new(),
            "\n".into(),
            "\n\n\n".into(),
            "one".into(),
            "one\n".into(),
            // The last line is still being written.
            "one\ntwo\nthr".into(),
            "one\r\ntwo\r\n".into(),
            "a\n\nb\n\n\nc\n".into(),
            // Many of the step sizes cut a character in two.
            "día 日本語 🐝\nñandú 🐝🐝\n語\n".into(),
            // One line larger than many steps: first, in the middle, last.
            format!("{huge}\nb\nc\n"),
            format!("a\n{huge}\nc\n"),
            format!("a\nb\n{huge}\n"),
            format!("a\n{huge}\n{huge}"),
        ];
        for text in &texts {
            for n in 0..6 {
                for step in 1..40 {
                    let mut file = std::io::Cursor::new(text.as_bytes());
                    assert_eq!(
                        last_lines(&mut file, n, step, u64::MAX).unwrap(),
                        last_lines_of_whole(text, n),
                        "n={n} step={step} text={text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_last_lines_do_not_cost_the_whole_file() {
        let line = format!("{}\n", "x".repeat(99));
        let mut file = Counted(std::io::Cursor::new(line.repeat(10_000).into()), 0);
        let lines = last_lines(&mut file, 40, 1_000, u64::MAX).unwrap();
        assert_eq!(lines.len(), 40);
        // 1,000 + 2,000 + 4,000 bytes: the first total that holds 40 whole lines.
        assert_eq!(file.1, 7_000);
    }

    #[test]
    fn at_the_cap_only_whole_lines_are_returned() {
        let text = format!("first\n{}\nsecond\nthird\n", "é".repeat(500));
        let last = |cap| last_lines(&mut std::io::Cursor::new(text.as_bytes()), 40, 8, cap);
        // The cap falls inside the long line, in the middle of a character too.
        for cap in 14..900 {
            assert_eq!(last(cap).unwrap(), ["third", "second"], "cap={cap}");
        }
        // Inside the last line: nothing is whole.
        assert!(last(4).unwrap().is_empty());
    }

    #[test]
    fn an_open_plan_behind_a_line_larger_than_the_first_step_is_found() {
        let result = "é".repeat(LAST_LINES_STEP as usize);
        let text = format!(
            "{}\n{}\n{}\n",
            r#"{"type":"assistant","timestamp":"2026-12-04T16:39:47Z","message":{"content":[{"type":"tool_use","name":"ExitPlanMode"}]}}"#,
            format_args!(r#"{{"type":"attachment","text":"{result}"}}"#),
            r#"{"type":"mode"}"#,
        );
        let mut file = std::io::Cursor::new(text);
        let mut entries: Vec<JsonlEntry> =
            last_lines(&mut file, 40, LAST_LINES_STEP, LAST_LINES_CAP)
                .unwrap()
                .iter()
                .map(|l| parse_entry(l))
                .collect();
        entries.reverse();
        assert_eq!(entries.len(), 3);
        assert!(matches!(
            parse_status_from_entries(&entries).0,
            ClaudeStatus::PlanReview
        ));
        assert!(read_last_lines(Path::new("/nonexistent/hive.jsonl"), 40).is_empty());
    }

    #[test]
    fn bytes_that_are_not_text_cost_only_themselves() {
        // They used to end the read, which hid every line after them.
        for step in 1..20 {
            let mut file = std::io::Cursor::new(b"one\nb\xffd\nthree\n");
            assert_eq!(
                last_lines(&mut file, 3, step, u64::MAX).unwrap(),
                ["three", "b\u{FFFD}d", "one"]
            );
        }
    }
}
