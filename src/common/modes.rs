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

use serde::{Deserialize, Serialize};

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

pub fn modes_dir() -> Option<std::path::PathBuf> {
    dirs::home_dir().map(|h| h.join(".hive").join("modes"))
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

/// Run by hive's `UserPromptSubmit` and `SessionStart` hooks: the text to inject for
/// conversation `id`, recording it as injected. `None` — the common case, no mode —
/// costs one read of `conversations.json` and a substring check.
pub fn hook_context(id: &str, fresh_context: bool) -> Option<String> {
    use crate::common::registry::ConversationSidecar;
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

    #[test]
    fn modes_parse_and_carry_their_protocol() {
        assert_eq!(Mode::parse("Ship"), Some(Mode::Ship));
        assert_eq!(Mode::parse("orchestrator"), Some(Mode::Orchestrator));
        assert_eq!(Mode::parse("off"), None);
        assert_eq!(Mode::parse("discuss"), Some(Mode::Discuss));
        assert_eq!(Mode::parse(Mode::Discuss.name()), Some(Mode::Discuss));
        assert!(SHIP_MD.contains("hive close --delete-worktree"));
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
        assert!(task.contains("Never with `--delete-worktree`"));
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
