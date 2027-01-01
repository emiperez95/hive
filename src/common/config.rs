//! `~/.hive/config.toml` — global hive settings.
//!
//! What hive does by itself (`[web]` autostart, `[sleep]`, `[greeting]`), other machines
//! (`[[remotes]]`) and prices. Kept separate from `projects.toml` (the project registry) so unrelated settings
//! don't churn that file. Loading is best-effort: a missing or malformed file
//! yields defaults (every feature off), never an error.

use serde::{Deserialize, Serialize};

use crate::common::persistence::hive_home;

/// The reserved tmux session name hive uses to host an autostarted web server.
/// Filtered out of every session listing (see `common::tmux`) so it never shows
/// up as a switch/cycle target in the TUI, the web dashboard, or `hive start`.
pub const WEB_SESSION: &str = "__hive_web";

/// The reserved tmux session that holds the ssh windows attached to conversations on
/// OTHER machines (`common::remote`; the name is the earlier build's, so a
/// window it left open is found again). Hidden like [`WEB_SESSION`]: a conversation that
/// lives elsewhere has exactly one row, `"<session> @<host>"`.
pub const REMOTE_SESSION: &str = "__hive_remote";

/// Prefix of the short-lived sessions another machine's attach windows create HERE: one
/// per attach, grouped with the session being looked at (`common::remote`). They hold no
/// windows of their own and go when the viewer disconnects.
pub const VIEW_SESSION_PREFIX: &str = "__hive_view_";

/// Sessions that are hive's own plumbing, never a place work happens.
pub fn is_hidden_session(name: &str) -> bool {
    name == WEB_SESSION || name == REMOTE_SESSION || name.starts_with(VIEW_SESSION_PREFIX)
}

fn default_web_port() -> u16 {
    8375
}

/// The `[web]` block of `config.toml`.
#[derive(Debug, Clone, Deserialize)]
pub struct WebConfig {
    /// Auto-start `hive web` (as the detached `WEB_SESSION` tmux session) the
    /// first time the TUI opens and nothing is already listening on `port`.
    /// Default **off**: it binds `0.0.0.0:<port>`, a LAN-exposed surface, so it
    /// must be opted into explicitly.
    #[serde(default)]
    pub autostart: bool,
    /// Port the autostarted server listens on (matches `hive web --port`).
    #[serde(default = "default_web_port")]
    pub port: u16,
    /// TTS read-aloud host, passed through as `--tts-host`. Off when unset.
    #[serde(default)]
    pub tts_host: Option<String>,
    /// Address the dashboard binds to (`hive web --bind` wins over it). Default `0.0.0.0`:
    /// the phone, and another machine's remote view, reach it over the LAN. `127.0.0.1`
    /// takes it off the network — it is then reached through an ssh forward.
    #[serde(default)]
    pub bind: Option<String>,
    /// How long a CLOSED conversation stays in what this machine reports to another
    /// (`GET /api/registry`), in days since its last activity. Running and frozen ones are
    /// always reported.
    #[serde(default = "default_export_closed_days")]
    pub export_closed_days: u32,
    /// Close the local window attached to a remote conversation after this many minutes
    /// without being on anyone's screen (see `remote::AttachIdle`). `0` = never. Only the
    /// window on this machine goes; opening the conversation again reconnects.
    #[serde(default = "default_attach_idle_minutes")]
    pub attach_idle_minutes: u32,
}

fn default_export_closed_days() -> u32 {
    14
}

fn default_attach_idle_minutes() -> u32 {
    30
}

impl Default for WebConfig {
    fn default() -> Self {
        WebConfig {
            autostart: false,
            port: default_web_port(),
            tts_host: None,
            bind: None,
            export_closed_days: default_export_closed_days(),
            attach_idle_minutes: default_attach_idle_minutes(),
        }
    }
}

/// One `[[remotes]]` entry: another machine running hive, whose conversations are listed
/// here (see `common::federation`).
///
/// Every field but `name` is optional on purpose. `HiveConfig::load` answers a parse error
/// with the defaults for the WHOLE file, so one half-written remote would otherwise switch
/// off autostart and pricing too.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteConfig {
    /// Short name, shown as `@name` on every row of that machine.
    pub name: String,
    /// ssh target (`user@host`). Not used to LIST conversations: it is what the attach
    /// window connects to when one is opened (`common::remote`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ssh: String,
    /// That machine's dashboard (`http://host:8375`). A remote without one lists nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// Read from a config the earlier build wrote, and not used: nothing here runs
    /// `hive` on the other machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hive_path: Option<String>,
}

/// A remote's name ends up in a file name (`cache/remote-<name>.json`), in a session name
/// (`"<session> @<name>"`) and in a tmux window name, so it is a plain word.
pub fn valid_remote_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `text` without the `[[remotes]]` block named `name`, or `None` when there is none.
/// Text surgery rather than a re-serialise, so comments and every other table survive.
pub fn without_remote(text: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let is_header = |l: &str| l.trim_start().starts_with('[');
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim() != "[[remotes]]" {
            i += 1;
            continue;
        }
        let end = (i + 1..lines.len())
            .find(|&j| is_header(lines[j]))
            .unwrap_or(lines.len());
        let block = lines[i..end].join("\n");
        #[derive(Deserialize)]
        struct Only {
            #[serde(default)]
            remotes: Vec<RemoteConfig>,
        }
        let named = toml::from_str::<Only>(&block)
            .map(|o| o.remotes.iter().any(|r| r.name == name))
            .unwrap_or(false);
        if named {
            // Take the blank lines that led up to the block with it.
            let mut start = i;
            while start > 0 && lines[start - 1].trim().is_empty() {
                start -= 1;
            }
            let mut out: Vec<&str> = lines[..start].to_vec();
            out.extend_from_slice(&lines[end..]);
            let mut s = out.join("\n");
            if !s.is_empty() {
                s.push('\n');
            }
            return Some(s);
        }
        i = end;
    }
    None
}

/// Per-million-token rates for one model, as published by the vendor.
///
/// All four classes are separate because they are priced separately and differ by
/// more than an order of magnitude — a cache read is a fraction of a fresh input
/// token, and on a long conversation cache reads dominate the token count while
/// contributing a small share of the bill.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq)]
pub struct ModelPrice {
    /// USD per million fresh input tokens.
    #[serde(default)]
    pub input: f64,
    /// USD per million output tokens.
    #[serde(default)]
    pub output: f64,
    /// USD per million tokens written to the prompt cache.
    #[serde(default)]
    pub cache_write: f64,
    /// USD per million tokens read from the prompt cache.
    #[serde(default)]
    pub cache_read: f64,
}

/// What hive does by itself with a conversation nobody uses (`common::auto_sleep`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AutoSleep {
    #[default]
    Off,
    /// Write down what it would do, and do nothing.
    Log,
    On,
}

/// The `[sleep]` block of `config.toml`. A value that is not understood turns automatic sleep
/// off, and is named in `problem`: it must not end a Claude, nor cost the rest of the file.
#[derive(Debug, Clone, Deserialize)]
#[serde(from = "RawSleep")]
pub struct SleepConfig {
    /// `"on"`, `"log"` or `"off"` (the default).
    pub auto: AutoSleep,
    /// Unused for at least this long. A cache lives an hour, but some only five minutes.
    pub after_minutes: u32,
    pub problem: Option<String>,
}

#[derive(Deserialize)]
struct RawSleep {
    #[serde(default)]
    auto: Option<toml::Value>,
    #[serde(default)]
    after_minutes: Option<toml::Value>,
}

impl From<RawSleep> for SleepConfig {
    fn from(raw: RawSleep) -> Self {
        let mut c = SleepConfig::default();
        match raw.auto.as_ref().map(|v| (v, v.as_str())) {
            None | Some((_, Some("off"))) => {}
            Some((_, Some("log"))) => c.auto = AutoSleep::Log,
            Some((_, Some("on"))) => c.auto = AutoSleep::On,
            Some((v, _)) => {
                c.problem = Some(format!("auto = {v} is not \"on\", \"log\" or \"off\""))
            }
        }
        if let Some(v) = raw.after_minutes {
            match v.as_integer().and_then(|n| u32::try_from(n).ok()) {
                Some(n) => c.after_minutes = n,
                None => {
                    c.auto = AutoSleep::Off;
                    c.problem = Some(format!("after_minutes = {v} is not a number of minutes"));
                }
            }
        }
        c
    }
}

impl SleepConfig {
    pub fn min_idle(&self) -> std::time::Duration {
        std::time::Duration::from_secs(u64::from(self.after_minutes) * 60)
    }
}

impl Default for SleepConfig {
    fn default() -> Self {
        SleepConfig {
            auto: AutoSleep::Off,
            after_minutes: 60,
            problem: None,
        }
    }
}

/// The efforts `claude --effort` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Effort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub fn name(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

/// Could `m` be a model's name or id? A leading `-` would be read by `claude` as an option.
pub fn is_model_name(m: &str) -> bool {
    !m.is_empty()
        && !m.starts_with('-')
        && m.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._[]:@/".contains(c))
}

/// A `[[greeting]]` of `config.toml`: a conversation that hive opens once a day in a project
/// (`cli::greeting`). One with a value that is not understood is off, and says so in `problem`.
#[derive(Debug, Clone, PartialEq)]
pub struct GreetingConfig {
    /// The key of a registered project.
    pub project: String,
    /// What the conversation is told: a file of that project, by its path from there.
    pub prompt_file: String,
    /// From when on, by the local clock.
    pub after: chrono::NaiveTime,
    pub model: String,
    pub effort: Effort,
    pub problem: Option<String>,
}

impl GreetingConfig {
    /// What its problems go by.
    pub fn name(&self) -> &str {
        match &*self.project {
            "" => "(no project)",
            p => p,
        }
    }

    fn read(value: &toml::Value) -> Self {
        let mut g = GreetingConfig {
            project: String::new(),
            prompt_file: String::new(),
            after: chrono::NaiveTime::from_hms_opt(5, 0, 0).unwrap_or_default(),
            model: "sonnet".into(),
            effort: Effort::Medium,
            problem: None,
        };
        if let Err(problem) = g.fill(value) {
            g.problem = Some(problem);
        }
        g
    }

    fn fill(&mut self, value: &toml::Value) -> Result<(), String> {
        let table = value
            .as_table()
            .ok_or_else(|| format!("greeting = {value} is not a table"))?;
        // First: the others are then told under its name.
        if let Some(p) = table.get("project").and_then(|v| v.as_str()) {
            self.project = p.trim().to_string();
        }
        for (key, v) in table {
            let odd = |what: &str| format!("{key} = {v} is not {what}");
            let text = v.as_str().map(str::trim).filter(|t| !t.is_empty());
            match key.as_str() {
                "project" => drop(text.ok_or_else(|| odd("a project's key"))?),
                "prompt_file" => {
                    let inside = |p: &&str| {
                        let mut parts = std::path::Path::new(p).components();
                        parts.all(|c| matches!(c, std::path::Component::Normal(_)))
                    };
                    self.prompt_file = text
                        .filter(inside)
                        .ok_or_else(|| odd("the path of a file inside the project"))?
                        .to_string();
                }
                "after" => {
                    self.after = text
                        .and_then(|t| chrono::NaiveTime::parse_from_str(t, "%H:%M").ok())
                        .ok_or_else(|| odd("a time like \"05:00\""))?;
                }
                "model" => {
                    self.model = text
                        .filter(|m| is_model_name(m))
                        .ok_or_else(|| odd("a model's name or id"))?
                        .to_string();
                }
                "effort" => {
                    let all = <Effort as clap::ValueEnum>::value_variants();
                    self.effort =
                        *all.iter().find(|e| text == Some(e.name())).ok_or_else(|| {
                            let names: Vec<&str> = all.iter().map(|e| e.name()).collect();
                            odd(&format!("one of {}", names.join(", ")))
                        })?;
                }
                // `affter = "07:00"` would otherwise open it at five, and nothing would say so.
                _ => return Err(format!("{key} is not a setting of it")),
            }
        }
        for (key, value) in [
            ("project", &self.project),
            ("prompt_file", &self.prompt_file),
        ] {
            if value.is_empty() {
                return Err(format!("{key} is missing"));
            }
        }
        Ok(())
    }
}

/// `[greeting]`, or `[[greeting]]` for several. Never an error: that would cost the rest of the
/// file.
fn read_greetings<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<GreetingConfig>, D::Error> {
    let value = toml::Value::deserialize(d)?;
    let mut all: Vec<GreetingConfig> = match &value {
        toml::Value::Array(all) => all.iter().map(GreetingConfig::read).collect(),
        one => vec![GreetingConfig::read(one)],
    };
    // What was opened is on record by project, so there is one for each.
    let mut seen = std::collections::HashSet::new();
    for g in &mut all {
        if !g.project.is_empty() && !seen.insert(g.project.clone()) {
            g.problem = Some("it is the second one for this project".into());
        }
    }
    Ok(all)
}

/// The parsed `config.toml`. Unknown tables (e.g. a legacy `[defaults]`) are
/// ignored, so this can grow without disturbing what's already on disk.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct HiveConfig {
    #[serde(default)]
    pub web: WebConfig,
    #[serde(default)]
    pub sleep: SleepConfig,
    /// None unless it is there.
    #[serde(default, rename = "greeting", deserialize_with = "read_greetings")]
    pub greetings: Vec<GreetingConfig>,
    /// `[[remotes]]` — the other machines whose conversations are listed here.
    #[serde(default)]
    pub remotes: Vec<RemoteConfig>,
    /// `[pricing.<model>]` blocks. **Ships empty on purpose.**
    ///
    /// Transcripts carry token counts but no cost, so a dollar figure requires a
    /// rate table — and a built-in one would be wrong the moment a model ships or
    /// a price changes, while looking authoritative. Unpriced models report tokens
    /// and omit cost rather than guessing. Keys match a model id exactly, else by
    /// longest substring, so `[pricing.opus]` covers every opus variant.
    #[serde(default)]
    pub pricing: std::collections::BTreeMap<String, ModelPrice>,
}

impl HiveConfig {
    /// The rate for `model`: an exact key, else the longest key contained in the
    /// model id. Longest-match keeps `opus` and `opus-5` unambiguous when both are
    /// configured.
    pub fn price_for(&self, model: &str) -> Option<&ModelPrice> {
        if let Some(p) = self.pricing.get(model) {
            return Some(p);
        }
        self.pricing
            .iter()
            .filter(|(k, _)| !k.is_empty() && model.contains(k.as_str()))
            .max_by_key(|(k, _)| k.len())
            .map(|(_, p)| p)
    }

    /// Cost in USD of one model's spend, or `None` when that model has no rate.
    ///
    /// Each class is priced at its own rate — they differ by more than an order of
    /// magnitude, so applying one blended rate would be arbitrary.
    pub fn cost_of(&self, model: &str, u: &crate::common::usage::ModelUsage) -> Option<f64> {
        let p = self.price_for(model)?;
        let per = |tokens: u64, rate: f64| (tokens as f64) * rate / 1_000_000.0;
        Some(
            per(u.input, p.input)
                + per(u.output, p.output)
                + per(u.cache_write, p.cache_write)
                + per(u.cache_read, p.cache_read),
        )
    }

    /// Per-bucket, per-model cost: `(main, sidechain, unpriced models)`.
    ///
    /// Main and sidechain are priced separately rather than merged so the display
    /// can put a figure on each row — including the subagent rows, which is the
    /// number that says whether fanning out paid for itself.
    #[allow(clippy::type_complexity)]
    pub fn cost_breakdown(
        &self,
        usage: &crate::common::usage::ConversationUsage,
    ) -> (
        std::collections::BTreeMap<String, f64>,
        std::collections::BTreeMap<String, f64>,
        Vec<String>,
    ) {
        let mut main = std::collections::BTreeMap::new();
        let mut side = std::collections::BTreeMap::new();
        let mut unpriced: Vec<String> = Vec::new();

        for (map, out) in [(&usage.main, &mut main), (&usage.sidechain, &mut side)] {
            for (model, u) in map {
                match self.cost_of(model, u) {
                    Some(c) => {
                        out.insert(model.clone(), c);
                    }
                    None if !u.is_empty() && !unpriced.contains(model) => {
                        unpriced.push(model.clone())
                    }
                    None => {}
                }
            }
        }
        unpriced.sort();
        (main, side, unpriced)
    }
}

impl HiveConfig {
    /// Like [`HiveConfig::load`], but silent, and **`None` — not defaults — when the file
    /// is there and cannot be read as a config** (caught mid-edit, say). For callers on a
    /// timer: the remote pollers re-read the file every few seconds, under a TUI that owns
    /// the screen, and "no remotes" read from a half-written file would drop every remote
    /// row and its snapshot. A missing file IS a config with nothing in it.
    pub fn load_quiet() -> Option<Self> {
        let path = hive_home()?.join("config.toml");
        Self::read_quiet(std::fs::read_to_string(&path))
    }

    fn read_quiet(file: std::io::Result<String>) -> Option<Self> {
        match file {
            Ok(text) => toml::from_str(&text).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Self::default()),
            Err(_) => None,
        }
    }

    /// Load `~/.hive/config.toml`. Missing file or parse error → defaults (with a warning
    /// on a parse error).
    pub fn load() -> Self {
        let Some(path) = hive_home().map(|p| p.join("config.toml")) else {
            return Self::default();
        };
        let Ok(content) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        toml::from_str(&content).unwrap_or_else(|e| {
            eprintln!("Warning: failed to parse {}: {}", path.display(), e);
            Self::default()
        })
    }
}

impl HiveConfig {
    fn path() -> anyhow::Result<std::path::PathBuf> {
        hive_home()
            .map(|p| p.join("config.toml"))
            .ok_or_else(|| anyhow::anyhow!("cannot determine home directory"))
    }

    pub fn remote(&self, name: &str) -> Option<&RemoteConfig> {
        self.remotes.iter().find(|r| r.name == name)
    }

    /// Append a `[[remotes]]` block to `config.toml`. Appended as text, not re-serialised,
    /// so the file's comments and every other table stay as written.
    pub fn add_remote(remote: &RemoteConfig) -> anyhow::Result<()> {
        use std::io::Write;
        if !valid_remote_name(&remote.name) {
            anyhow::bail!(
                "'{}' is not a usable name: letters, digits, '-' and '_' only",
                remote.name
            );
        }
        if Self::load().remote(&remote.name).is_some() {
            anyhow::bail!("remote '{}' already exists", remote.name);
        }
        let path = Self::path()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        #[derive(Serialize)]
        struct One<'a> {
            remotes: [&'a RemoteConfig; 1],
        }
        let block = toml::to_string(&One { remotes: [remote] })?;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let existing_len = f.metadata()?.len();
        write!(f, "{}{}", if existing_len > 0 { "\n" } else { "" }, block)?;
        Ok(())
    }

    /// Remove the `[[remotes]]` block named `name` (write `.tmp`, rename).
    pub fn remove_remote(name: &str) -> anyhow::Result<()> {
        let path = Self::path()?;
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let Some(next) = without_remote(&text, name) else {
            anyhow::bail!("no remote named '{name}' (see `hive remote list`)");
        };
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, next)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A config written for the earlier build (`remote-boxes`): `hive_path` on a remote,
    /// `accept_boxes` under `[web]`, a `[sandbox]` table. All of it must load.
    const OLD_BUILD_CONFIG: &str = r#"
[defaults]
startup_command = "claude -c"

[web]
autostart = true
port = 8375
accept_boxes = true

[sandbox]
enabled = true
allow_write = ["/tmp"]

[pricing.opus]
input = 5.0

[[remotes]]
name = "pc"
ssh = "me@pc.local"
api = "http://pc.local:8375"

[[remotes]]
name = "homeserver"
ssh = "me@10.0.0.9"
api = "http://10.0.0.9:8375"
hive_path = "/Users/me/.local/bin/hive-boxes"
"#;

    #[test]
    fn automatic_sleep_is_off_unless_a_known_word_turns_it_on() {
        let auto = |text: &str| toml::from_str::<HiveConfig>(text).unwrap().sleep;
        assert_eq!(auto("").auto, AutoSleep::Off);
        assert_eq!(auto("").after_minutes, 60);
        assert_eq!(auto("[sleep]\nafter_minutes = 90").auto, AutoSleep::Off);
        assert_eq!(auto("[sleep]\nauto = \"log\"").auto, AutoSleep::Log);
        assert_eq!(auto("[sleep]\nauto = \"on\"").auto, AutoSleep::On);
        // And the rest of the file is still read.
        for odd in ["true", "\"always\"", "3"] {
            let c: HiveConfig =
                toml::from_str(&format!("[web]\nport = 9\n[sleep]\nauto = {odd}")).unwrap();
            assert_eq!((c.sleep.auto, c.web.port), (AutoSleep::Off, 9), "{odd}");
            assert!(c.sleep.problem.unwrap().contains(odd), "{odd}");
        }
        for odd in ["-5", "\"60\"", "1.5"] {
            let text = format!("[web]\nport = 9\n[sleep]\nauto = \"on\"\nafter_minutes = {odd}");
            let c: HiveConfig = toml::from_str(&text).unwrap();
            assert_eq!((c.sleep.auto, c.web.port), (AutoSleep::Off, 9), "{odd}");
            assert!(c.sleep.problem.unwrap().contains(odd), "{odd}");
        }
    }

    #[test]
    fn a_greeting_is_off_unless_it_is_there_and_every_value_is_understood() {
        let read = |text: &str| -> Vec<GreetingConfig> {
            let c: HiveConfig = toml::from_str(&format!("{text}\n[web]\nport = 9")).unwrap();
            // The rest of the file is still read.
            assert_eq!(c.web.port, 9, "{text}");
            c.greetings
        };
        assert!(read("").is_empty());
        let least = "[greeting]\nproject = \"secretary\"\nprompt_file = \"docs/greeting.md\"";
        let g = read(least).remove(0);
        assert_eq!(
            (&*g.project, &*g.prompt_file, &*g.model, g.effort),
            ("secretary", "docs/greeting.md", "sonnet", Effort::Medium)
        );
        assert_eq!(
            (g.after.to_string().as_str(), g.problem),
            ("05:00:00", None)
        );
        let all = format!("{least}\nafter = \"6:30\"\nmodel = \"opus[1m]\"\neffort = \"high\"");
        let g = read(&all).remove(0);
        assert_eq!(
            (&*g.after.to_string(), &*g.model, g.effort, g.problem),
            ("06:30:00", "opus[1m]", Effort::High, None)
        );

        for odd in [
            "after = \"25:00\"",
            "after = 5",
            "after = 05:00:00",
            "model = \"-x\"",
            "model = \"a b\"",
            "effort = \"lots\"",
            "affter = \"07:00\"",
        ] {
            let g = read(&format!("{least}\n{odd}")).remove(0);
            let key = odd.split(' ').next().unwrap();
            assert!(g.problem.unwrap().contains(key), "{odd}");
            assert_eq!(g.project, "secretary");
        }
        for odd in [
            "/etc/passwd",
            "../x.md",
            "docs/../../x",
            "~/x/../y",
            "",
            ".",
        ] {
            let text = format!("[greeting]\nproject = \"p\"\nprompt_file = \"{odd}\"");
            let problem = read(&text).remove(0).problem.unwrap();
            assert!(problem.contains("prompt_file"), "{odd}: {problem}");
        }
        assert!(read("[greeting]")
            .remove(0)
            .problem
            .unwrap()
            .contains("project"));
        assert!(read("greeting = true").remove(0).problem.is_some());
    }

    #[test]
    fn several_greetings_are_one_for_each_project_and_a_wrong_one_stops_no_other() {
        let one = |p: &str| format!("[[greeting]]\nproject = \"{p}\"\nprompt_file = \"g.md\"\n");
        let text = [
            one("a"),
            one("b"),
            one("a"),
            one("c") + "after = 1\n",
            one("d"),
        ]
        .concat();
        let c: HiveConfig = toml::from_str(&text).unwrap();
        let off: Vec<bool> = c.greetings.iter().map(|g| g.problem.is_some()).collect();
        assert_eq!(off, [false, false, true, true, false]);
    }

    #[test]
    fn a_config_written_by_the_earlier_build_loads_whole() {
        let c: HiveConfig = toml::from_str(OLD_BUILD_CONFIG).unwrap();
        assert!(c.web.autostart, "the rest of the file is not lost");
        assert_eq!(c.pricing.len(), 1);
        assert_eq!(c.remotes.len(), 2);
        assert_eq!(c.remotes[0].name, "pc");
        assert_eq!(
            c.remote("homeserver").unwrap().hive_path.as_deref(),
            Some("/Users/me/.local/bin/hive-boxes")
        );
        assert_eq!(c.web.export_closed_days, 14);
        assert!(c.web.bind.is_none());
    }

    #[test]
    fn a_remote_missing_everything_but_its_name_does_not_cost_the_whole_file() {
        let c: HiveConfig =
            toml::from_str("[web]\nautostart = true\n\n[[remotes]]\nname = \"x\"\n").unwrap();
        assert!(c.web.autostart);
        assert!(c.remotes[0].api.is_none() && c.remotes[0].ssh.is_empty());
    }

    #[test]
    fn removing_a_remote_leaves_every_other_line_as_written() {
        let out = without_remote(OLD_BUILD_CONFIG, "pc").unwrap();
        assert!(!out.contains("pc.local"));
        assert!(out.contains("hive-boxes") && out.contains("[sandbox]"));
        let c: HiveConfig = toml::from_str(&out).unwrap();
        assert_eq!(c.remotes.len(), 1);
        // The last block, and a name that is not there.
        let out = without_remote(&out, "homeserver").unwrap();
        assert!(!out.contains("[[remotes]]") && out.contains("[pricing.opus]"));
        assert!(without_remote(&out, "homeserver").is_none());
    }

    #[test]
    fn a_remote_name_is_a_plain_word() {
        for ok in ["pc", "home-server", "mini_2"] {
            assert!(valid_remote_name(ok), "{ok}");
        }
        for bad in ["", "a b", "../x", "a/b", "x@y", "é", "a:b"] {
            assert!(!valid_remote_name(bad), "{bad}");
        }
    }

    #[test]
    fn hive_plumbing_sessions_are_hidden() {
        assert!(is_hidden_session(WEB_SESSION) && is_hidden_session(REMOTE_SESSION));
        assert!(is_hidden_session("__hive_view_2_4242"));
        assert!(!is_hidden_session("🐝 hive"));
    }

    #[test]
    fn defaults_are_feature_off() {
        let c = HiveConfig::default();
        assert!(!c.web.autostart, "autostart is opt-in");
        assert_eq!(c.web.port, 8375);
        assert!(c.web.tts_host.is_none());
    }

    #[test]
    fn empty_toml_parses_to_defaults() {
        let c: HiveConfig = toml::from_str("").unwrap();
        assert!(!c.web.autostart);
        assert_eq!(c.web.port, 8375);
    }

    #[test]
    fn ignores_unrelated_legacy_tables() {
        // The `[defaults]` block older installs carry must not break parsing.
        let c: HiveConfig = toml::from_str(
            "[defaults]\nprojects_dir = \"~/x\"\nemoji = \"📁\"\n\n[web]\nautostart = true\n",
        )
        .unwrap();
        assert!(c.web.autostart);
        assert_eq!(c.web.port, 8375, "port falls back to its default");
    }

    #[test]
    fn pricing_defaults_to_empty_so_nothing_is_guessed() {
        let c = HiveConfig::default();
        assert!(c.pricing.is_empty());
        assert!(c.price_for("claude-opus-5").is_none());
    }

    #[test]
    fn price_lookup_prefers_exact_then_longest_substring() {
        let c: HiveConfig = toml::from_str(
            "[pricing.opus]\ninput = 1.0\n\n[pricing.\"claude-opus-5\"]\ninput = 2.0\n\n[pricing.sonnet]\ninput = 3.0\n",
        )
        .unwrap();
        assert_eq!(
            c.price_for("claude-opus-5").unwrap().input,
            2.0,
            "exact wins"
        );
        assert_eq!(
            c.price_for("claude-opus-4-1").unwrap().input,
            1.0,
            "falls back to the family key"
        );
        assert_eq!(c.price_for("claude-sonnet-5").unwrap().input, 3.0);
        assert!(c.price_for("claude-fable-5-1").is_none());
    }

    #[test]
    fn cost_prices_each_class_separately() {
        let c: HiveConfig = toml::from_str(
            "[pricing.m]\ninput = 10.0\noutput = 100.0\ncache_write = 20.0\ncache_read = 1.0\n",
        )
        .unwrap();
        let mut u = crate::common::usage::ConversationUsage::default();
        crate::common::usage::accumulate_line(
            r#"{"type":"assistant","message":{"model":"m","usage":{"input_tokens":1000000,"output_tokens":1000000,"cache_creation_input_tokens":1000000,"cache_read_input_tokens":1000000}}}"#,
            &mut u,
        );
        let (main, side, unpriced) = c.cost_breakdown(&u);
        assert_eq!(main.get("m"), Some(&131.0));
        assert!(side.is_empty());
        assert!(unpriced.is_empty());
    }

    #[test]
    fn sidechain_is_priced_on_its_own_row() {
        let c: HiveConfig = toml::from_str("[pricing.m]\noutput = 10.0\n").unwrap();
        let mut u = crate::common::usage::ConversationUsage::default();
        crate::common::usage::accumulate_line(
            r#"{"type":"assistant","message":{"model":"m","usage":{"output_tokens":1000000}}}"#,
            &mut u,
        );
        crate::common::usage::accumulate_line(
            r#"{"type":"assistant","isSidechain":true,"message":{"model":"m","usage":{"output_tokens":2000000}}}"#,
            &mut u,
        );
        let (main, side, _) = c.cost_breakdown(&u);
        assert_eq!(main.get("m"), Some(&10.0));
        assert_eq!(side.get("m"), Some(&20.0), "subagent spend is priced apart");
    }

    #[test]
    fn unpriced_models_are_named_not_counted_as_zero() {
        let c: HiveConfig = toml::from_str("[pricing.known]\noutput = 10.0\n").unwrap();
        let mut u = crate::common::usage::ConversationUsage::default();
        for model in ["known", "mystery"] {
            crate::common::usage::accumulate_line(
                &format!(
                    r#"{{"type":"assistant","message":{{"model":"{model}","usage":{{"output_tokens":1000000}}}}}}"#
                ),
                &mut u,
            );
        }
        let (main, _, unpriced) = c.cost_breakdown(&u);
        assert_eq!(
            main.get("known"),
            Some(&10.0),
            "the priced model still reports"
        );
        assert!(
            !main.contains_key("mystery"),
            "no zero stands in for a missing rate"
        );
        assert_eq!(unpriced, vec!["mystery"], "the gap is named, not hidden");
    }

    #[test]
    fn cost_is_none_when_nothing_can_be_priced() {
        let c = HiveConfig::default();
        let mut u = crate::common::usage::ConversationUsage::default();
        crate::common::usage::accumulate_line(
            r#"{"type":"assistant","message":{"model":"x","usage":{"output_tokens":5}}}"#,
            &mut u,
        );
        let (main, side, unpriced) = c.cost_breakdown(&u);
        assert!(
            main.is_empty() && side.is_empty(),
            "no cost is reported at all"
        );
        assert_eq!(unpriced, vec!["x"]);
    }

    #[test]
    fn web_block_roundtrips() {
        let c: HiveConfig = toml::from_str(
            "[web]\nautostart = true\nport = 9000\ntts_host = \"http://10.0.0.2:9800\"\n",
        )
        .unwrap();
        assert!(c.web.autostart);
        assert_eq!(c.web.port, 9000);
        assert_eq!(c.web.tts_host.as_deref(), Some("http://10.0.0.2:9800"));
    }
    #[test]
    fn a_config_caught_half_written_is_none_and_a_missing_one_is_empty() {
        use std::io::{Error, ErrorKind};
        let ok = "[[remotes]]\nname = \"mini\"\nssh = \"me@mini\"\n";
        assert_eq!(
            HiveConfig::read_quiet(Ok(ok.into())).unwrap().remotes.len(),
            1
        );
        // No file: a config with nothing in it.
        let missing = HiveConfig::read_quiet(Err(Error::from(ErrorKind::NotFound)));
        assert!(missing.unwrap().remotes.is_empty());
        // Saved half-written, or unreadable: NOT "no remotes" — the pollers change nothing.
        assert!(HiveConfig::read_quiet(Ok("[[remotes]]\nname = \"mi".into())).is_none());
        assert!(HiveConfig::read_quiet(Err(Error::from(ErrorKind::PermissionDenied))).is_none());
    }
}
