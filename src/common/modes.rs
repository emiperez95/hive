//! Conversation modes: `orchestrator` and `ship` (`hive mode`, `hive spawn --ship`,
//! `/hive:mode`, the TUI's `o`). A mode is the TOP-LEVEL overlay field `mode`; its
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
    Ship,
}

pub const SHIP_MD: &str = include_str!("../../assets/modes/ship.md");
pub const ORCHESTRATOR_MD: &str = include_str!("../../assets/modes/orchestrator.md");

/// Files `hive setup` installs into `~/.hive/modes/`.
pub const BUNDLED: &[(&str, &str)] = &[("ship.md", SHIP_MD), ("orchestrator.md", ORCHESTRATOR_MD)];

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Orchestrator => "orchestrator",
            Mode::Ship => "ship",
        }
    }

    /// The row's left icon: `◆` orchestrator, `⇡` ship.
    pub fn icon(self) -> &'static str {
        match self {
            Mode::Orchestrator => "◆",
            Mode::Ship => "⇡",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "orchestrator" | "orch" => Some(Mode::Orchestrator),
            "ship" => Some(Mode::Ship),
            _ => None,
        }
    }

    /// none → orchestrator → ship → none: the TUI's `o`.
    pub fn cycle(m: Option<Mode>) -> Option<Mode> {
        match m {
            None => Some(Mode::Orchestrator),
            Some(Mode::Orchestrator) => Some(Mode::Ship),
            Some(Mode::Ship) => None,
        }
    }

    fn embedded(self) -> &'static str {
        match self {
            Mode::Orchestrator => ORCHESTRATOR_MD,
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

    /// web.html and board.html carry these names and icons in their own `MODES` table:
    /// a change here must be made there too.
    #[test]
    fn the_wire_names_and_icons_the_pages_copy() {
        assert_eq!(
            serde_json::to_string(&Mode::Orchestrator).unwrap(),
            "\"orchestrator\""
        );
        assert_eq!(serde_json::to_string(&Mode::Ship).unwrap(), "\"ship\"");
        assert_eq!((Mode::Orchestrator.icon(), Mode::Ship.icon()), ("◆", "⇡"));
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
    fn modes_parse_cycle_and_carry_their_protocol() {
        assert_eq!(Mode::parse("Ship"), Some(Mode::Ship));
        assert_eq!(Mode::parse("orchestrator"), Some(Mode::Orchestrator));
        assert_eq!(Mode::parse("off"), None);
        assert_eq!(Mode::cycle(None), Some(Mode::Orchestrator));
        assert_eq!(Mode::cycle(Some(Mode::Orchestrator)), Some(Mode::Ship));
        assert_eq!(Mode::cycle(Some(Mode::Ship)), None);
        assert!(SHIP_MD.contains("hive close --delete-worktree"));
        assert!(SHIP_MD.contains("hive msg parent --wait"));
        assert!(ORCHESTRATOR_MD.contains("--ship"));
        let json = serde_json::to_string(&Mode::Ship).unwrap();
        assert_eq!(json, "\"ship\"");
    }
}
