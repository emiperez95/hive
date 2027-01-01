//! What ends with one run of Claude and can't come back with `--resume`: a Monitor, a
//! scheduled wakeup, a session cron (`/loop` is one of the last two). Read from the
//! transcript, since Claude's own record only tells of background shells (`shell`).
//!
//! **Only this run counts.** The transcript also holds the ones of earlier runs, which ended
//! with them, so entries from before the process started are passed over.
//!
//! **A `/clear` does not end them** (measured with 2.1.358: a cron made before it was still
//! listed after it). Their launch is then in the transcript of the conversation that was
//! cleared, which the new one names in a `derived-from` entry (`via: clear`).
//!
//! [`alive`] keeps a Claude awake, so in doubt one is alive: a result that can't be read, a time
//! that is only just over. [`timers`] tells people what is on, so in doubt it is not.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use chrono::DateTime;
use serde_json::Value;

/// Past its time by less than this, a timer may still have to fire: this machine slept.
const SLACK_MS: i64 = 10 * 60 * 1000;
/// Claude drops a recurring session cron after this long (2.1.358 says so in the text of its
/// CronCreate tool: "auto-expire after 30 days"; it was 7).
const CRON_DAYS: i64 = 30;
/// `/clear` after `/clear`: how many conversations back are followed.
const MAX_CLEARED: usize = 200;

/// What a turn that was stopped leaves.
const INTERRUPTED: &str = "[Request interrupted by user";
/// A part of the kind of note on a wakeup that went with it: by the words in 2.1.358, and never
/// seen in a transcript.
const WAKEUP_CANCELLED: &str = "wakeup_cancelled";

/// The tools that start such work or end it.
const TOOLS: [&str; 5] = [
    "ScheduleWakeup",
    "CronCreate",
    "CronDelete",
    "Monitor",
    "TaskStop",
];

/// Something the end of this run would end, in words, or `None`. `transcript`: the
/// conversation's file. `started_ms`: when its process started (epoch ms).
pub fn alive(transcript: &Path, started_ms: i64, now_ms: i64) -> Result<Option<String>> {
    Ok(run(transcript, started_ms, None, &mut Stamps::default())?.alive(now_ms))
}

/// A timer that is certainly on.
#[derive(Debug, Clone, PartialEq)]
pub struct Timer {
    pub kind: Kind,
    /// When it is over by itself (epoch ms): for [`Kind::Once`] the time at which it fires. Far
    /// in the future for a Monitor without an end.
    pub until_ms: i64,
}

/// In the order in which they are told of.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// A wakeup or a cron that fires once: `until_ms` is when.
    Once,
    /// A cron that fires again and again: its schedule, as Claude words it.
    Repeats(Option<String>),
    /// A Monitor, and what it watches.
    Watches(String),
}

/// The timers of this run that are certainly on, or were until their time passed, and the files
/// that say so. The opposite of [`alive`] in doubt: what can't be read is left out. `before`: the
/// files of the last time, for the same run. A conversation can have gigabytes of subagents, and
/// those that had nothing to tell and did not change are not read again.
pub fn timers(
    transcript: &Path,
    started_ms: i64,
    before: Option<&Stamps>,
) -> Result<(Vec<Timer>, Stamps)> {
    let mut stamps = Stamps::default();
    let work = run(transcript, started_ms, before, &mut stamps)?;
    Ok((work.timers(), stamps))
}

/// Files and folders as they were just before they were read.
#[derive(Debug, Clone, Default)]
pub struct Stamps(HashMap<PathBuf, Stamp>);

#[derive(Debug, Clone)]
struct Stamp {
    /// When it was last changed, and its size. `None`: not there.
    was: Option<(std::time::SystemTime, u64)>,
    /// It was read, and has nothing to do with a timer.
    silent: bool,
}

impl Stamps {
    fn of(path: &Path) -> Option<(std::time::SystemTime, u64)> {
        let m = std::fs::metadata(path).ok()?;
        Some((m.modified().ok()?, m.len()))
    }

    fn add(&mut self, path: &Path) {
        let (was, silent) = (Self::of(path), false);
        self.0.insert(path.to_path_buf(), Stamp { was, silent });
    }

    /// Has nothing changed since?
    pub fn still_true(&self) -> bool {
        self.0.iter().all(|(p, s)| Self::of(p) == s.was)
    }

    /// Was `path` silent, and is it now as it was then?
    fn still_silent(&self, path: &Path, now: &Stamps) -> bool {
        let (then, now) = (self.0.get(path), now.0.get(path));
        then.zip(now)
            .is_some_and(|(t, n)| t.silent && t.was == n.was)
    }
}

/// What this run started and has not ended. `stamps` takes each file and folder before it is read;
/// `before` are those of an earlier time.
fn run(
    transcript: &Path,
    started_ms: i64,
    before: Option<&Stamps>,
    stamps: &mut Stamps,
) -> Result<Work> {
    let mut chain = vec![transcript.to_path_buf()];
    stamps.add(transcript);
    while let Some(id) = cleared_from(&chain[chain.len() - 1])? {
        let cleared = transcript.with_file_name(format!("{id}.jsonl"));
        if chain.contains(&cleared) {
            break;
        }
        stamps.add(&cleared);
        // Not there, or not written in this run: nothing of this run is in it.
        if !written_since(&cleared, started_ms)? {
            break;
        }
        if chain.len() > MAX_CLEARED {
            bail!("it was cleared too often to follow");
        }
        chain.push(cleared);
    }
    // Oldest first: what one conversation started, a later one may have ended.
    let mut work = Work::default();
    for file in chain.iter().rev() {
        for sub in subagents(file, started_ms, stamps)? {
            work.told = false;
            if !before.is_some_and(|b| b.still_silent(&sub, stamps)) {
                work.read(&sub, started_ms)?;
            }
            if let Some(s) = stamps.0.get_mut(&sub) {
                s.silent = !work.told;
            }
        }
        work.read(file, started_ms)?;
    }
    Ok(work)
}

/// Every line of `file`, as text.
fn each_line(file: &Path, mut each: impl FnMut(&str)) -> Result<()> {
    use std::io::BufRead;
    let mut reader = std::io::BufReader::new(std::fs::File::open(file)?);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? > 0 {
        each(&String::from_utf8_lossy(&line));
        line.clear();
    }
    Ok(())
}

/// The conversation that `/clear` left for the one in `file`, when it names one.
fn cleared_from(file: &Path) -> Result<Option<String>> {
    let mut id = None;
    each_line(file, |t| {
        if id.is_none() && t.contains("\"derived-from\"") {
            let entry: Value = serde_json::from_str(t).unwrap_or_default();
            if entry["type"] == "derived-from" {
                id = cleared_id(&entry);
            }
        }
    })?;
    Ok(id)
}

/// Was `path` written since `ms`? No, when it is not there; an error when that can't be told.
fn written_since(path: &Path, ms: i64) -> Result<bool> {
    let modified = match std::fs::metadata(path).and_then(|m| m.modified()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        m => m?,
    };
    let since = modified.duration_since(std::time::UNIX_EPOCH)?;
    Ok(since.as_millis() as i64 >= ms)
}

/// The transcripts of this conversation's subagents that were written in this run: a
/// subagent's Monitor runs in the same process.
fn subagents(transcript: &Path, started_ms: i64, stamps: &mut Stamps) -> Result<Vec<PathBuf>> {
    let mut dirs = vec![transcript.with_extension("").join("subagents")];
    let mut out = Vec::new();
    while let Some(dir) = dirs.pop() {
        stamps.add(&dir);
        let entries = match std::fs::read_dir(dir) {
            // Most conversations have none.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                dirs.push(path);
            } else if path.extension().is_some_and(|e| e == "jsonl") {
                stamps.add(&path);
                if written_since(&path, started_ms)? {
                    out.push(path);
                }
            }
        }
    }
    Ok(out)
}

/// When something ends by itself (epoch ms); `None` = not known.
type Until = Option<i64>;
/// It doesn't. (Far from the largest number: the slack is added to it.)
const NEVER: i64 = i64::MAX / 2;

#[derive(Default)]
struct Work {
    /// `tool_use` id → the call, until its result is read.
    calls: HashMap<String, Call>,
    /// The calls whose result was read and doesn't say what they ended.
    unclear: Vec<Call>,
    /// How many calls were read.
    count: usize,
    /// Something was read that starts a timer, or may end one.
    told: bool,
    wakeups: Vec<Until>,
    /// The wakeup that is to come, and the number of its call: Claude keeps one, and a new one
    /// takes its place. `None` also when it may have been called off.
    next: Option<(i64, usize)>,
    crons: HashMap<String, On>,
    monitors: HashMap<String, On>,
}

struct Call {
    name: String,
    /// Its description.
    what: String,
    /// Calls are counted in the order in which they were read.
    number: usize,
}

/// A cron or a Monitor that nothing ended.
struct On {
    /// The schedule, or what is watched. Empty: not said.
    words: String,
    until: Until,
    /// It fires once, at `until`.
    once: bool,
    /// Its id is known, so what ends it can name it.
    named: bool,
    /// The number of the call that started it.
    number: usize,
}

impl Work {
    /// Add what `file` tells of this run.
    fn read(&mut self, file: &Path, started_ms: i64) -> Result<()> {
        each_line(file, |t| {
            let wanted = TOOLS.iter().any(|w| t.contains(w))
                || t.contains("<task-notification>")
                || t.contains(INTERRUPTED)
                || t.contains(WAKEUP_CANCELLED)
                // A result names its call by the id only.
                || (!self.calls.is_empty() && t.contains("\"tool_result\""));
            let entry = wanted.then(|| serde_json::from_str::<Value>(t));
            let Some(Ok(entry)) = entry else {
                return;
            };
            // An entry without a time counts as this run's.
            let at = entry["timestamp"]
                .as_str()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.timestamp_millis());
            if at.is_none_or(|t| t >= started_ms) {
                self.entry(&entry, t, at);
            }
        })
    }

    fn entry(&mut self, entry: &Value, text: &str, at: Option<i64>) {
        let kind = entry["type"].as_str().unwrap_or_default();
        if called_off(entry) {
            self.told = true;
            self.next = None;
        }
        // The end of a Monitor is told in whichever entry the notice was queued as. One that
        // only brings an event has no status.
        if matches!(kind, "user" | "queue-operation" | "attachment")
            && text.contains("<task-notification>")
            && text.contains("<status>")
        {
            self.told = true;
            self.monitors
                .retain(|id, _| !text.contains(&format!("<task-id>{id}</task-id>")));
        }
        let Some(blocks) = entry["message"]["content"].as_array() else {
            return;
        };
        for b in blocks {
            match (kind, b["type"].as_str()) {
                ("assistant", Some("tool_use")) => {
                    let name = b["name"].as_str().unwrap_or_default();
                    if let (true, Some(id)) = (TOOLS.contains(&name), b["id"].as_str()) {
                        let what = b["input"]["description"].as_str().unwrap_or_default();
                        self.told = true;
                        self.count += 1;
                        let call = Call {
                            name: name.into(),
                            what: what.chars().take(60).collect(),
                            number: self.count,
                        };
                        self.calls.insert(id.into(), call);
                    }
                }
                ("user", Some("tool_result")) => {
                    let id = b["tool_use_id"].as_str().unwrap_or_default();
                    let call = self.calls.remove(id);
                    if let Some(call) = call.filter(|_| b["is_error"] != true) {
                        self.result(id, call, &entry["toolUseResult"], at);
                    }
                }
                _ => {}
            }
        }
    }

    /// `id`: that of the call. What is started under no readable id of its own goes by that one,
    /// so nothing takes it for ended.
    fn result(&mut self, id: &str, call: Call, r: &Value, at: Option<i64>) {
        let number = call.number;
        let named = |key: &str| {
            (
                r[key].as_str().unwrap_or(id).to_string(),
                r[key].is_string(),
            )
        };
        match call.name.as_str() {
            "ScheduleWakeup" if r["stopped"] == true => {
                self.wakeups.clear();
                self.next = None;
            }
            "ScheduleWakeup" => {
                // One that can't be read may have been a cancellation.
                let until = r["scheduledFor"].as_i64();
                self.next = until.map(|t| (t, number));
                self.wakeups.push(until);
            }
            "CronCreate" => {
                let lives = CRON_DAYS * 24 * 3_600_000;
                let until = match r["recurring"].as_bool() {
                    Some(true) => at.map(|t| t + lives),
                    Some(false) => r["nextFireAt"].as_i64(),
                    None => None,
                };
                let (id, named) = named("id");
                let cron = On {
                    words: r["humanSchedule"].as_str().unwrap_or_default().into(),
                    until,
                    once: r["recurring"] == false,
                    named,
                    number,
                };
                self.crons.insert(id, cron);
            }
            "Monitor" => {
                let until = match r["persistent"].as_bool() {
                    Some(true) => Some(NEVER),
                    Some(false) => r["timeoutMs"].as_i64().zip(at).map(|(ms, t)| t + ms),
                    None => None,
                };
                let (id, named) = named("taskId");
                let monitor = On {
                    words: call.what,
                    until,
                    once: false,
                    named,
                    number,
                };
                self.monitors.insert(id, monitor);
            }
            "CronDelete" => match r["id"].as_str() {
                Some(id) => drop(self.crons.remove(id)),
                None => self.unclear.push(call),
            },
            "TaskStop" => match r["task_id"].as_str() {
                Some(id) => drop(self.monitors.remove(id)),
                None => self.unclear.push(call),
            },
            _ => {}
        }
    }

    fn alive(&self, now_ms: i64) -> Option<String> {
        let still = |until: &Until| until.is_none_or(|t| t + SLACK_MS > now_ms);
        // Asked for, and no result: it may be on.
        let starts = ["ScheduleWakeup", "CronCreate", "Monitor"];
        if let Some(c) = self.calls.values().find(|c| starts.contains(&&*c.name)) {
            return Some(format!("its {} has no result that can be read", c.name));
        }
        if self.wakeups.iter().any(still) {
            return Some("a wakeup is scheduled (a /loop, or ScheduleWakeup)".into());
        }
        if let Some(c) = self.crons.values().find(|c| still(&c.until)) {
            let when = match c.words.as_str() {
                "" => "its schedule",
                when => when,
            };
            return Some(format!("a session cron or /loop is on ({when})"));
        }
        let m = self.monitors.values().find(|m| still(&m.until))?;
        Some(format!("a Monitor is watching ({})", m.words))
    }

    /// Nothing that came after call `number` may have ended it unseen: no `ender` without a
    /// result, or with one that doesn't say what it ended.
    fn certain(&self, number: usize, ender: &str) -> bool {
        let mut open = self.calls.values().chain(&self.unclear);
        !open.any(|c| c.name == ender && c.number > number)
    }

    fn timers(&self) -> Vec<Timer> {
        let next = self
            .next
            .filter(|(_, n)| self.certain(*n, "ScheduleWakeup"));
        let next = next.map(|(until_ms, _)| Timer {
            kind: Kind::Once,
            until_ms,
        });
        let on = |all: &HashMap<String, On>, ender: &str, kind: fn(&On) -> Kind| -> Vec<Timer> {
            all.values()
                .filter(|o| o.named && self.certain(o.number, ender))
                .filter_map(|o| {
                    let kind = if o.once { Kind::Once } else { kind(o) };
                    o.until.map(|until_ms| Timer { kind, until_ms })
                })
                .collect()
        };
        let crons = on(&self.crons, "CronDelete", |c| {
            Kind::Repeats(Some(c.words.clone()).filter(|w| !w.is_empty()))
        });
        let monitors = on(&self.monitors, "TaskStop", |m| {
            Kind::Watches(m.words.clone())
        });
        next.into_iter().chain(crons).chain(monitors).collect()
    }
}

/// Did someone press Stop, or Claude note that a wakeup was cancelled? A Stop cancels the wakeup
/// that is to come when it stops the turn of an earlier one, and no tool says so.
fn called_off(entry: &Value) -> bool {
    let starts = |t: &Value| t.as_str().is_some_and(|t| t.starts_with(INTERRUPTED));
    // In a text, or in the result of the tool that was stopped.
    let in_block =
        |b: &Value| starts(&b["text"]) || (b["is_error"] == true && starts(&b["content"]));
    let content = &entry["message"]["content"];
    let blocks = content.as_array().map(Vec::as_slice).unwrap_or_default();
    let stopped = entry["type"] == "user" && (starts(content) || blocks.iter().any(in_block));
    let subtype = entry["subtype"].as_str().unwrap_or_default();
    // A subagent that was stopped says nothing of this one.
    entry["isSidechain"] != true && (stopped || subtype.contains(WAKEUP_CANCELLED))
}

fn cleared_id(entry: &Value) -> Option<String> {
    entry["sessions"]
        .as_array()?
        .iter()
        .find(|s| s["via"] == "clear")?["id"]
        .as_str()
        .filter(|id| crate::common::process::is_uuidish(id))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const START: i64 = 1_800_000_000_000;
    const MIN: i64 = 60_000;

    fn stamp(ms: i64) -> String {
        DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339()
    }

    /// A call and its result, `min` minutes after the start.
    fn call(min: i64, name: &str, input: Value, result: Value) -> Vec<Value> {
        let (at, id) = (stamp(START + min * MIN), format!("toolu_{name}_{min}"));
        vec![
            json!({"type": "assistant", "timestamp": at, "message": {"content": [
                {"type": "tool_use", "id": id, "name": name, "input": input}]}}),
            json!({"type": "user", "timestamp": at, "toolUseResult": result, "message": {"content": [
                {"type": "tool_result", "tool_use_id": id, "content": "ok"}]}}),
        ]
    }

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Dir {
            let d =
                std::env::temp_dir().join(format!("hive-run-work-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
        fn write(&self, name: &str, lines: &[Vec<Value>]) -> PathBuf {
            let p = self.0.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let text: Vec<String> = lines.iter().flatten().map(|l| l.to_string()).collect();
            std::fs::write(&p, text.join("\n") + "\n").unwrap();
            p
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn at(p: &Path, min: i64) -> Option<String> {
        alive(p, START, START + min * MIN).unwrap()
    }

    #[test]
    fn a_wakeup_is_alive_until_it_fired_or_was_called_off() {
        let d = Dir::new("wakeup");
        let set = call(
            1,
            "ScheduleWakeup",
            json!({}),
            json!({"scheduledFor": START + 20 * MIN}),
        );
        let p = d.write("a.jsonl", std::slice::from_ref(&set));
        assert!(at(&p, 5).unwrap().contains("wakeup"));
        assert!(at(&p, 25).is_some(), "it may be about to fire");
        assert_eq!(at(&p, 31), None);
        let stop = call(
            2,
            "ScheduleWakeup",
            json!({"stop": true}),
            json!({"stopped": true}),
        );
        assert_eq!(at(&d.write("b.jsonl", &[set, stop]), 5), None);
    }

    fn on(p: &Path) -> Vec<(Kind, i64)> {
        let found = timers(p, START, None).unwrap().0;
        let min = |ms: i64| if ms == NEVER { ms } else { (ms - START) / MIN };
        found
            .into_iter()
            .map(|t| (t.kind, min(t.until_ms)))
            .collect()
    }

    fn wakeup(min: i64, at: i64) -> Vec<Value> {
        let r = json!({"scheduledFor": START + at * MIN});
        call(min, "ScheduleWakeup", json!({}), r)
    }

    #[test]
    fn the_wakeup_to_come_is_the_last_one_that_nothing_may_have_called_off() {
        let d = Dir::new("next");
        let p = |lines: &[Vec<Value>]| d.write("a.jsonl", lines);
        assert_eq!(on(&p(&[wakeup(1, 20)])), [(Kind::Once, 20)]);
        assert_eq!(
            on(&p(&[wakeup(1, 20), wakeup(2, 50)])),
            [(Kind::Once, 50)],
            "a new one takes its place"
        );
        let said = |v: Value| {
            let mut e = json!({"type": "user", "timestamp": stamp(START + 3 * MIN)});
            e.as_object_mut()
                .unwrap()
                .extend(v.as_object().unwrap().clone());
            vec![e]
        };
        let text = |t: &str| json!({"content": [{"type": "text", "text": t}]});
        let stopped = text("[Request interrupted by user]");
        for off in [
            call(2, "ScheduleWakeup", json!({}), json!({"stopped": true})),
            call(2, "ScheduleWakeup", json!({}), Value::Null),
            said(json!({"message": stopped})),
            said(json!({"message": {"content": "[Request interrupted by user for tool use]"}})),
            said(json!({"type": "system", "subtype": "loop_wakeup_cancelled"})),
            said(
                json!({"message": {"content": [{"type": "tool_result", "is_error": true,
                "content": "[Request interrupted by user for tool use]"}]}}),
            ),
            // Asked for, and no result.
            call(2, "ScheduleWakeup", json!({}), json!({}))[..1].to_vec(),
        ] {
            assert_eq!(on(&p(&[wakeup(1, 20), off.clone()])), [], "{off:?}");
            // Set again later, it is on.
            let again = p(&[wakeup(1, 20), off, wakeup(4, 30)]);
            assert_eq!(on(&again), [(Kind::Once, 30)]);
        }
        // Whether a Stop took it along is not certain, so it still keeps its Claude awake.
        let p2 = p(&[wakeup(1, 20), said(json!({"message": stopped}))]);
        assert!(at(&p2, 5).is_some());
        // A prompt does not end it, nor words about a Stop, nor a subagent that was stopped.
        for not in [
            said(json!({"message": text("go on")})),
            said(json!({"message": text("what is [Request interrupted by user]?")})),
            said(json!({"message": stopped, "isSidechain": true})),
        ] {
            assert_eq!(on(&p(&[wakeup(1, 20), not])), [(Kind::Once, 20)]);
        }
    }

    #[test]
    fn only_what_is_certainly_on_is_a_timer() {
        let d = Dir::new("certain");
        let p = |lines: &[Vec<Value>]| d.write("a.jsonl", lines);
        let cron = |r: Value| call(1, "CronCreate", json!({}), r);
        let hourly = json!({"id": "c", "humanSchedule": "Every hour", "recurring": true});
        let found = on(&p(&[cron(hourly)]));
        let kind = Kind::Repeats(Some("Every hour".into()));
        assert_eq!(found, [(kind, 1 + CRON_DAYS * 24 * 60)]);
        let once = json!({"id": "c", "humanSchedule": "27 2 * * *", "recurring": false,
            "nextFireAt": START + 90 * MIN});
        assert_eq!(on(&p(&[cron(once)])), [(Kind::Once, 90)]);

        let watch = |r: Value| call(1, "Monitor", json!({"description": "CI"}), r);
        let ends = json!({"taskId": "m", "timeoutMs": 30 * MIN, "persistent": false});
        let ci = || Kind::Watches("CI".into());
        assert_eq!(on(&p(&[watch(ends.clone())])), [(ci(), 31)]);
        let stays = json!({"taskId": "m", "persistent": true});
        assert_eq!(on(&p(&[watch(stays)])), [(ci(), NEVER)]);
        let over = vec![
            json!({"type": "queue-operation", "timestamp": stamp(START + 3 * MIN),
            "content": "<task-notification><task-id>m</task-id><status>completed</status></task-notification>"}),
        ];
        assert_eq!(on(&p(&[watch(ends), over])), []);

        // A result that says nothing, and a call without one.
        let mut open = watch(json!({}));
        open.truncate(1);
        for odd in [cron(json!({})), cron(json!("?")), watch(Value::Null), open] {
            let p = p(std::slice::from_ref(&odd));
            assert_eq!(on(&p), [], "{odd:?}");
            assert!(at(&p, 5).is_some(), "it keeps its Claude awake: {odd:?}");
        }
        // Ended by a call without a result, or by one that says not what it ended. What was
        // started later is on, and so is what the call can't have ended.
        let hourly = |min, id: &str| {
            let r = json!({"id": id, "recurring": true});
            call(min, "CronCreate", json!({}), r)
        };
        let repeats = |min| (Kind::Repeats(None), min + CRON_DAYS * 24 * 60);
        let stays = |min, id: &str| {
            let r = json!({"taskId": id, "persistent": true});
            call(min, "Monitor", json!({"description": id}), r)
        };
        let watches = |id: &str| (Kind::Watches(id.into()), NEVER);
        for ended in [1, 2] {
            let end = |tool| call(3, tool, json!({}), Value::Null)[..ended].to_vec();
            let found = on(&p(&[
                hourly(1, "a"),
                stays(2, "m"),
                end("CronDelete"),
                hourly(5, "b"),
            ]));
            assert_eq!(found, [repeats(5), watches("m")]);
            let stopped = p(&[
                hourly(1, "a"),
                stays(2, "m"),
                end("TaskStop"),
                stays(5, "n"),
            ]);
            assert_eq!(on(&stopped), [repeats(1), watches("n")]);
            assert!(at(&p(&[stays(2, "m"), end("TaskStop")]), 5).is_some());
        }
        // Without an id, what ended it can't be told from what ended another.
        let nameless = call(1, "CronCreate", json!({}), json!({"recurring": true}));
        let other = call(2, "CronDelete", json!({}), json!({"id": "x"}));
        assert_eq!(on(&p(&[nameless, other])), []);
        let nameless = call(1, "Monitor", json!({}), json!({"persistent": true}));
        assert_eq!(on(&p(&[nameless])), []);
        assert!(timers(&d.0.join("none.jsonl"), START, None).is_err());
    }

    #[test]
    fn the_stamps_cover_every_file_that_was_read() {
        let d = Dir::new("stamps");
        let old = "95826537-e538-401d-a47e-a03f36c1dfcb";
        let link = json!({"type": "derived-from", "sessions": [{"id": old, "via": "clear"}]});
        let sub = json!({"type": "user"});
        let fresh = || {
            let p = d.write("a.jsonl", &[vec![link.clone()]]);
            let before = d.write(&format!("{old}.jsonl"), &[wakeup(1, 20)]);
            let sub = d.write("a/subagents/agent-1.jsonl", &[vec![sub.clone()]]);
            (p, before, sub)
        };
        // The run started before these files were written.
        let of = |p: &Path| timers(p, MIN, None).unwrap();
        let (p, before, agent) = fresh();
        let (found, stamps) = of(&p);
        assert_eq!(found.len(), 1, "made before the /clear");
        assert!(stamps.still_true());
        for file in [&p, &before, &agent] {
            let (_, stamps) = of(&p);
            let mut text = std::fs::read_to_string(file).unwrap();
            text.push_str("{}\n");
            std::fs::write(file, text).unwrap();
            assert!(!stamps.still_true(), "{file:?}");
        }
        let (_, stamps) = of(&p);
        d.write("a/subagents/agent-2.jsonl", &[vec![sub.clone()]]);
        assert!(!stamps.still_true(), "a new subagent");
        let (_, stamps) = of(&p);
        std::fs::remove_file(&before).unwrap();
        assert!(!stamps.still_true());
    }

    #[test]
    fn a_subagent_that_told_nothing_is_read_again_only_after_it_changed() {
        let d = Dir::new("silent");
        let main = d.write("a.jsonl", &[]);
        let r = json!({"taskId": "m", "persistent": true});
        let monitor = call(1, "Monitor", json!({"description": "CI"}), r);
        let text = |v: &[Value]| v.iter().map(|l| format!("{l}\n")).collect::<String>();
        let (telling, mut silent) = (text(&monitor), text(&[json!({"type": "user"})]));
        while silent.len() < telling.len() {
            silent.push(' ');
        }
        // Each time with the same size and time: who reads the file sees what is new in it.
        let sub = d.write("a/subagents/agent-1.jsonl", &[]);
        let put = |text: &str, sec: u64| {
            std::fs::write(&sub, text).unwrap();
            let f = std::fs::File::options().append(true).open(&sub).unwrap();
            let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(sec);
            f.set_modified(at).unwrap();
        };
        put(&silent, 500);
        let (none, stamps) = timers(&main, 0, None).unwrap();
        assert!(none.is_empty());
        put(&telling, 500);
        let (none, again) = timers(&main, 0, Some(&stamps)).unwrap();
        assert!(none.is_empty(), "it was not read");
        put(&telling, 501);
        let (found, told) = timers(&main, 0, Some(&again)).unwrap();
        assert_eq!(found.len(), 1);
        // One that told something is read each time, or its timer would be gone.
        assert_eq!(timers(&main, 0, Some(&told)).unwrap().0, found);
        // What keeps a Claude awake reads everything.
        put(&telling, 500);
        assert!(alive(&main, 0, START).unwrap().is_some());
    }

    #[test]
    fn a_cron_is_alive_until_it_is_deleted_and_a_one_shot_until_it_fired() {
        let d = Dir::new("cron");
        let made =
            json!({"id": "dc5c4397", "humanSchedule": "Every hour at :23", "recurring": true});
        let set = call(1, "CronCreate", json!({}), made);
        let p = d.write("a.jsonl", std::slice::from_ref(&set));
        assert!(at(&p, 60 * 24).unwrap().contains("Every hour at :23"));
        assert!(at(&p, 60 * 24 * 8).is_some(), "it runs for 30 days, not 7");
        assert_eq!(at(&p, 60 * 24 * 31), None);
        let gone = call(9, "CronDelete", json!({}), json!({"id": "dc5c4397"}));
        assert_eq!(at(&d.write("b.jsonl", &[set, gone]), 10), None);
        let once = json!({"id": "x", "recurring": false, "nextFireAt": START + 30 * MIN});
        let p = d.write("c.jsonl", &[call(1, "CronCreate", json!({}), once)]);
        assert!(at(&p, 20).is_some());
        assert_eq!(at(&p, 60), None);
    }

    #[test]
    fn a_monitor_is_alive_until_a_notice_with_a_status_a_stop_or_its_timeout() {
        let d = Dir::new("monitor");
        let set = |persistent: bool| {
            let r = json!({"taskId": "bl2ac0x5i", "timeoutMs": 30 * MIN, "persistent": persistent});
            call(1, "Monitor", json!({"description": "watch CI"}), r)
        };
        let notice = |body: &str| {
            let text = format!(
                "<task-notification>\n<task-id>bl2ac0x5i</task-id>\n{body}</task-notification>"
            );
            vec![
                json!({"type": "queue-operation", "timestamp": stamp(START + 3 * MIN), "content": text}),
            ]
        };
        let p = d.write("a.jsonl", &[set(false), notice("<event>red</event>")]);
        assert!(at(&p, 5).unwrap().contains("watch CI"));
        assert_eq!(at(&p, 42), None, "its timeout is over");
        assert!(at(&d.write("b.jsonl", &[set(true)]), 60 * 24).is_some());
        let ended = notice("<status>completed</status>");
        assert_eq!(at(&d.write("c.jsonl", &[set(true), ended]), 5), None);
        let stop = call(4, "TaskStop", json!({}), json!({"task_id": "bl2ac0x5i"}));
        assert_eq!(at(&d.write("d.jsonl", &[set(true), stop]), 5), None);
    }

    #[test]
    fn a_call_without_a_result_and_ids_that_cannot_be_read_may_be_on() {
        let d = Dir::new("lost");
        for name in ["ScheduleWakeup", "CronCreate", "Monitor"] {
            let mut only = call(1, name, json!({}), json!({}));
            only.truncate(1);
            let p = d.write("a.jsonl", &[only]);
            assert!(at(&p, 5).unwrap().contains(name));
        }
        // A deletion that names nothing ends nothing, and two unknown ones are two.
        let made = |min| call(min, "CronCreate", json!({}), json!({"recurring": true}));
        let gone = call(3, "CronDelete", json!({}), json!("?"));
        let p = d.write("b.jsonl", &[made(1), made(2), gone]);
        assert!(at(&p, 5).is_some());
    }

    #[test]
    fn files_that_cannot_be_read_are_an_error_and_not_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let d = Dir::new("closed");
        let p = d.write("a.jsonl", &[]);
        let sub = d.write("a/subagents/agent-1.jsonl", &[]);
        let dir = sub.parent().unwrap();
        let mode = |m| std::fs::set_permissions(dir, std::fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        // Root reads it all the same.
        let blocked = std::fs::read_dir(dir).is_err();
        let got = alive(&p, START, START);
        mode(0o700);
        assert!(!blocked || got.is_err());
        assert!(alive(&d.0.join("none.jsonl"), START, START).is_err());
    }

    /// The transcript goes on through every resume; what an earlier process ran is gone.
    #[test]
    fn what_an_earlier_run_started_is_dead() {
        let d = Dir::new("earlier");
        let old = call(
            -60,
            "CronCreate",
            json!({}),
            json!({"id": "a", "recurring": true}),
        );
        assert_eq!(at(&d.write("a.jsonl", &[old]), 5), None);
    }

    #[test]
    fn a_call_that_failed_started_nothing_and_an_unreadable_result_may_have() {
        let d = Dir::new("odd");
        let mut failed = call(1, "CronCreate", json!({}), json!("Error: no"));
        failed[1]["message"]["content"][0]["is_error"] = json!(true);
        assert_eq!(at(&d.write("a.jsonl", &[failed]), 5), None);
        let odd = call(1, "ScheduleWakeup", json!({}), json!("a new format"));
        assert!(at(&d.write("b.jsonl", &[odd]), 60 * 24 * 30).is_some());
    }

    #[test]
    fn what_was_started_before_a_clear_or_by_a_subagent_counts() {
        let d = Dir::new("clear");
        let (old, new) = (
            "95826537-e538-401d-a47e-a03f36c1dfcb",
            "5288e0bc-4a76-4601-b749-ff96f483417a",
        );
        let cron = |id: &str| {
            call(
                1,
                "CronCreate",
                json!({}),
                json!({"id": id, "recurring": true}),
            )
        };
        d.write(&format!("{old}.jsonl"), &[cron("a")]);
        let link = json!({"type": "derived-from", "sessions": [{"id": old, "via": "clear"}]});
        let p = d.write(&format!("{new}.jsonl"), &[vec![link.clone()]]);
        let since = chrono::Utc::now().timestamp_millis() - MIN;
        assert_eq!(cleared_from(&p).unwrap().as_deref(), Some(old));
        // The same with times of today.
        let now = |v: Vec<Value>| -> Vec<Value> {
            v.into_iter()
                .map(|mut e| {
                    e["timestamp"] = json!(chrono::Utc::now().to_rfc3339());
                    e
                })
                .collect()
        };
        d.write(&format!("{old}.jsonl"), &[now(cron("a"))]);
        let soon = chrono::Utc::now().timestamp_millis() + MIN;
        assert!(alive(&p, since, soon).unwrap().is_some());
        // Deleted after the `/clear`.
        let gone = now(call(2, "CronDelete", json!({}), json!({"id": "a"})));
        let p = d.write(&format!("{new}.jsonl"), &[vec![link], gone]);
        assert_eq!(alive(&p, since, soon).unwrap(), None);
        // A subagent's Monitor.
        let mon = call(
            1,
            "Monitor",
            json!({}),
            json!({"taskId": "m", "persistent": true}),
        );
        let main = d.write("c.jsonl", &[]);
        d.write("c/subagents/agent-1.jsonl", &[now(mon)]);
        assert!(alive(&main, since, soon).unwrap().is_some());
    }
}
