//! Conversation modes: `orchestrator`, `coordinator`, `discuss`, `ship` and `task`
//! (`hive mode`, `hive spawn --ship` / `--discuss`, `hive ask`, `/hive:mode`, the TUI's
//! `o`). A mode is the TOP-LEVEL overlay field `mode`; its
//! protocol is plain text, `~/.hive/modes/<mode>.md` (installed by `hive setup`,
//! source in `assets/modes/`), injected by hive's own hooks as `additionalContext`:
//!
//! - in full when the mode changed since the last injection, and after a compact or
//!   resume (`SessionStart` with that source) — the protocol left the context;
//! - as a one-line reminder on every other prompt;
//! - once, "<mode> mode is off …", when it is turned off.
//!
//! `mode_injected` (also top-level) records what was last injected, so the hook on
//! every prompt costs one file read and writes only when something changed.
//! `--append-system-prompt` is not used: it is fixed for the process, so a mode could
//! never be turned off.
//!
//! A new conversation that comes out of another one:
//!
//! - **A fork has no mode** (`fork.rs`), but its history holds the protocol, which nothing
//!   would ever call off. So its first message does ([`fork_notice`]).
//! - **`/clear` keeps the mode** of a person's own window: the new conversation gets it with
//!   the whole protocol, its context being empty. `SessionEnd` (`clear`, the old id) leaves
//!   a note for the same Claude process and `SessionStart` (`clear`, the new id) takes it
//!   ([`note_cleared`], [`carry_over`]). Measured with 2.1.358: Claude waits for the first
//!   hook before it runs the second, and both get its pid in `CLAUDE_PID`. Without a fresh
//!   note nothing is carried: a wrong mode is worse than none. What is not: [`carried`].
//! - **The conversation left behind keeps its own mode**: that is what it was told, and
//!   resuming it brings the protocol back whole, like any resume.
//!
//! [`untold`] is what the views draw dimmed: a mode set, or turned off, that Claude has not
//! been told about yet.

use serde::{Deserialize, Serialize};

use crate::common::registry::{ConversationOverlay, ConversationSidecar};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Orchestrator,
    /// The front door to other projects: routes each request to the project that owns
    /// it (`hive ask`) and combines what comes back.
    Coordinator,
    /// Talk a feature through with the human in this window; becomes `Ship` when the
    /// human agrees (the conversation runs `hive mode ship` itself).
    Discuss,
    Ship,
    /// One piece of work for another conversation, in a project's own (shared)
    /// checkout: set by `hive ask`, not offered to the human.
    Task,
}

pub const SHIP_MD: &str = include_str!("../../assets/modes/ship.md");
pub const ORCHESTRATOR_MD: &str = include_str!("../../assets/modes/orchestrator.md");
pub const DISCUSS_MD: &str = include_str!("../../assets/modes/discuss.md");
pub const COORDINATOR_MD: &str = include_str!("../../assets/modes/coordinator.md");
pub const TASK_MD: &str = include_str!("../../assets/modes/task.md");

/// Files `hive setup` installs into `~/.hive/modes/`.
pub const BUNDLED: &[(&str, &str)] = &[
    ("ship.md", SHIP_MD),
    ("orchestrator.md", ORCHESTRATOR_MD),
    ("discuss.md", DISCUSS_MD),
    ("coordinator.md", COORDINATOR_MD),
    ("task.md", TASK_MD),
];

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Orchestrator => "orchestrator",
            Mode::Coordinator => "coordinator",
            Mode::Discuss => "discuss",
            Mode::Ship => "ship",
            Mode::Task => "task",
        }
    }

    /// The row's left icon: `◆` orchestrator, `❖` coordinator, `✎` discuss,
    /// `⇡` ship, `⚑` task.
    pub fn icon(self) -> &'static str {
        match self {
            Mode::Orchestrator => "◆",
            Mode::Coordinator => "❖",
            Mode::Discuss => "✎",
            Mode::Ship => "⇡",
            Mode::Task => "⚑",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "orchestrator" | "orch" => Some(Mode::Orchestrator),
            "coordinator" | "coord" => Some(Mode::Coordinator),
            "discuss" => Some(Mode::Discuss),
            "task" => Some(Mode::Task),
            "ship" => Some(Mode::Ship),
            _ => None,
        }
    }

    /// The serde name back to the mode (no aliases): the overlay's lenient read.
    pub fn from_wire(s: &str) -> Option<Self> {
        serde_json::from_value(serde_json::Value::String(s.to_string())).ok()
    }

    /// Whether builds from before `discuss` can parse this mode in `conversations.json`.
    /// The others are written under `mode_ext` (`ConversationOverlay::mode_ext`).
    pub fn read_by_older_builds(self) -> bool {
        matches!(self, Mode::Orchestrator | Mode::Ship)
    }

    fn embedded(self) -> &'static str {
        match self {
            Mode::Orchestrator => ORCHESTRATOR_MD,
            Mode::Coordinator => COORDINATOR_MD,
            Mode::Task => TASK_MD,
            Mode::Discuss => DISCUSS_MD,
            Mode::Ship => SHIP_MD,
        }
    }

    /// The protocol: the installed file (the user may have edited it), else the copy
    /// built into this binary.
    pub fn protocol(self) -> String {
        modes_dir()
            .map(|d| d.join(format!("{}.md", self.name())))
            .and_then(|f| std::fs::read_to_string(f).ok())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| self.embedded().to_string())
    }
}

/// What a human picks from, in this order: discuss sits before ship because that is the
/// way a conversation moves. The selectors (sidebar, TUI) list these; web.html and
/// board.html copy them in their `MODES` table, held to it by a test below.
pub const CHOICES: [Option<Mode>; 5] = [
    None,
    Some(Mode::Orchestrator),
    Some(Mode::Coordinator),
    Some(Mode::Discuss),
    Some(Mode::Ship),
];

/// `CHOICES`, plus the current mode when it is one only hive sets (`task`): shown as
/// what it is, and left by picking another.
pub fn choices(current: Option<Mode>) -> Vec<Option<Mode>> {
    let mut v = CHOICES.to_vec();
    if !v.contains(&current) {
        v.push(current);
    }
    v
}

/// The selectors' name for a mode, or for having none.
pub fn label(m: Option<Mode>) -> &'static str {
    match m {
        None => "None",
        Some(Mode::Orchestrator) => "Orchestrator",
        Some(Mode::Coordinator) => "Coordinator",
        Some(Mode::Discuss) => "Discuss",
        Some(Mode::Ship) => "Ship",
        Some(Mode::Task) => "Task",
    }
}

/// What it does, in at most 18 cells: the sidebar is 40 columns wide and the name
/// stands before it.
pub fn about(m: Option<Mode>) -> &'static str {
    match m {
        None => "plain conversation",
        Some(Mode::Orchestrator) => "delegates features",
        Some(Mode::Coordinator) => "routes to projects",
        Some(Mode::Discuss) => "plans it with you",
        Some(Mode::Ship) => "builds a PR alone",
        Some(Mode::Task) => "one job, reports",
    }
}

/// What the views add where a mode is spelled out and Claude has not been told ([`untold`]).
pub const UNTOLD: &str = "not told yet";

pub fn modes_dir() -> Option<std::path::PathBuf> {
    crate::common::persistence::hive_home().map(|h| h.join("modes"))
}

/// What a hook should put in front of the model this time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inject {
    Full(Mode),
    Reminder(Mode),
    /// The mode named was turned off since it was last injected.
    Off(String),
    Nothing,
}

/// The rule, pure. `fresh_context`: the protocol may have left the context (a
/// compact, a resume) — inject it whole whatever was injected before.
pub fn decide(mode: Option<Mode>, injected: Option<&str>, fresh_context: bool) -> Inject {
    match (mode, injected) {
        (Some(m), _) if fresh_context => Inject::Full(m),
        (Some(m), Some(i)) if i == m.name() => Inject::Reminder(m),
        (Some(m), _) => Inject::Full(m),
        (None, Some(i)) if Mode::parse(i).is_some() => Inject::Off(i.to_string()),
        (None, _) => Inject::Nothing,
    }
}

impl Inject {
    /// `mode_injected` once this has been delivered.
    pub fn recorded(&self, before: Option<&str>) -> Option<String> {
        match self {
            Inject::Full(m) | Inject::Reminder(m) => Some(m.name().to_string()),
            Inject::Off(_) => None,
            Inject::Nothing => before.map(str::to_string),
        }
    }

    pub fn text(&self) -> Option<String> {
        match self {
            Inject::Full(m) => Some(m.protocol()),
            Inject::Reminder(m) => Some(format!(
                "[hive] {} mode is on — keep following its protocol (~/.hive/modes/{}.md).",
                m.name(),
                m.name()
            )),
            Inject::Off(m) => Some(off_notice(m)),
            Inject::Nothing => None,
        }
    }
}

pub fn off_notice(mode: &str) -> String {
    format!("[hive] {mode} mode is off: stop that protocol and wait for instructions.")
}

/// The mode Claude has still to be told about: the one it is in, or, turned off, the one
/// it was in. By the hook's own rule, so what is shown and what is sent can't differ.
/// `starting`: a child hive started a moment ago. Its first hook delivers the mode, so
/// until then it is on its way, not late.
pub fn untold(o: &ConversationOverlay, starting: bool) -> Option<Mode> {
    match decide(o.mode, o.mode_injected.as_deref(), false) {
        Inject::Full(_) if starting && o.mode_injected.is_none() => None,
        Inject::Full(m) => Some(m),
        Inject::Off(was) => Mode::parse(&was),
        Inject::Reminder(_) | Inject::Nothing => None,
    }
}

/// What a fork's first message says about the mode of its source, one line. `None` when
/// the source has no mode and none is left in its history.
pub fn fork_notice(source: Option<&ConversationOverlay>) -> Option<String> {
    let o = source?;
    // Both, when it was switched and not told yet: the history holds the first.
    let mut names: Vec<&str> = o.mode_injected.as_deref().into_iter().collect();
    names.extend(o.mode.map(Mode::name).filter(|m| !names.contains(m)));
    let whose = format!("The original's {} mode", names.join(" / "));
    (!names.is_empty()).then(|| off_in_fork(&whose))
}

/// The same when the overlay can't be read, so whether the source has a mode is not known.
pub fn fork_notice_unknown() -> String {
    off_in_fork("If the original is in a hive mode, that mode")
}

fn off_in_fork(whose: &str) -> String {
    format!(
        "{whose} is off in this fork: its protocol above no longer applies. If hive turns \
         a mode on here, it sends you the protocol again."
    )
}

/// The mode a conversation started by `/clear` takes from the one it replaces in the
/// window. Orchestrator and coordinator always: they are how a person uses the window.
/// Ship and discuss only when nobody spawned it: a child's brief is gone with the context,
/// and `reports_to` stays on the old id, so the protocol would send the new one to build
/// without a brief and to report to a manager it does not have. Task never: it is one job
/// for a manager. (The children of an orchestrator stay with the old id too: what they
/// report is in the inbox of the conversation left behind.)
pub fn carried(old: &ConversationOverlay) -> Option<Mode> {
    old.mode.filter(|m| match m {
        Mode::Orchestrator | Mode::Coordinator => true,
        Mode::Discuss | Mode::Ship => old.reports_to.is_none(),
        Mode::Task => false,
    })
}

/// Left by `SessionEnd` for the `SessionStart` of the same Claude process.
#[derive(Debug, Serialize, Deserialize)]
struct Cleared {
    from: String,
    /// Unix seconds.
    at: i64,
}

/// The two hooks of a `/clear` run one right after the other. Older than this, the note is
/// from another one, or its pid now belongs to another Claude.
const CLEARED_SECS: i64 = 60;

impl Cleared {
    /// The conversation `new` replaces, when that is certain.
    fn replaced_by(self, new: &str, now: i64) -> Option<String> {
        let fresh = (0..=CLEARED_SECS).contains(&(now - self.at));
        (fresh && self.from != new).then_some(self.from)
    }
}

/// The note of the Claude process that runs this hook. `None` when Claude did not say
/// which one it is.
fn cleared_file() -> Option<std::path::PathBuf> {
    let pid: u32 = std::env::var("CLAUDE_PID").ok()?.parse().ok()?;
    let dir = crate::common::persistence::cache_dir()?.join("cleared");
    Some(dir.join(format!("{pid}.json")))
}

/// Run by the `SessionEnd` hook of a `/clear`: conversation `id` is being replaced. Always
/// noted, mode or not: what to carry is decided once, by [`carry_over`].
pub fn note_cleared(id: &str) {
    let Some(file) = cleared_file() else { return };
    let note = Cleared {
        from: id.to_string(),
        at: chrono::Utc::now().timestamp(),
    };
    let write = || -> anyhow::Result<()> {
        std::fs::create_dir_all(file.parent().unwrap_or(&file))?;
        let tmp = file.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string(&note)?)?;
        Ok(std::fs::rename(&tmp, &file)?)
    };
    if let Err(e) = write() {
        // One left by an earlier `/clear` would name the wrong conversation.
        let _ = std::fs::remove_file(&file);
        eprintln!("hive: the mode of {id} is not kept through /clear: {e}");
    }
}

/// Run by the `SessionStart` hook of a `/clear`, before [`hook_context`]: conversation
/// `new` takes the mode of the one it replaces. The mode is read now, so one picked while
/// the hooks ran counts; one already set on `new` stays. A failure goes to stderr, which
/// Claude shows in its hook log: a hook must not fail.
pub fn carry_over(new: &str) {
    let Some(file) = cleared_file() else { return };
    let Ok(text) = std::fs::read_to_string(&file) else {
        return;
    };
    // Taken once, whatever comes of it.
    let _ = std::fs::remove_file(&file);
    let old = serde_json::from_str::<Cleared>(&text)
        .ok()
        .and_then(|c| c.replaced_by(new, chrono::Utc::now().timestamp()));
    let Some(old) = old else { return };
    let carry = || -> anyhow::Result<()> {
        // Strict: a file that can't be read is not a conversation without a mode.
        let sidecar = ConversationSidecar::load_strict()?;
        let Some(mode) = sidecar.conversations.get(&old).and_then(carried) else {
            return Ok(());
        };
        ConversationSidecar::edit(new, |o| {
            if o.mode.is_none() && o.mode_injected.is_none() {
                o.mode = Some(mode);
            }
        })
    };
    if let Err(e) = carry() {
        eprintln!("hive: the mode of {old} is not kept through /clear: {e}");
    }
}

/// Run by hive's `UserPromptSubmit` and `SessionStart` hooks: the text to inject for
/// conversation `id`, recording it as injected. `None` — the common case, no mode —
/// costs one read of `conversations.json` and a substring check.
pub fn hook_context(id: &str, fresh_context: bool) -> Option<String> {
    let file = crate::common::persistence::cache_dir()?.join("conversations.json");
    // Neither field can be set without the word appearing in the file.
    if !std::fs::read_to_string(&file).ok()?.contains("\"mode") {
        return None;
    }
    let overlay = ConversationSidecar::load().conversations.get(id).cloned()?;
    let before = overlay.mode_injected.as_deref();
    let inject = decide(overlay.mode, before, fresh_context);
    let text = inject.text()?;
    let after = inject.recorded(before);
    if after.as_deref() != before {
        let _ = ConversationSidecar::edit(id, |o| o.mode_injected = after);
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// web.html and board.html carry the names, icons, labels and descriptions in their
    /// own `MODES` table: a change here must be made there too.
    #[test]
    fn the_wire_names_and_icons_the_pages_copy() {
        assert_eq!(
            serde_json::to_string(&Mode::Orchestrator).unwrap(),
            "\"orchestrator\""
        );
        assert_eq!(serde_json::to_string(&Mode::Ship).unwrap(), "\"ship\"");
        assert_eq!(
            serde_json::to_string(&Mode::Discuss).unwrap(),
            "\"discuss\""
        );
        assert_eq!(
            (
                Mode::Orchestrator.icon(),
                Mode::Discuss.icon(),
                Mode::Ship.icon()
            ),
            ("◆", "✎", "⇡")
        );
        assert_eq!((Mode::Coordinator.icon(), Mode::Task.icon()), ("❖", "⚑"));
        // Each page's table is this one, whole and in order.
        let mut table = String::from("const MODES = [\n");
        for m in choices(Some(Mode::Task)) {
            // The lists pad by display width, and the sidebar has 18 cells for `about`.
            let width = unicode_width::UnicodeWidthStr::width;
            assert!(m.is_none_or(|m| width(m.icon()) == 1));
            assert!(width(about(m)) <= 18);
            let key = m.map_or("null".into(), |m| format!("'{}'", m.name()));
            let auto = if CHOICES.contains(&m) {
                ""
            } else {
                ", auto: true"
            };
            table += &format!(
                "  {{ key: {key}, icon: '{}', label: '{}', about: '{}'{auto} }},\n",
                m.map_or("", Mode::icon),
                label(m),
                about(m)
            );
        }
        table += "];\n";
        for page in [
            include_str!("../serve/web.html"),
            include_str!("../serve/board.html"),
        ] {
            assert!(page.contains(&table), "MODES must read:\n{table}");
        }
    }

    #[test]
    fn task_is_listed_only_where_it_is_on() {
        for m in CHOICES {
            assert_eq!(choices(m), CHOICES);
        }
        let on = choices(Some(Mode::Task));
        assert_eq!(on[..5], CHOICES);
        assert_eq!(on[5..], [Some(Mode::Task)]);
    }

    #[test]
    fn a_mode_is_injected_whole_once_then_reminded() {
        assert_eq!(
            decide(Some(Mode::Ship), None, false),
            Inject::Full(Mode::Ship)
        );
        assert_eq!(
            decide(Some(Mode::Ship), Some("ship"), false),
            Inject::Reminder(Mode::Ship)
        );
        // Changed since the last injection: whole again.
        assert_eq!(
            decide(Some(Mode::Orchestrator), Some("ship"), false),
            Inject::Full(Mode::Orchestrator)
        );
        // After a compact or resume the protocol may be gone from the context.
        assert_eq!(
            decide(Some(Mode::Ship), Some("ship"), true),
            Inject::Full(Mode::Ship)
        );
    }

    #[test]
    fn turning_a_mode_off_is_said_once() {
        let off = decide(None, Some("ship"), false);
        assert_eq!(off, Inject::Off("ship".into()));
        assert!(off.text().unwrap().contains("ship mode is off"));
        // Recorded as nothing injected: the next prompt says nothing at all.
        assert_eq!(off.recorded(Some("ship")), None);
        assert_eq!(decide(None, None, false), Inject::Nothing);
        assert_eq!(decide(None, None, true), Inject::Nothing);
        assert_eq!(Inject::Nothing.recorded(Some("x")), Some("x".into()));
    }

    fn overlay(mode: Option<Mode>, injected: Option<&str>) -> ConversationOverlay {
        ConversationOverlay {
            mode,
            mode_injected: injected.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn a_mode_is_untold_until_the_hook_has_sent_it() {
        let ship = Some(Mode::Ship);
        assert_eq!(untold(&overlay(ship, None), false), ship);
        assert_eq!(untold(&overlay(ship, Some("ship")), false), None);
        // Switched: the new one is untold.
        assert_eq!(untold(&overlay(ship, Some("discuss")), false), ship);
        // Turned off: the one Claude still follows.
        assert_eq!(untold(&overlay(None, Some("ship")), false), ship);
        assert_eq!(untold(&overlay(None, None), false), None);
        assert_eq!(untold(&overlay(None, Some("later")), false), None);
        // A child that is starting is told in a moment. Not so a switch made meanwhile.
        assert_eq!(untold(&overlay(ship, None), true), None);
        assert_eq!(untold(&overlay(ship, Some("discuss")), true), ship);
        assert_eq!(untold(&overlay(None, Some("ship")), true), ship);
    }

    #[test]
    fn a_fork_is_told_only_of_a_mode_its_source_had_or_was_told() {
        let said = |m, i| fork_notice(Some(&overlay(m, i)));
        assert_eq!(fork_notice(None), None);
        assert_eq!(said(None, None), None);
        for (m, i) in [
            (Some(Mode::Ship), Some("ship")),
            (Some(Mode::Ship), None),
            // Turned off in the source, which has not been told yet.
            (None, Some("ship")),
        ] {
            let s = said(m, i).unwrap();
            assert!(s.starts_with("The original's ship mode is off in this fork"));
        }
        let s = said(Some(Mode::Ship), Some("discuss")).unwrap();
        assert!(s.contains("discuss / ship mode is off"), "{s}");
        // Not known is said as not known, not left out.
        assert!(fork_notice_unknown().starts_with("If the original"));
    }

    #[test]
    fn clear_keeps_a_persons_mode_and_not_a_childs_job() {
        let own = |m| carried(&overlay(Some(m), None));
        let child = |m| {
            carried(&ConversationOverlay {
                reports_to: Some("mgr".into()),
                ..overlay(Some(m), None)
            })
        };
        for m in [Mode::Orchestrator, Mode::Coordinator] {
            assert_eq!((own(m), child(m)), (Some(m), Some(m)));
        }
        for m in [Mode::Discuss, Mode::Ship] {
            assert_eq!((own(m), child(m)), (Some(m), None));
        }
        assert_eq!((own(Mode::Task), child(Mode::Task)), (None, None));
        // Off counts as off, told or not.
        assert_eq!(carried(&overlay(None, Some("ship"))), None);
    }

    #[test]
    fn only_a_fresh_note_of_another_conversation_says_what_was_replaced() {
        let note = || Cleared {
            from: "old".into(),
            at: 1000,
        };
        assert_eq!(note().replaced_by("new", 1001).as_deref(), Some("old"));
        for (age, taken) in [(0, true), (CLEARED_SECS, true), (CLEARED_SECS + 1, false)] {
            assert_eq!(note().replaced_by("new", 1000 + age).is_some(), taken);
        }
        assert_eq!(note().replaced_by("new", 999), None);
        assert_eq!(note().replaced_by("old", 1001), None);
    }

    #[test]
    fn modes_parse_and_carry_their_protocol() {
        assert_eq!(Mode::parse("Ship"), Some(Mode::Ship));
        assert_eq!(Mode::parse("orchestrator"), Some(Mode::Orchestrator));
        assert_eq!(Mode::parse("off"), None);
        assert_eq!(Mode::parse("discuss"), Some(Mode::Discuss));
        assert_eq!(Mode::parse(Mode::Discuss.name()), Some(Mode::Discuss));
        // A child reports and sleeps; who merged its work removes it, by the same approval.
        for md in [SHIP_MD, TASK_MD, DISCUSS_MD] {
            assert!(!md.contains("--delete-worktree"));
        }
        assert!(SHIP_MD.contains("don't close it") && SHIP_MD.contains("**report again**"));
        for md in [ORCHESTRATOR_MD, COORDINATOR_MD] {
            assert!(md.contains("hive close --id <child> --delete-worktree"));
        }
        assert!(ORCHESTRATOR_MD.contains("covers this: don't ask again"));
        assert!(SHIP_MD.contains("hive msg parent --wait"));
        assert!(ORCHESTRATOR_MD.contains("--ship"));
        assert!(ORCHESTRATOR_MD.contains("--discuss"));
        // The switch is the child's own command, and only on the human's yes.
        assert!(DISCUSS_MD.contains("hive mode ship"));
        assert!(DISCUSS_MD.contains("explicit yes"));
        assert!(BUNDLED.iter().any(|(f, _)| *f == "discuss.md"));
        for m in [Mode::Coordinator, Mode::Task] {
            assert_eq!(Mode::parse(m.name()), Some(m));
            assert_eq!(Mode::from_wire(m.name()), Some(m));
            assert!(!m.read_by_older_builds());
            assert!(BUNDLED
                .iter()
                .any(|(f, _)| *f == format!("{}.md", m.name())));
        }
        // Leaving discuss for ship injects ship whole, not a reminder.
        assert_eq!(
            decide(Some(Mode::Ship), Some("discuss"), false),
            Inject::Full(Mode::Ship)
        );
        let json = serde_json::to_string(&Mode::Ship).unwrap();
        assert_eq!(json, "\"ship\"");
    }

    /// What an area may do alone and what needs the human is in BOTH protocols: the
    /// child must know to ask, and the manager must know not to say yes itself.
    #[test]
    fn both_sides_of_an_ask_carry_the_same_limits() {
        use crate::common::reports;
        // The files are hard-wrapped.
        let flat = |md: &str| {
            let md = md.replace("**", "");
            md.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let (task, coordinator) = (flat(TASK_MD), flat(COORDINATOR_MD));
        for md in [&task, &coordinator] {
            for limit in ["leaves the machine", "spends money", "deletes"] {
                assert!(md.contains(limit), "missing '{limit}'");
            }
        }
        assert!(task.contains("hive msg parent --wait"));
        assert!(coordinator.contains("never give that yes yourself"));
        assert!(task.contains("hive report"));
        assert!(task.contains("don't close it yourself") && task.contains("another `hive report`"));
        for cmd in ["hive ask", "hive overview", "hive read", "hive wait --any"] {
            assert!(coordinator.contains(cmd), "missing '{cmd}'");
        }
        // A coordinator's children are plain conversations, and plans are the human's.
        assert!(coordinator.contains("never `hive spawn`"));
        assert!(!coordinator.contains("hive spawn <"));
        assert!(coordinator.contains("hive ask <your own project>"));
        assert!(coordinator.contains("`hive ask <project> --plan` when the human"));
        assert!(coordinator.contains("`--plan-mode` instead for risky work"));
        assert!(task.contains("PLAN FIRST") && task.contains("PLAN MODE"));
        assert!(coordinator.contains("Never answer a prompt in another window"));
        assert!(task.contains("their approval is the yes for what the plan lists"));
        let orchestrator = flat(ORCHESTRATOR_MD);
        for md in [&coordinator, &orchestrator] {
            assert!(md.contains("You never approve"));
            assert!(md.contains("exactly what they said, changes included"));
            assert!(md.contains("covers what the plan lists, nothing more"));
        }
        // The words hive looks for, and the way to close a question answered elsewhere.
        for mark in [reports::PLAN_MARK, reports::PLAN_WAITING_MARK] {
            for md in [&task, &coordinator, &orchestrator] {
                assert!(md.contains(mark), "missing '{mark}'");
            }
        }
        assert!(task.contains("hive msg --reply-to <your plan's"));
        assert!(task.contains("only when this project's CLAUDE.md asks for that flow"));
        // Any project of this shape can be the front door.
        for md in [TASK_MD, COORDINATOR_MD] {
            assert!(!md.to_lowercase().contains("secretary"));
        }
    }
}
