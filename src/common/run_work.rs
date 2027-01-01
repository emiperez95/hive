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
//! In doubt one is alive: a result that can't be read, a time that is only just over.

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

/// The tools that start such work or end it.
const TOOLS: [&str; 5] = [
    "ScheduleWakeup",
    "CronCreate",
    "CronDelete",
    "Monitor",
    "TaskStop",
];

/// Something that the end of this run would end.
#[derive(Debug, Clone, PartialEq)]
pub struct Alive {
    /// In words.
    pub what: String,
    /// It is known to be on, not only possible: a result or a time could not be read. Enough to
    /// keep a Claude awake, not to say that it works.
    pub sure: bool,
}

/// What the end of this run would end, or `None`. `transcript`: the
/// conversation's file. `started_ms`: when its process started (epoch ms).
pub fn alive(transcript: &Path, started_ms: i64, now_ms: i64) -> Result<Option<Alive>> {
    let mut chain = vec![transcript.to_path_buf()];
    while let Some(id) = cleared_from(&chain[chain.len() - 1])? {
        let before = transcript.with_file_name(format!("{id}.jsonl"));
        // Not there, or not written in this run: nothing of this run is in it.
        if chain.contains(&before) || !written_since(&before, started_ms)? {
            break;
        }
        if chain.len() > MAX_CLEARED {
            bail!("it was cleared too often to follow");
        }
        chain.push(before);
    }
    // Oldest first: what one conversation started, a later one may have ended.
    let mut work = Work::default();
    for file in chain.iter().rev() {
        for sub in subagents(file, started_ms)? {
            work.read(&sub, started_ms)?;
        }
        work.read(file, started_ms)?;
    }
    Ok(work.alive(now_ms))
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
fn subagents(transcript: &Path, started_ms: i64) -> Result<Vec<PathBuf>> {
    let mut dirs = vec![transcript.with_extension("").join("subagents")];
    let mut out = Vec::new();
    while let Some(dir) = dirs.pop() {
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
            } else if path.extension().is_some_and(|e| e == "jsonl")
                && written_since(&path, started_ms)?
            {
                out.push(path);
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
    /// `tool_use` id → what was called, until its result is read.
    calls: HashMap<String, (String, String)>,
    wakeups: Vec<Until>,
    crons: HashMap<String, (String, Until)>,
    monitors: HashMap<String, (String, Until)>,
}

impl Work {
    /// Add what `file` tells of this run.
    fn read(&mut self, file: &Path, started_ms: i64) -> Result<()> {
        each_line(file, |t| {
            let wanted = TOOLS.iter().any(|w| t.contains(w))
                || t.contains("<task-notification>")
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
        // The end of a Monitor is told in whichever entry the notice was queued as. One that
        // only brings an event has no status.
        if matches!(kind, "user" | "queue-operation" | "attachment")
            && text.contains("<task-notification>")
            && text.contains("<status>")
        {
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
                        self.calls
                            .insert(id.into(), (name.into(), what.chars().take(60).collect()));
                    }
                }
                ("user", Some("tool_result")) => {
                    let id = b["tool_use_id"].as_str().unwrap_or_default();
                    let call = self.calls.remove(id);
                    if let Some((name, what)) = call.filter(|_| b["is_error"] != true) {
                        self.result(&name, id, what, &entry["toolUseResult"], at);
                    }
                }
                _ => {}
            }
        }
    }

    /// `call`: the id of the call. What is started under no readable id of its own goes by
    /// that one, so nothing takes it for ended.
    fn result(&mut self, name: &str, call: &str, what: String, r: &Value, at: Option<i64>) {
        let id = |key: &str| r[key].as_str().unwrap_or(call).to_string();
        match name {
            "ScheduleWakeup" if r["stopped"] == true => self.wakeups.clear(),
            "ScheduleWakeup" => self.wakeups.push(r["scheduledFor"].as_i64()),
            "CronCreate" => {
                let lives = CRON_DAYS * 24 * 3_600_000;
                let until = match r["recurring"].as_bool() {
                    Some(true) => at.map(|t| t + lives),
                    Some(false) => r["nextFireAt"].as_i64(),
                    None => None,
                };
                let when = r["humanSchedule"].as_str().unwrap_or("its schedule");
                self.crons.insert(id("id"), (when.to_string(), until));
            }
            "CronDelete" => drop(self.crons.remove(&id("id"))),
            "Monitor" => {
                let until = match r["persistent"].as_bool() {
                    Some(true) => Some(NEVER),
                    Some(false) => r["timeoutMs"].as_i64().zip(at).map(|(ms, t)| t + ms),
                    None => None,
                };
                self.monitors.insert(id("taskId"), (what, until));
            }
            "TaskStop" => drop(self.monitors.remove(&id("task_id"))),
            _ => {}
        }
    }

    fn alive(&self, now_ms: i64) -> Option<Alive> {
        let on = |until: &Until| until.is_some_and(|t| t + SLACK_MS > now_ms);
        let found = |what, sure| Some(Alive { what, sure });
        // What is known to be on first: one that can't be told must not hide it.
        if let Some(what) = self.first(on) {
            return found(what, true);
        }
        // Asked for, and no result: it may be on.
        let starts = ["ScheduleWakeup", "CronCreate", "Monitor"];
        if let Some((name, _)) = self.calls.values().find(|(n, _)| starts.contains(&&**n)) {
            return found(format!("its {name} has no result that can be read"), false);
        }
        found(self.first(Option::is_none)?, false)
    }

    /// One whose end is as `wanted`, in words.
    fn first(&self, wanted: impl Fn(&Until) -> bool) -> Option<String> {
        if self.wakeups.iter().any(&wanted) {
            return Some("a wakeup is scheduled (a /loop, or ScheduleWakeup)".into());
        }
        if let Some((when, _)) = self.crons.values().find(|(_, u)| wanted(u)) {
            return Some(format!("a session cron or /loop is on ({when})"));
        }
        let (what, _) = self.monitors.values().find(|(_, u)| wanted(u))?;
        Some(format!("a Monitor is watching ({what})"))
    }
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
        alive(p, START, START + min * MIN).unwrap().map(|a| a.what)
    }

    fn sure(p: &Path, min: i64) -> bool {
        alive(p, START, START + min * MIN).unwrap().unwrap().sure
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
        assert!(at(&p, 5).unwrap().contains("wakeup") && sure(&p, 5));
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

    #[test]
    fn a_cron_is_alive_until_it_is_deleted_and_a_one_shot_until_it_fired() {
        let d = Dir::new("cron");
        let made =
            json!({"id": "dc5c4397", "humanSchedule": "Every hour at :23", "recurring": true});
        let set = call(1, "CronCreate", json!({}), made);
        let p = d.write("a.jsonl", std::slice::from_ref(&set));
        assert!(at(&p, 60 * 24).unwrap().contains("Every hour at :23") && sure(&p, 5));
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
        assert!(at(&p, 5).unwrap().contains("watch CI") && sure(&p, 5));
        assert_eq!(at(&p, 42), None, "its timeout is over");
        assert!(sure(&d.write("b.jsonl", &[set(true)]), 60 * 24));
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
            let p = d.write("a.jsonl", &[only.clone()]);
            assert!(at(&p, 5).unwrap().contains(name) && !sure(&p, 5));
            // One that is known to be on is not hidden by it.
            let r = json!({"taskId": "m", "persistent": true});
            let on = call(2, "Monitor", json!({"description": "watch CI"}), r);
            let p = d.write("a.jsonl", &[only, on]);
            assert!(at(&p, 5).unwrap().contains("watch CI") && sure(&p, 5));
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
        assert!(!sure(&d.write("b.jsonl", &[odd]), 60 * 24 * 30));
        for name in ["CronCreate", "Monitor"] {
            let odd = call(1, name, json!({}), json!("a new format"));
            assert!(!sure(&d.write("c.jsonl", &[odd]), 5), "{name}");
        }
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
