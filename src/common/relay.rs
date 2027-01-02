//! Asking a project on another machine: `hive ask <project>@<remote>`, and everything that
//! carries the child's reports and messages back and forth. Over the ssh that `hive remote`
//! already has; no web endpoint, no API auth.
//!
//! The child runs there exactly like a local asked child: the remote's own `hive ask` starts
//! it (with `--from` = the manager here and `--child-id` = an id minted here), it reports with
//! `hive report` into ITS machine's inbox file for the manager, and asks with `hive msg parent`.
//! Nothing on that machine knows the manager is elsewhere. This machine:
//!
//! - **records the child first** (`reports_to`, `remote` on its overlay), like every spawn: a
//!   report can never arrive from a child nobody recorded;
//! - runs **one relay per (manager, remote)**, `hive relay pull` (detached, `flock`ed), that
//!   asks the remote for its inbox lines for the manager (`hive relay feed`) and appends the
//!   new ones to the local inbox, then starts the usual `hive deliver` — so the pointer,
//!   `hive inbox`, `hive wait` and the wake work as for a local child;
//! - **sends** a message to a child there (`hive msg --reply-to`, `hive msg child:<project>`)
//!   by appending it to the manager's outbox first, with `host` set (the queue), then posting
//!   it (`hive relay post`). The relay retries what was not posted.
//!
//! **Nothing is lost or delivered twice when ssh drops.** The remote is only read
//! (`relay feed` never moves a counter there); a cursor here (`<manager>.relay-<remote>.json`,
//! `pulled`) says how many of its lines were already seen, and is saved only after the lines
//! are appended. A line appended but not yet counted is recognized on the next pass by its
//! id (`same_line`), so it is not appended again. A message out keeps its id across retries,
//! and the remote skips an id its inbox already holds.
//!
//! **Everything that crosses a shell is a checked word**: a project key, a remote name, ids,
//! a model name. Briefs and message bodies go over stdin, never into the command line.
//!
//! The remote side's three commands (`relay hello`, `feed`, `post`) are hidden, and a hive
//! that lacks them answers clap's "unrecognized subcommand": that is how a remote too old to
//! take part is told apart from one that is unreachable.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};

use crate::common::config::{valid_remote_name, RemoteConfig};
use crate::common::process::is_uuidish;
use crate::common::registry::{ConversationOverlay, ConversationSidecar};
use crate::common::reports::{self, short, Inbox, Kind, Report};
use crate::common::tmux::sh_quote;

/// What the two sides speak. Raised when a change would make an older remote misread a
/// newer machine (or the other way round).
pub const PROTOCOL: u32 = 1;

// ── The remote side: answers asked over ssh ───────────────────────────────────────────

/// `hive relay hello`: what the asking machine checks before it starts anything here.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    pub version: String,
    /// The project asked for, when it is registered here.
    #[serde(default)]
    pub project: Option<HelloProject>,
    /// Why it isn't (not registered, its folder is gone).
    #[serde(default)]
    pub project_error: Option<String>,
    /// Every registered project, for the error.
    #[serde(default)]
    pub projects: Vec<String>,
    /// A tmux server is running for this user. Without one the ask starts it from ssh.
    #[serde(default)]
    pub tmux_server: bool,
    /// Whether Claude's login file exists in the project's profile (`.credentials.json`).
    /// On macOS Claude keeps its login in the keychain, which a process started from ssh
    /// usually can't open; the file is what it falls back to.
    #[serde(default)]
    pub credentials_file: bool,
    /// Its `hive ask --plan` sends the plan to the manager, and `--plan-mode` exists. Before
    /// that `--plan` was Claude's plan mode: an older hive leaves this out.
    #[serde(default)]
    pub plan_to_manager: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HelloProject {
    pub key: String,
    pub cwd: String,
    pub session: String,
}

pub fn hello(project: Option<&str>) -> Hello {
    let registry = crate::common::projects::ProjectRegistry::load();
    let mut projects: Vec<String> = registry.projects.keys().cloned().collect();
    projects.sort();
    let mut h = Hello {
        protocol: PROTOCOL,
        version: env!("CARGO_PKG_VERSION").to_string(),
        projects,
        tmux_server: crate::common::tmux::command()
            .args(["list-sessions"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success()),
        plan_to_manager: true,
        ..Default::default()
    };
    let profile = |env: &[(String, String)]| {
        env.iter()
            .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
            .map(|(_, v)| PathBuf::from(v))
            .or_else(|| dirs::home_dir().map(|h| h.join(".claude")))
    };
    if let Some(key) = project {
        match crate::common::fork::ForkTarget::registered(key) {
            Ok(t) if std::path::Path::new(&t.cwd).is_dir() => {
                h.credentials_file =
                    profile(&t.env).is_some_and(|d| d.join(".credentials.json").is_file());
                h.project = Some(HelloProject {
                    key: key.to_string(),
                    cwd: t.cwd,
                    session: t.session,
                });
            }
            Ok(t) => {
                h.project_error = Some(format!(
                    "'{key}' is registered at {}, which is not a directory",
                    t.cwd
                ))
            }
            Err(e) => h.project_error = Some(e.to_string()),
        }
    }
    h
}

/// `hive relay feed`: the lines of `manager`'s inbox here from line `after` on, and which
/// conversations here report to it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Feed {
    pub protocol: u32,
    /// Lines in the inbox file now.
    pub total: usize,
    /// The index of `lines[0]`: `after`, or 0 when the file is shorter than that (it was
    /// replaced); the asking side's cursor then starts over and its id check skips what it
    /// has.
    pub start: usize,
    /// `None` for a line that doesn't parse (kept, so indexes stay lines).
    pub lines: Vec<Option<Report>>,
    /// Conversations here whose `reports_to` is the manager.
    #[serde(default)]
    pub children: Vec<String>,
    /// Those of them still in a window or frozen here: they can still write, reported or
    /// not, so the relay keeps fetching while any is.
    #[serde(default)]
    pub alive: Vec<String>,
    /// Those of them that sleep without a report (`auto_sleep::gone_quiet`), and since when.
    /// Whether the manager waits for them is known on its own machine only.
    #[serde(default)]
    pub quiet: BTreeMap<String, String>,
    /// Those of them that are finished and sleep (`common/finished.rs`), and so not in `alive`.
    /// One writes again after a message, whose post starts the relay, or when a person there
    /// wakes it: so it is asked for now and then (`RESTING_EVERY`), and not all the time.
    #[serde(default)]
    pub resting: Vec<String>,
}

pub fn feed(manager: &str, after: usize) -> Result<Feed> {
    let inbox = Inbox::of(manager)?;
    // "This machine has no children for you" is what the asking side files as "never started",
    // and one that is not in `frozen.json` as ended: both must come from files that were read.
    let sidecar = ConversationSidecar::load_strict()?;
    let children: Vec<String> = sidecar
        .conversations
        .iter()
        .filter(|(_, o)| o.reports_to.as_deref() == Some(manager))
        .map(|(id, _)| id.clone())
        .collect();
    let (mut alive, mut resting) = (Vec::new(), Vec::new());
    let mut quiet = BTreeMap::new();
    if !children.is_empty() {
        let reg = crate::common::conversations::gather_conversations();
        let frozen = crate::common::frozen::FrozenState::load_strict()?;
        // A child here that died without a word (a kill, a crash, a reboot) is filed as
        // ended by whoever looks: here nobody else does.
        for c in reports::children_of(manager, &sidecar, &reg, &frozen) {
            if c.standing == reports::Standing::Lost {
                reports::file_ended(&c.id, "no window");
            }
        }
        let mut turns = crate::common::finished::Turns::default();
        // Again, after the look at the windows: one that went to sleep meanwhile had neither a
        // Claude nor a record of its sleep, and would be taken for closed.
        let now = ConversationSidecar::load_strict()?;
        let asleep = |id: &str| {
            let o = now.conversations.get(id);
            let seen = reg.conversations.get(id).is_some_and(|c| c.is_asleep());
            seen || o.is_some_and(|o| o.asleep.is_some())
        };
        resting = children
            .iter()
            .filter(|id| {
                let o = now.conversations.get(id.as_str());
                asleep(id)
                    && o.is_some_and(|o| crate::common::finished::handed_in(id, o, &mut turns))
            })
            .cloned()
            .collect();
        alive = children
            .iter()
            .filter(|id| {
                let c = reg.conversations.get(id.as_str());
                frozen.get(id).is_some()
                    || ((asleep(id) || c.is_some_and(|c| c.runs_here())) && !resting.contains(id))
            })
            .cloned()
            .collect();
        quiet = children
            .iter()
            .filter_map(|id| {
                let since = crate::common::auto_sleep::gone_quiet(id, &sidecar, &reg, &frozen)?;
                Some((id.clone(), since))
            })
            .collect();
    }
    let all = inbox.load();
    let start = if after <= all.len() { after } else { 0 };
    Ok(Feed {
        protocol: PROTOCOL,
        total: all.len(),
        start,
        lines: all[start..].to_vec(),
        children,
        alive,
        quiet,
        resting,
    })
}

/// `hive relay post`: messages from a manager on another machine to its children here, one
/// JSON line each on stdin. Each is answered on its own, so one bad message never holds back
/// the others:
///
/// - **posted**: its id is now in the child's inbox (an id already there is not appended
///   again, and counts as posted);
/// - **refused**: it will never be taken (not a message, no such child of the sender here):
///   the sender drops it from its queue and says so;
/// - **failed**: it could not be written now (a full disk, a lock held too long): the
///   sender keeps it queued and tries again.
///
/// A line that doesn't parse or carries no message id can't be answered by id: it is
/// counted in `unreadable`, and the sender logs every id that came back unanswered.
pub fn post(input: &str) -> PostAnswer {
    let mut answer = PostAnswer::default();
    let sidecar = ConversationSidecar::load_strict();
    for line in input.lines().filter(|l| !l.trim().is_empty()) {
        let parsed = serde_json::from_str::<Report>(line)
            .ok()
            .and_then(|m| Some((m.id.clone().filter(|i| reports::is_msg_id(i))?, m)));
        let Some((id, m)) = parsed else {
            answer.unreadable += 1;
            continue;
        };
        let to = m.to.clone().unwrap_or_default();
        let outcome = match &sidecar {
            Ok(sc) => post_one(&id, m, sc),
            Err(e) => Err(anyhow!("{e}")),
        };
        match outcome {
            Ok(None) => {
                let note = reports::only_filed(&to);
                answer.notes.extend(note.map(|why| Refusal {
                    id: id.clone(),
                    why,
                }));
                answer.posted.push(id)
            }
            Ok(Some(why)) => answer.refused.push(Refusal { id, why }),
            Err(e) => answer.failed.push(Refusal {
                id,
                why: e.to_string(),
            }),
        }
    }
    answer
}

/// One message: `Ok(None)` posted, `Ok(Some(why))` refused for good, `Err` failed for now.
fn post_one(id: &str, mut m: Report, sidecar: &ConversationSidecar) -> Result<Option<String>> {
    let Some(to) = m.to.clone() else {
        return Ok(Some("a message without a recipient".into()));
    };
    if m.kind() != Kind::Msg || !is_uuidish(&m.child) || !is_uuidish(&to) {
        return Ok(Some(
            "only a message between two conversations can be posted".into(),
        ));
    }
    // Only to a conversation that reports to the sender: what a manager may write to.
    let child_of_sender = sidecar
        .conversations
        .get(&to)
        .is_some_and(|o| o.reports_to.as_deref() == Some(m.child.as_str()));
    if !child_of_sender {
        return Ok(Some(format!(
            "{} does not report to {} on this machine",
            short(&to),
            short(&m.child)
        )));
    }
    let inbox = Inbox::of(&to)?;
    // The look and the append under one lock: two posts of one id at once (a retry racing
    // the first try) must still give one line.
    let dir = crate::common::persistence::cache_dir()
        .ok_or_else(|| anyhow!("no hive cache dir"))?
        .join("inbox");
    std::fs::create_dir_all(&dir)?;
    let _lock = crate::common::persistence::lock_file(
        &dir.join(format!("{to}.post.lock")),
        Duration::from_secs(10),
    )
    .ok_or_else(|| anyhow!("the inbox of {} is busy", short(&to)))?;
    let there = inbox
        .load()
        .iter()
        .flatten()
        .any(|r| r.id.as_deref() == Some(id));
    if !there {
        // Here it is an ordinary message: a reply from the child goes to the manager's
        // inbox here, where the relay reads it.
        m.host = None;
        inbox.append(&m)?;
        let _ = Inbox::of(&m.child).and_then(|i| i.append_sent(&m));
        if let Err(e) = reports::spawn_detached(&["deliver", &to]) {
            eprintln!("relay post {id}: filed, but the nudge couldn't start ({e})");
        }
    }
    Ok(None)
}

// ── ssh ─────────────────────────────────────────────────────────────────────────────

/// How long one call may take. A feed or a post is quick; an ask creates a session there.
pub const QUICK: Duration = Duration::from_secs(25);
pub const SLOW: Duration = Duration::from_secs(60);

/// The PATH the remote's `hive` is found through: `~/.local/bin` FIRST, where
/// `scripts/deploy-homeserver.sh` installs and checks it, so a Homebrew `hive` (an old
/// release, or another program of that name) is never the one asked. The rest as the
/// attach's `remote::REMOTE_PATH`, for `tmux` and `claude`.
pub const RELAY_PATH: &str =
    "PATH=$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$HOME/.cargo/bin:$PATH";

/// The shell line the remote runs: `hive <args>`, found through [`RELAY_PATH`], every
/// argument quoted. When clap refuses (exit 2: a subcommand or flag this build doesn't
/// have) the version follows on stderr, for the "too old" error.
pub fn remote_line(args: &[&str]) -> String {
    let words: Vec<String> = args.iter().map(|a| sh_quote(a)).collect();
    format!(
        "{}; command -v hive >/dev/null 2>&1 || {{ echo 'hive: not found on PATH' >&2; exit 127; }}; \
         hive {}; rc=$?; [ $rc -eq 2 ] && hive --version >&2; exit $rc",
        RELAY_PATH,
        words.join(" ")
    )
}

/// Run `hive <args>` on remote `r` over ssh, `input` on its stdin. Ok = its stdout, when it
/// exited 0. Every failure says which of the usual causes it is.
pub fn run(
    r: &RemoteConfig,
    args: &[&str],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<String> {
    let (code, out, err) = ssh(r, &remote_line(args), input, timeout)?;
    match code {
        Some(0) => Ok(out),
        c => Err(anyhow!(explain(&r.name, c, &err))),
    }
}

/// One ssh call: (exit code, stdout, stderr). `None` code = it did not finish: killed by a
/// signal, or by us after `timeout` (stderr then says so). Err only when ssh could not
/// even be started — then nothing ran there.
pub fn ssh(
    r: &RemoteConfig,
    line: &str,
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<(Option<i32>, String, String)> {
    if r.ssh.trim().is_empty() {
        bail!(
            "@{} has no ssh target — add one: hive remote add {} --ssh user@host --api …",
            r.name,
            r.name
        );
    }
    let mut cmd = Command::new(crate::common::remote::ssh_program());
    cmd.arg("-T");
    // Never a prompt (nobody may be looking), and a dead link fails instead of hanging.
    for opt in [
        "BatchMode=yes",
        "ConnectTimeout=8",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
    ] {
        cmd.args(["-o", opt]);
    }
    // `--`: a target that starts with `-` is not read as an option.
    cmd.arg("--").arg(&r.ssh).arg(line);
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("couldn't run ssh to @{}: {e}", r.name))?;
    if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = stdin.write_all(&data);
        });
    }
    let read = |s: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut s) = s {
                let _ = s.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = read(
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let err = read(
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    );
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Ok((
                None,
                String::new(),
                format!(
                    "@{} did not answer within {}s over ssh",
                    r.name,
                    timeout.as_secs()
                ),
            ));
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    Ok((
        status.code(),
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
    ))
}

/// The error for a failed remote call, in the terms of what to do about it.
pub fn explain(remote: &str, code: Option<i32>, stderr: &str) -> String {
    let last = stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with("hive "))
        .unwrap_or("");
    let version = stderr
        .lines()
        .map(str::trim)
        .find_map(|l| l.strip_prefix("hive "))
        .filter(|v| v.chars().next().is_some_and(|c| c.is_ascii_digit()));
    let too_old =
        stderr.contains("unrecognized subcommand") || stderr.contains("unexpected argument");
    match code {
        Some(255) => format!(
            "@{remote} is unreachable over ssh ({}). Is it on, and does `ssh {remote}` work \
             without a password?",
            if last.is_empty() { "no message" } else { last }
        ),
        Some(127) => format!(
            "hive is not installed on @{remote}, or not in ~/.local/bin, ~/.cargo/bin or \
             Homebrew's bin there"
        ),
        Some(2) if too_old => format!(
            "@{remote} runs hive {}, which can't take part in an ask from another machine — \
             update it there (from this machine: scripts/deploy-homeserver.sh)",
            version.unwrap_or("of an older build")
        ),
        None if !last.is_empty() => last.to_string(),
        None => format!("hive on @{remote} was killed before it answered"),
        Some(c) => {
            let said: Vec<&str> = stderr
                .lines()
                .map(str::trim_end)
                .filter(|l| !l.trim().is_empty())
                .collect();
            format!(
                "@{remote} refused (exit {c}): {}",
                if said.is_empty() {
                    "no message".to_string()
                } else {
                    said.join("\n  ")
                }
            )
        }
    }
}

/// `relay hello` on `r`, checked: an error that says what to do when the remote can't take
/// this ask.
pub fn check_remote(r: &RemoteConfig, project: &str) -> Result<(Hello, HelloProject)> {
    let out = run(r, &["relay", "hello", "--project", project], None, QUICK)?;
    let h: Hello = serde_json::from_str(out.trim()).map_err(|e| {
        anyhow!(
            "@{} answered `hive relay hello` with something unreadable ({e}) — is it the \
             same hive?",
            r.name
        )
    })?;
    if h.protocol != PROTOCOL {
        bail!(
            "@{} runs hive {} (relay protocol {}), this machine speaks protocol {PROTOCOL} — \
             update the older one",
            r.name,
            h.version,
            h.protocol
        );
    }
    let Some(found) = h.project.clone() else {
        bail!(
            "@{} does not know the project '{project}': {}. Its projects: {}",
            r.name,
            h.project_error.as_deref().unwrap_or("not registered there"),
            if h.projects.is_empty() {
                "none".to_string()
            } else {
                h.projects.join(", ")
            }
        );
    };
    Ok((h, found))
}

/// A project key as the remote will be asked for it: a plain word, or `project/branch`.
pub fn valid_project_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && !key.starts_with(['-', '/', '.'])
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
        && !key.contains("..")
}

/// `argus@homeserver` → (`argus`, `homeserver`). `None` when there is no `@`.
pub fn split_target(target: &str) -> Option<Result<(String, String)>> {
    let (key, remote) = target.rsplit_once('@')?;
    Some(if !valid_remote_name(remote) {
        Err(anyhow!(
            "'{remote}' is not a remote name (see `hive remote list`)"
        ))
    } else if !valid_project_key(key) {
        Err(anyhow!("'{key}' is not a project key"))
    } else {
        Ok((key.to_string(), remote.to_string()))
    })
}

// ── The local side: the relay ─────────────────────────────────────────────────────────

/// What the relay keeps per (manager, remote).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct RelayState {
    /// Lines of the remote inbox already brought here.
    #[serde(default)]
    pulled: usize,
    /// Ids of messages from the outbox the remote has taken.
    #[serde(default)]
    posted: Vec<String>,
    /// Ids of messages it refused for good: out of the queue, and the manager was told
    /// (a notice from `hive` in its inbox, answering the message: see [`file_refusal`]).
    #[serde(default)]
    refused: Vec<String>,
    /// The manager's children that were still alive there at the last pass ([`Feed::alive`]).
    #[serde(default)]
    alive: Vec<String>,
    /// The ones that slept there without a report ([`Feed::quiet`]).
    #[serde(default)]
    quiet: BTreeMap<String, String>,
    /// The finished ones that slept there ([`Feed::resting`]).
    #[serde(default)]
    resting: Vec<String>,
    /// When the sweep last asked for those (epoch seconds).
    #[serde(default)]
    swept: i64,
}

/// Since when child `id` of `manager` sleeps on `remote` without a report, as of the last pass.
pub fn quiet_there(manager: &str, remote: &str, id: &str) -> Option<String> {
    load_state(manager, remote).quiet.remove(id)
}

fn relay_file(manager: &str, remote: &str, ext: &str) -> Result<PathBuf> {
    if !is_uuidish(manager) || !valid_remote_name(remote) {
        bail!("bad relay key {manager} @{remote}");
    }
    let dir = crate::common::persistence::cache_dir()
        .ok_or_else(|| anyhow!("no hive cache dir"))?
        .join("inbox");
    Ok(dir.join(format!("{manager}.relay-{remote}.{ext}")))
}

/// [`relay_file`], its directory made: for a file about to be written.
fn relay_file_made(manager: &str, remote: &str, ext: &str) -> Result<PathBuf> {
    let path = relay_file(manager, remote, ext)?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    Ok(path)
}

fn load_state(manager: &str, remote: &str) -> RelayState {
    relay_file(manager, remote, "json")
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn save_state(manager: &str, remote: &str, s: &RelayState) -> Result<()> {
    let path = relay_file_made(manager, remote, "json")?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string(s)?)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

/// Held around a pass (post, then pull) and around a direct post: the cursor and the
/// posted list are read and written by both.
fn lock(manager: &str, remote: &str) -> Result<std::fs::File> {
    let path = relay_file_made(manager, remote, "lock")?;
    crate::common::persistence::lock_file(&path, Duration::from_secs(90))
        .ok_or_else(|| anyhow!("another relay to @{remote} is busy for {}", short(manager)))
}

/// The same inbox line, seen twice: by id when both have one, else by sender, time and kind.
fn same_line(a: &Report, b: &Report) -> bool {
    match (&a.id, &b.id) {
        (Some(x), Some(y)) => x == y && a.child == b.child,
        _ => a.child == b.child && a.at == b.at && a.kind() == b.kind(),
    }
}

/// Messages in `manager`'s outbox for `remote` that it hasn't acknowledged.
fn pending(manager: &str, remote: &str, state: &RelayState) -> Vec<Report> {
    Inbox::of(manager)
        .map(|i| i.load_sent())
        .unwrap_or_default()
        .into_iter()
        .filter(|m| m.host.as_deref() == Some(remote))
        .filter(|m| {
            m.id.as_ref()
                .is_some_and(|id| !state.posted.contains(id) && !state.refused.contains(id))
        })
        .collect()
}

/// Post what is pending; the caller holds [`lock`]. A refused message leaves the queue (it
/// would be refused forever, holding the relay open) and the manager is told in its inbox;
/// a failed one stays queued.
fn post_pending(r: &RemoteConfig, manager: &str, state: &mut RelayState) -> Result<PostAnswer> {
    let out = pending(manager, &r.name, state);
    if out.is_empty() {
        return Ok(PostAnswer::default());
    }
    let mut body = String::new();
    for m in &out {
        body.push_str(&serde_json::to_string(m)?);
        body.push('\n');
    }
    let answer = run(r, &["relay", "post"], Some(body.as_bytes()), QUICK)?;
    let acked: PostAnswer = serde_json::from_str(answer.trim()).map_err(|e| {
        anyhow!(
            "@{} answered a post with something unreadable ({e})",
            r.name
        )
    })?;
    // Told first, recorded second: a crash between the two tells twice, never not at all.
    let mut told = false;
    for x in acked
        .refused
        .iter()
        .filter(|x| !state.refused.contains(&x.id))
    {
        eprintln!("relay @{}: {} was refused there: {}", r.name, x.id, x.why);
        if let Some(m) = out.iter().find(|m| m.id.as_deref() == Some(x.id.as_str())) {
            file_refusal(manager, &r.name, m, &x.why)?;
            told = true;
        }
    }
    for id in &acked.posted {
        // It may write again now, also one that was finished: the next feed says so.
        let to = out.iter().find(|m| m.id.as_ref() == Some(id));
        if let Some(to) = to.and_then(|m| m.to.clone()) {
            if !state.alive.contains(&to) {
                state.alive.push(to);
            }
        }
        if !state.posted.contains(id) {
            state.posted.push(id.clone());
        }
    }
    for x in &acked.refused {
        if !state.refused.contains(&x.id) {
            state.refused.push(x.id.clone());
        }
    }
    save_state(manager, &r.name, state)?;
    for x in &acked.failed {
        eprintln!(
            "relay @{}: {} not taken yet ({}); it stays queued",
            r.name, x.id, x.why
        );
    }
    let answered = |id: &str| {
        acked.posted.iter().any(|p| p == id)
            || acked
                .refused
                .iter()
                .chain(&acked.failed)
                .any(|x| x.id == id)
    };
    for id in out
        .iter()
        .filter_map(|m| m.id.as_deref())
        .filter(|id| !answered(id))
    {
        eprintln!(
            "relay @{}: {id} came back unanswered (the remote could not read it); it stays queued",
            r.name
        );
    }
    if told {
        let _ = reports::spawn_detached(&["deliver", manager]);
    }
    Ok(acked)
}

/// Tell `manager` that its message `m` was refused on `remote`: a line from `hive` in its
/// inbox that answers the message. So a `hive msg --wait` on it wakes, and the reply it
/// carried no longer counts as answering what it replied to (`reports::owed`).
fn file_refusal(manager: &str, remote: &str, m: &Report, why: &str) -> Result<()> {
    let id = m.id.clone().unwrap_or_default();
    let to = m.to.as_deref().map(short).unwrap_or("?");
    Inbox::of(manager)?.append(&Report {
        id: Some(reports::new_msg_id()),
        kind: Some(Kind::Msg),
        child: reports::HIVE_SENDER.to_string(),
        to: Some(manager.to_string()),
        thread: m.thread.clone(),
        reply_to: m.id.clone(),
        reply_needed: false,
        at: chrono::Utc::now().to_rfc3339(),
        summary: format!(
            "Your message {id} to {to} was NOT delivered: @{remote} refused it ({why})."
        ),
        parent: None,
        cwd: String::new(),
        git: None,
        shared: false,
        ended: None,
        host: Some(remote.to_string()),
    })
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PostAnswer {
    pub posted: Vec<String>,
    /// Messages the remote will never take (no such child there): dropped from the queue.
    #[serde(default)]
    pub refused: Vec<Refusal>,
    /// Messages it could not take now: kept in the queue.
    #[serde(default)]
    pub failed: Vec<Refusal>,
    /// Lines it could not read at all (no id to answer for).
    #[serde(default)]
    pub unreadable: usize,
    /// Posted ones that nobody reads for now, and why (`reports::only_filed`).
    #[serde(default)]
    pub notes: Vec<Refusal>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Refusal {
    pub id: String,
    pub why: String,
}

/// Post the messages queued for `remote` now — what `hive msg` calls right after queueing
/// one. Err: they stay queued, and the relay retries.
pub fn post_now(manager: &str, remote: &str) -> Result<PostAnswer> {
    let r = crate::common::remote::find_remote(remote)?;
    let _l = lock(manager, remote)?;
    let mut state = load_state(manager, remote);
    post_pending(&r, manager, &mut state)
}

/// Append `feed`'s new lines to `manager`'s inbox and settle the children they are about.
/// Returns how many were appended. The caller holds [`lock`] and saves the cursor after.
fn import(manager: &str, remote: &str, feed: &Feed) -> Result<usize> {
    let inbox = Inbox::of(manager)?;
    let mut have: Vec<Report> = inbox.load().into_iter().flatten().collect();
    let mut n = 0;
    for line in feed.lines.iter().flatten() {
        if line.to.as_deref().is_some_and(|t| t != manager) {
            continue;
        }
        if !have.iter().any(|h| same_line(h, line)) {
            let mut r = line.clone();
            r.host = Some(remote.to_string());
            inbox.append(&r)?;
            have.push(r);
            n += 1;
        }
        // Also for a line brought in before: a pass that died between the append and this
        // left its child unsettled, and the cursor did not move, so the line comes again.
        settle(manager, remote, line)?;
    }
    Ok(n)
}

/// A report or an ended entry from a child on `remote` settles its record here, which is
/// what `hive children` and `hive wait` count.
fn settle(manager: &str, remote: &str, r: &Report) -> Result<()> {
    let due = ConversationSidecar::load_strict()?
        .conversations
        .get(&r.child)
        .is_some_and(|o| {
            child_on(o, manager, remote)
                && match r.kind() {
                    Kind::Report => o.reported_at.is_none(),
                    // One that only sleeps there can still report.
                    Kind::Ended => !r.is_quiet() && unsettled(o),
                    Kind::Msg => false,
                }
        });
    if !due {
        return Ok(());
    }
    let at = r.at.clone();
    // An error stops the pass before the cursor moves: the line comes again.
    match r.kind() {
        Kind::Report => ConversationSidecar::edit(&r.child, |o| {
            o.reported_at = Some(at);
            o.ended_at = None;
        }),
        _ => ConversationSidecar::edit(&r.child, |o| {
            if o.reported_at.is_none() {
                o.ended_at = Some(at);
            }
        }),
    }
}

/// A child of `manager` that runs on `remote`.
fn child_on(o: &ConversationOverlay, manager: &str, remote: &str) -> bool {
    o.reports_to.as_deref() == Some(manager) && o.remote.as_deref() == Some(remote)
}

/// Neither reported nor known to have ended.
fn unsettled(o: &ConversationOverlay) -> bool {
    o.reported_at.is_none() && o.ended_at.is_none()
}

/// One pass of the relay: post what is queued, then bring in what is new. Returns the
/// number of lines brought in (including an "ended" entry filed here for a child the remote
/// never started).
pub fn pass(r: &RemoteConfig, manager: &str) -> Result<usize> {
    let _l = lock(manager, &r.name)?;
    let mut state = load_state(manager, &r.name);
    // A post that fails must not stop the pull: replies and reports still come in.
    let posted = post_pending(r, manager, &mut state);
    let after = state.pulled.to_string();
    let out = run(
        r,
        &["relay", "feed", "--manager", manager, "--after", &after],
        None,
        QUICK,
    )?;
    let feed: Feed = serde_json::from_str(out.trim()).map_err(|e| {
        anyhow!(
            "@{} answered the feed with something unreadable ({e})",
            r.name
        )
    })?;
    let mut n = import(manager, &r.name, &feed)?;
    state.pulled = feed.total;
    state.alive = feed.alive.clone();
    state.quiet = feed.quiet.clone();
    state.resting = feed.resting.clone();
    save_state(manager, &r.name, &state)?;
    n += never_started(manager, &r.name, &feed.children);
    // Said, not returned: the lines brought in must still be announced (the caller starts
    // the delivery on Ok), and the queue is retried next pass.
    if let Err(e) = posted {
        eprintln!("relay @{} {}: posting failed: {e}", r.name, short(manager));
    }
    Ok(n)
}

/// Children recorded here for `remote` that it does not know, minutes after the ask: the
/// ask never got there (ssh dropped mid-way). Filed as ended, once.
fn never_started(manager: &str, remote: &str, there: &[String]) -> usize {
    let sidecar = ConversationSidecar::load();
    let mut n = 0;
    for (id, o) in &sidecar.conversations {
        let old = o
            .spawned_at
            .as_deref()
            .and_then(reports::secs_since)
            .is_some_and(|s| s > reports::STARTING_SECS);
        if child_on(o, manager, remote) && unsettled(o) && old && !there.contains(id) {
            let how = format!("never started on @{remote}");
            if reports::file_ended(id, &how).is_some() {
                n += 1;
            }
        }
    }
    n
}

/// How long a reply the manager waits for keeps the relay going (seconds).
const REPLY_WATCH_SECS: i64 = 7 * 24 * 3600;
/// The longest a relay runs; the next `hive children`, `wait` or `msg`, or `hive web`'s
/// sweep, starts another when there is still something to fetch (`hive inbox` only
/// fetches once, itself).
const MAX_LIFE: Duration = Duration::from_secs(7 * 24 * 3600);

/// Is there anything for a relay to `remote` to do for `manager`? A child there that has
/// not reported or is still open there (it can still write), a message not yet posted, or
/// a question sent there that has no answer.
pub fn needed(manager: &str, remote: &str) -> bool {
    let sidecar = ConversationSidecar::load();
    if sidecar
        .conversations
        .values()
        .any(|o| child_on(o, manager, remote) && unsettled(o))
    {
        return true;
    }
    let Ok(inbox) = Inbox::of(manager) else {
        return false;
    };
    let state = load_state(manager, remote);
    if !state.alive.is_empty() || !pending(manager, remote, &state).is_empty() {
        return true;
    }
    let lines = inbox.load();
    inbox.load_sent().iter().any(|m| {
        m.host.as_deref() == Some(remote)
            && m.reply_needed
            && m.id
                .as_deref()
                .is_some_and(|id| !reports::reply_arrived(&lines, id))
            && reports::secs_since(&m.at).is_some_and(|s| s < REPLY_WATCH_SECS)
    })
}

/// The remotes `manager` has children on.
pub fn remotes_of(manager: &str) -> Vec<String> {
    // A remote taken out of the config has nothing left to fetch from.
    let config = crate::common::config::HiveConfig::load();
    let mut v: Vec<String> = ConversationSidecar::load()
        .conversations
        .values()
        .filter(|o| o.reports_to.as_deref() == Some(manager))
        .filter_map(|o| o.remote.clone())
        .filter(|r| config.remote(r).is_some())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Is a relay for this pair running now? (Its lock is held.)
fn running(manager: &str, remote: &str) -> bool {
    relay_file(manager, remote, "pull.lock")
        .ok()
        .filter(|p| p.exists())
        .is_some_and(|p| crate::common::persistence::lock_file(&p, Duration::ZERO).is_none())
}

/// Start a relay for every remote `manager` has something to fetch from, unless one runs.
pub fn ensure(manager: &str) {
    for remote in remotes_of(manager) {
        if needed(manager, &remote) && !running(manager, &remote) {
            if let Err(e) = reports::spawn_detached(&["relay", "pull", &remote, manager]) {
                eprintln!("hive: couldn't start the relay to @{remote} ({e})");
            }
        }
    }
}

/// How often a child that is finished and sleeps on another machine is asked for.
const RESTING_EVERY: i64 = 10 * 60;

/// One pass to each remote where nothing but finished children of `manager` sleep, if it is time.
/// A person there can wake one, and it reports again.
fn look_at_resting(manager: &str) {
    let now = chrono::Utc::now().timestamp();
    for remote in remotes_of(manager) {
        let mut state = load_state(manager, &remote);
        let due = !state.resting.is_empty() && now - state.swept >= RESTING_EVERY;
        if !due || running(manager, &remote) || needed(manager, &remote) {
            continue;
        }
        // Before the pass, and also when it fails: the next one has its time too.
        let noted = lock(manager, &remote).and_then(|_l| {
            state = load_state(manager, &remote);
            state.swept = now;
            save_state(manager, &remote, &state)
        });
        if noted.is_ok() {
            let _ = reports::spawn_detached(&["relay", "pull", &remote, manager]);
        }
    }
}

/// Restart the relays that died with nobody to notice: a reboot, a tmux server restart (a
/// relay runs under `run-shell -b`), the week's limit. A manager frozen by `hive wait` runs
/// nothing that would start one, and its remote child counts as out until a report comes,
/// so without this it would never wake. Run by `hive web`'s loop now and then; cheap when no
/// overlay names a remote.
pub fn sweep() {
    let sidecar = ConversationSidecar::load();
    let mut managers: Vec<&String> = sidecar
        .conversations
        .values()
        .filter(|o| o.remote.is_some())
        .filter_map(|o| o.reports_to.as_ref())
        .collect();
    managers.sort();
    managers.dedup();
    for m in managers {
        ensure(m);
        look_at_resting(m);
        // Frozen by its own wait: a delivery that died after the lines came in would leave
        // it asleep for good. `deliver` checks the wake and does nothing when it is not due.
        let waits = sidecar
            .conversations
            .get(m.as_str())
            .and_then(|o| o.wait.as_ref())
            .is_some_and(|w| w.armed);
        if waits {
            let _ = reports::spawn_detached(&["deliver", m]);
        }
    }
}

/// One pass to every remote `manager` has children on, now, for `hive inbox`. Says (on
/// stderr) which did not answer; their lines come with a later pass.
pub fn pull_now(manager: &str) {
    for remote in remotes_of(manager) {
        let resting = || !load_state(manager, &remote).resting.is_empty();
        if !needed(manager, &remote) && !resting() {
            continue;
        }
        let r = match crate::common::remote::find_remote(&remote) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("hive: {e}");
                continue;
            }
        };
        match pass(&r, manager) {
            Ok(n) if n > 0 => {
                let _ = reports::spawn_detached(&["deliver", manager]);
            }
            Ok(_) => {}
            Err(e) => eprintln!("hive: nothing new fetched from @{remote}: {e}"),
        }
    }
}

/// Seconds between passes: `HIVE_RELAY_POLL_SECS` (the tests), else quick for the first
/// minutes (a question is often asked early), then slower; longer after failures.
fn interval(age: Duration, failures: u32) -> Duration {
    if let Some(s) = std::env::var("HIVE_RELAY_POLL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Duration::from_secs(s.max(1));
    }
    let base = if age < Duration::from_secs(300) {
        10
    } else {
        30
    };
    let backoff = base * 2u64.saturating_pow(failures.min(4));
    Duration::from_secs(backoff.min(300))
}

/// `hive relay pull <remote> <manager>` (hidden, detached): the relay. Exits when there is
/// nothing left to fetch ([`needed`]), when another relay holds the lock, when the remote
/// leaves the config, or after [`MAX_LIFE`].
pub fn run_pull(remote: &str, manager: &str) -> Result<()> {
    let path = relay_file_made(manager, remote, "pull.lock")?;
    let Some(_alone) = crate::common::persistence::lock_file(&path, Duration::ZERO) else {
        println!(
            "relay @{remote} {}: another relay is running",
            short(manager)
        );
        return Ok(());
    };
    let start = Instant::now();
    let mut failures = 0;
    // A relay that died between bringing lines in and starting their delivery left them
    // unannounced; this one, its successor, starts the delivery once.
    if Inbox::of(manager).is_ok_and(|i| i.unannounced() > 0) {
        let _ = reports::spawn_detached(&["deliver", manager]);
    }
    loop {
        // A remote taken out of the config has nothing left to fetch from.
        let r = match crate::common::remote::find_remote(remote) {
            Ok(r) => r,
            Err(e) => {
                println!("relay @{remote} {}: stopping: {e}", short(manager));
                return Ok(());
            }
        };
        match pass(&r, manager) {
            Ok(n) => {
                failures = 0;
                if n > 0 {
                    println!("relay @{remote} {}: {n} new line(s)", short(manager));
                    if let Err(e) = reports::spawn_detached(&["deliver", manager]) {
                        println!("relay @{remote} {}: no waiter: {e}", short(manager));
                    }
                }
            }
            Err(e) => {
                failures += 1;
                println!("relay @{remote} {}: {e}", short(manager));
            }
        }
        if !needed(manager, remote) {
            println!("relay @{remote} {}: nothing left to fetch", short(manager));
            return Ok(());
        }
        if start.elapsed() > MAX_LIFE {
            println!("relay @{remote} {}: stopping after a week", short(manager));
            return Ok(());
        }
        std::thread::sleep(interval(start.elapsed(), failures));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_names_a_project_and_a_remote() {
        let (k, r) = split_target("argus@homeserver").unwrap().unwrap();
        assert_eq!((k.as_str(), r.as_str()), ("argus", "homeserver"));
        let (k, _) = split_target("argus/feat-x@mini").unwrap().unwrap();
        assert_eq!(k, "argus/feat-x");
        assert!(split_target("argus").is_none());
        // Everything that ends up in the remote's command line is a plain word.
        for bad in [
            "a;rm -rf ~@h",
            "$(x)@h",
            "-x@h",
            "../etc@h",
            "a@h;x",
            "a@",
            "@h",
        ] {
            assert!(split_target(bad).unwrap().is_err(), "{bad}");
        }
    }

    #[test]
    fn the_remote_line_quotes_every_word_and_names_the_version_on_a_refusal() {
        let l = remote_line(&["relay", "hello", "--project", "it's"]);
        assert!(
            l.contains("hive 'relay' 'hello' '--project' 'it'\\''s'"),
            "{l}"
        );
        assert!(l.starts_with("PATH=$HOME/.local/bin:"));
        assert!(l.contains("[ $rc -eq 2 ] && hive --version >&2"));
    }

    #[test]
    fn a_failure_says_which_one_it_is() {
        let e = explain(
            "mini",
            Some(255),
            "ssh: connect to host mini: Operation timed out\n",
        );
        assert!(e.contains("unreachable") && e.contains("timed out"), "{e}");
        let e = explain(
            "mini",
            Some(2),
            "error: unrecognized subcommand 'relay'\n\nUsage: hive <COMMAND>\nhive 0.1.100\n",
        );
        assert!(
            e.contains("runs hive 0.1.100") && e.contains("deploy"),
            "{e}"
        );
        let e = explain("mini", None, "@mini did not answer within 25s over ssh");
        assert!(e.contains("did not answer within 25s"), "{e}");
        let e = explain("mini", Some(127), "hive: not found on PATH\n");
        assert!(e.contains("not installed"), "{e}");
        let e = explain("mini", Some(1), "Error: no registered project 'x'\n");
        assert!(
            e.contains("refused") && e.contains("no registered project"),
            "{e}"
        );
    }

    fn line(id: Option<&str>, from: &str, at: &str) -> Report {
        Report {
            id: id.map(str::to_string),
            kind: Some(Kind::Msg),
            child: from.into(),
            to: None,
            thread: None,
            reply_to: None,
            reply_needed: false,
            at: at.into(),
            summary: "x".into(),
            parent: None,
            cwd: String::new(),
            git: None,
            shared: false,
            ended: None,
            host: None,
        }
    }

    #[test]
    fn a_line_already_brought_in_is_recognized() {
        let a = line(Some("m_1"), "c", "t1");
        let mut b = a.clone();
        b.host = Some("mini".into());
        assert!(same_line(&a, &b));
        assert!(!same_line(&a, &line(Some("m_2"), "c", "t1")));
        // Old lines without an id: sender, time and kind.
        assert!(same_line(&line(None, "c", "t1"), &line(None, "c", "t1")));
        assert!(!same_line(&line(None, "c", "t1"), &line(None, "c", "t2")));
    }

    #[test]
    fn the_relay_slows_down_and_backs_off() {
        assert_eq!(interval(Duration::from_secs(5), 0), Duration::from_secs(10));
        assert_eq!(
            interval(Duration::from_secs(900), 0),
            Duration::from_secs(30)
        );
        assert_eq!(
            interval(Duration::from_secs(900), 9),
            Duration::from_secs(300)
        );
    }
}
