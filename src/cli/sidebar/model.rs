//! What the sidebar lists, as plain data — no terminal, no I/O.
//!
//! [`conv_rows`] flattens `/api/active` into one row per conversation, and
//! [`build_items`] turns rows + frozen + projects into the flat item list for
//! the current view. The attention order is computed server-side
//! (`serve::server::rank_attention`), so this only groups and nests what the
//! API already ranked — it never re-derives a tier.

use std::collections::{HashMap, HashSet};

use super::api::{FrozenItem, ProjectItem};
use crate::common::finished::Finished;
use crate::common::registry::Stage;
use crate::ipc::messages::SessionStatus;
use crate::serve::web_types::{BoardCard, SessionView, WindowView, RECENT_GROUPS};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum View {
    #[default]
    Live,
    Attention,
    Projects,
    /// Never written to `sidebar.json` under this name: an older build refuses the whole file
    /// for a view it can't name (`Prefs::to_json`).
    #[serde(skip)]
    Recent,
}

/// Where a session lives: its project, and the worktree branch when it is one.
#[derive(Debug, Clone, PartialEq)]
pub struct Place {
    pub key: String,
    pub label: String,
    pub emoji: String,
    pub branch: Option<String>,
}

impl Place {
    /// `emoji label · branch`, the second line of an attention row.
    pub fn line(&self) -> String {
        let head = [self.emoji.as_str(), self.label.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        match &self.branch {
            Some(b) => format!("{head} · {b}"),
            None => head,
        }
    }
}

/// One conversation row (or a windowless session's single row).
#[derive(Debug, Clone, PartialEq)]
pub struct Conv {
    pub session: String,
    /// `None` for a session with no windows — switching goes to the session.
    pub window_index: Option<String>,
    pub session_id: Option<String>,
    pub pane_id: Option<String>,
    pub title: String,
    pub place: Place,
    pub tier: u8,
    pub rank: Option<u32>,
    /// Its place in the Recent view (`WindowView::recent_rank`) and its heading there.
    pub recent: Option<u32>,
    pub recent_heading: &'static str,
    pub status: Option<SessionStatus>,
    /// It sleeps: its window shows a view of it, and no Claude runs there.
    pub asleep: bool,
    /// The dashboard says that "hide sleeping" may leave it out.
    pub hideable: bool,
    pub age: String,
    /// Since it was last used, the age in the Recent view: "now" for one that works. One that is
    /// active because it waits keeps its own, though it stands on top.
    pub used: String,
    /// Working or blocked: the cache never colours this row's age. From the status, since
    /// the server leaves a skipped session's tier at idle.
    pub busy: bool,
    /// When the prompt cache expires; `None` = unknown.
    pub cache: Option<crate::common::cache_warmth::CacheInfo>,
    pub unseen: bool,
    pub skipped: bool,
    /// The machine it runs on, when that is not this one. A click opens the window
    /// attached to it (`App::switch_to`).
    pub host: Option<String>,
    /// Mode, spawn parent and message mark (`/api/active`); `None` = nothing to draw.
    pub marks: Option<crate::common::reports::ConvMarks>,
    /// A finished child, by the dashboard's word: where the fold that holds its row goes.
    pub finished: Option<Finished>,
    /// Why automatic sleep leaves it alone, when something is in the way.
    pub kept: Option<crate::common::auto_sleep::KeptAwake>,
    /// Why it is active though it doesn't work, in the dashboard's words (`WindowView::active_why`).
    pub why: Vec<String>,
}

impl Conv {
    pub fn blocks(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.blocks_human())
    }

    /// May its row be folded away? A skipped one has a fold of its own.
    pub fn folds(&self) -> bool {
        self.finished.is_some() && !self.skipped
    }

    /// What tells its row from the others, also one of a session without a Claude.
    fn row(&self) -> String {
        format!(
            "{}:{}",
            self.session,
            self.window_index.as_deref().unwrap_or("")
        )
    }
}

/// The project registry, indexed the two ways a session name is resolved.
#[derive(Debug, Default)]
pub struct Projects {
    pub list: Vec<ProjectItem>,
    by_key: HashMap<String, usize>,
    by_session: HashMap<String, usize>,
}

impl Projects {
    pub fn new(list: Vec<ProjectItem>) -> Self {
        let by_key = list
            .iter()
            .enumerate()
            .map(|(i, p)| (p.key.clone(), i))
            .collect();
        let by_session = list
            .iter()
            .enumerate()
            .map(|(i, p)| (p.session_name.clone(), i))
            .collect();
        Self {
            list,
            by_key,
            by_session,
        }
    }

    fn key(&self, k: &str) -> Option<&ProjectItem> {
        self.by_key.get(k).map(|&i| &self.list[i])
    }

    fn session(&self, s: &str) -> Option<&ProjectItem> {
        self.by_session.get(s).map(|&i| &self.list[i])
    }
}

/// Where a session lives, from its name (see "Session names" in CLAUDE.md):
/// `📊 [avateen] live-avatar` → project avateen, worktree live-avatar;
/// `📊 Avateen` → project avateen. A worktree of an unregistered project still
/// groups, labelled by its key.
pub fn place_of(session: &str, projects: &Projects) -> Place {
    if let (Some(open), Some(close)) = (session.find('['), session.find(']')) {
        if open < close {
            let key = &session[open + 1..close];
            let branch = session[close + 1..].trim();
            let p = projects.key(key);
            let emoji = p
                .map(|p| p.emoji.clone())
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| session[..open].trim().to_string());
            return Place {
                key: key.to_string(),
                label: p.map_or_else(|| key.to_string(), |p| p.display_name.clone()),
                emoji,
                branch: Some(if branch.is_empty() {
                    "(worktree)".into()
                } else {
                    branch.into()
                }),
            };
        }
    }
    if let Some(p) = projects.session(session) {
        return Place {
            key: p.key.clone(),
            label: p.display_name.clone(),
            emoji: p.emoji.clone(),
            branch: None,
        };
    }
    let (emoji, rest) = split_emoji(session);
    Place {
        key: session.to_string(),
        label: if rest.is_empty() { session } else { rest }.to_string(),
        emoji: emoji.to_string(),
        branch: None,
    }
}

/// A leading non-ASCII word (the session emoji) and the rest.
pub fn split_emoji(name: &str) -> (&str, &str) {
    match name.split_once(' ') {
        Some((head, rest)) if !head.is_empty() && !head.is_ascii() => (head, rest.trim()),
        _ => ("", name),
    }
}

/// One row per CONVERSATION, in the server's session order — a session hosting
/// three contributes three rows. A session with no windows contributes one.
pub fn conv_rows(
    sessions: &[SessionView],
    projects: &Projects,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<Conv> {
    let age_since = |iso: Option<&str>| {
        iso.and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| dur((now - t.with_timezone(&chrono::Utc)).num_seconds().max(0) as u64))
            .unwrap_or_default()
    };
    let mut out = Vec::new();
    for s in sessions {
        // Another machine's session is `"<session> @<host>"`: place it by the bare name,
        // so it takes its project's icon, and carry the machine in the key and the label,
        // so it is a group of its own that reads as living elsewhere (`✗` = not answering).
        let mut place = match &s.host {
            Some(h) => place_of(
                crate::common::registry::bare_session_name(&s.name, h),
                projects,
            ),
            None => place_of(&s.name, projects),
        };
        if let Some(h) = &s.host {
            place.key = format!("{} @{h}", place.key);
            place.label = format!(
                "{} @{h}{}",
                place.label,
                if s.unreachable { " ✗" } else { "" }
            );
        }
        if s.windows.is_empty() {
            out.push(Conv {
                session: s.name.clone(),
                window_index: None,
                session_id: None,
                pane_id: None,
                title: split_emoji(&s.name).1.to_string(),
                place,
                tier: 2,
                rank: None,
                recent: None,
                recent_heading: "",
                status: s.status.clone(),
                asleep: false,
                hideable: false,
                age: age_since(s.last_activity.as_deref()),
                used: age_since(s.last_activity.as_deref()),
                busy: false,
                cache: None,
                unseen: false,
                skipped: s.skipped,
                host: s.host.clone(),
                marks: None,
                finished: s.finished.clone(),
                kept: None,
                why: Vec::new(),
            });
            continue;
        }
        for w in &s.windows {
            let named = !w.window_name.is_empty()
                && !w
                    .window_name
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '.');
            // Working and blocked rows show how long they've held the state —
            // their last_activity is stamped by every tool call, so always "now".
            let held =
                (w.attention == 0 || w.attention == 3) && w.status != Some(SessionStatus::Waiting);
            out.push(Conv {
                session: s.name.clone(),
                window_index: Some(w.window_index.clone()),
                session_id: w.session_id.clone(),
                pane_id: Some(w.pane_id.clone()),
                title: if named {
                    w.window_name.clone()
                } else if let Some(t) = &w.title {
                    // A machine with a stock tmux leaves the window named after the
                    // process (`2.1.322`); the conversation's own title says more.
                    t.clone()
                } else {
                    format!("Window {}", w.window_index)
                },
                place: place.clone(),
                tier: w.attention,
                rank: w.attention_rank,
                recent: w.recent_rank,
                recent_heading: recent_heading(w),
                status: w.status.clone(),
                asleep: w.asleep.is_some(),
                hideable: w.hideable,
                age: if held {
                    w.state_secs.map(|s| dur(u64::from(s))).unwrap_or_default()
                } else {
                    age_since(w.last_activity.as_deref())
                },
                // As `rank_recent` places it: a silent machine's row goes by its time.
                used: if w.attention == 3 && !s.unreachable {
                    dur(0)
                } else {
                    age_since(w.last_activity.as_deref())
                },
                busy: !matches!(w.status, None | Some(SessionStatus::Waiting)),
                cache: w.cache,
                unseen: w.unseen,
                skipped: s.skipped,
                host: s.host.clone(),
                marks: w.marks.clone(),
                finished: w.finished.clone(),
                kept: w.kept_awake.clone(),
                why: w.active_why.clone(),
            });
        }
    }
    out
}

/// The heading `w` stands under in the Recent view. A dashboard older than this sidebar only names
/// the day.
fn recent_heading(w: &WindowView) -> &'static str {
    const DAYS: [&str; 4] = ["TODAY", "YESTERDAY", "LAST 7 DAYS", "OLDER"];
    let heading = match w.recent_group {
        Some(g) => RECENT_GROUPS.get(usize::from(g)),
        None => DAYS.get(usize::from(w.recent_day)),
    };
    heading.copied().unwrap_or("OLDER")
}

pub fn dur(s: u64) -> String {
    match s {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

/// Compact state vocabulary, matching the TUI's: idle / work / flow / perm /
/// plan / ask / edit. The dashboard's longer labels ("Edit Approval") don't
/// fit a panel column.
pub fn state_word(st: &Option<SessionStatus>) -> &'static str {
    match st {
        None => "—",
        Some(SessionStatus::Waiting) => "idle",
        Some(SessionStatus::Working) | Some(SessionStatus::Unknown) => "work",
        Some(SessionStatus::QuestionAsked) => "ask",
        Some(SessionStatus::PlanReview) => "plan",
        Some(SessionStatus::NeedsPermission { .. }) => "perm",
        Some(SessionStatus::EditApproval { .. }) => "edit",
        Some(SessionStatus::RunningWorkflow { .. }) => "flow",
        Some(SessionStatus::NeedsInput { .. }) => "needs",
    }
}

/// What a card's conversation is doing: its word and the status that colours it.
/// A frozen or closed card has no process, so whatever status the transcript last
/// showed says nothing about it.
pub fn card_state(c: &BoardCard) -> (&str, Option<SessionStatus>) {
    match c.kind.as_str() {
        "closed" if c.asleep.is_some() => ("asleep", None),
        k @ ("frozen" | "closed") => (k, None),
        "foreman" => ("in foreman", None),
        _ if c.asleep.is_some() => ("asleep", None),
        _ => (state_word(&c.status), c.status.clone()),
    }
}

/// A card's project. A conversation in an unregistered project has no
/// `project_key`, so its parent's project half stands in.
fn card_project(c: &BoardCard) -> Option<&str> {
    c.project_key.as_deref().or_else(|| {
        c.parent
            .as_deref()
            .map(|p| p.split('/').next().unwrap_or(p))
    })
}

/// Every card in the project of conversation `id`, worktrees included, by board
/// column in board order. Within a column the server's attention order holds.
/// Columns with no card are left out.
pub fn project_board<'a>(cards: &'a [BoardCard], id: &str) -> Vec<(Stage, Vec<&'a BoardCard>)> {
    let Some(project) = cards.iter().find(|c| c.id == id).and_then(card_project) else {
        return Vec::new();
    };
    [Stage::Now, Stage::Waiting, Stage::Later, Stage::Done]
        .into_iter()
        .map(|stage| {
            let col = cards
                .iter()
                .filter(|c| c.stage == stage && card_project(c) == Some(project))
                .collect();
            (stage, col)
        })
        .filter(|(_, col): &(Stage, Vec<&BoardCard>)| !col.is_empty())
        .collect()
}

/// The two folded sections below every list view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sect {
    Skipped,
    Frozen,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// Dim one-line text (counts, "no conversations").
    Note(String),
    Blank,
    /// How many rows "hide sleeping" left out of this list. Enter or a click shows them.
    Asleep(usize),
    /// Which of them it left out here: projects with nothing else to show, or an open
    /// project's own. A click shows them too.
    AsleepHere(String),
    /// The finished children of one conversation, which stand below it when `open`. `key` is
    /// what is remembered of an open one ([`ListState::finished_open`]). `of`: their manager's
    /// project, where nothing above the line says it.
    Finished {
        key: String,
        n: usize,
        open: bool,
        indent: u8,
        of: Option<String>,
    },
    /// A heading of the Recent view.
    When(&'static str),
    /// An attention tier heading.
    Tier {
        tier: u8,
        n: usize,
    },
    /// A session / project heading carrying that project's mute.
    Group {
        emoji: String,
        label: String,
        key: String,
    },
    /// A worktree heading inside a nested group.
    Worktree(String),
    Section {
        sect: Sect,
        n: usize,
        open: bool,
    },
    ProjectHead {
        key: String,
        emoji: String,
        label: String,
        archived: bool,
        /// The rows it holds, and how many more sleep and are hidden.
        count: usize,
        asleep: usize,
        open: bool,
    },
    /// Index into the conv rows. `flat` = the two-line attention row.
    /// `branch` = the only row of its worktree in this list, shown under the
    /// project with the branch ahead of its title instead of a heading of its own.
    Conv {
        idx: usize,
        flat: bool,
        indent: u8,
        branch: Option<String>,
        /// Nesting under the conversation that spawned it (`↳`): 0 = not nested.
        tree: u8,
    },
    Frozen {
        idx: usize,
        indent: u8,
        branch: Option<String>,
        tree: u8,
    },
}

impl Item {
    /// Can the cursor rest here (and Enter act on it)?
    pub fn selectable(&self) -> bool {
        matches!(
            self,
            Item::Conv { .. }
                | Item::Frozen { .. }
                | Item::Section { .. }
                | Item::ProjectHead { .. }
                | Item::Asleep(_)
                | Item::Finished { .. }
        )
    }

    /// A key that survives a rebuild, so the cursor stays on the same thing
    /// when the list under it is refreshed.
    pub fn key(&self, convs: &[Conv], frozen: &[FrozenItem]) -> Option<String> {
        match self {
            Item::Conv { idx, .. } => convs.get(*idx).map(|c| format!("c:{}", c.row())),
            Item::Frozen { idx, .. } => frozen.get(*idx).map(|f| format!("f:{}", f.key)),
            Item::Section { sect, .. } => Some(format!("s:{sect:?}")),
            Item::ProjectHead { key, .. } => Some(format!("p:{key}")),
            Item::Asleep(_) => Some("asleep".into()),
            Item::Finished { key, .. } => Some(format!("done:{key}")),
            _ => None,
        }
    }
}

/// Fold state the user controls, remembered across launches.
pub struct ListState<'a> {
    pub view: View,
    pub skipped_open: bool,
    pub frozen_open: bool,
    pub show_archived: bool,
    pub expanded: &'a HashSet<String>,
    /// The sleeping conversations left out of every view, by id ([`to_hide`]). Empty when
    /// "hide sleeping" is off.
    pub hidden: &'a HashSet<String>,
    /// The folds of finished children that are open, by [`Item::Finished`]'s `key`.
    pub finished_open: &'a HashSet<String>,
    /// The finished ones on the person's screen ([`finished_on_screen`]): each has its row, in
    /// the place it would have otherwise, while its fold is closed.
    pub finished_shown: &'a HashSet<String>,
}

impl ListState<'_> {
    fn hides(&self, c: &Conv) -> bool {
        c.session_id
            .as_ref()
            .is_some_and(|id| self.hidden.contains(id))
    }
}

/// The rows of finished children that are on the person's screen.
pub fn finished_on_screen(convs: &[Conv], on_screen: impl Fn(&Conv) -> bool) -> HashSet<String> {
    let shown = convs.iter().filter(|c| c.folds() && on_screen(c));
    shown.map(Conv::row).collect()
}

/// What "hide sleeping" leaves out: what the dashboard says may go, but for the conversation
/// that is on the person's screen, and the finished children, which have folds of their own.
pub fn to_hide(convs: &[Conv], on_screen: impl Fn(&Conv) -> bool) -> HashSet<String> {
    convs
        .iter()
        .filter(|c| c.hideable && !c.folds() && !on_screen(c))
        .filter_map(|c| c.session_id.clone())
        .collect()
}

const TIERS: [u8; 4] = [0, 1, 2, 3];

/// The project's env (auth profile), lowercased; empty = default, so it sorts first.
fn env_of(projects: &Projects, key: &str) -> String {
    projects
        .list
        .iter()
        .find(|p| p.key == key)
        .map(|p| p.auth_profile.to_lowercase())
        .unwrap_or_default()
}

/// Env first, then project name — the one order every project list uses.
fn project_order(projects: &Projects, place: &Place) -> (String, String) {
    (env_of(projects, &place.key), place.label.to_lowercase())
}

pub fn build_items(
    st: &ListState,
    convs: &[Conv],
    frozen: &[FrozenItem],
    projects: &Projects,
) -> Vec<Item> {
    let mut away: HashSet<usize> = (0..convs.len()).filter(|&i| convs[i].folds()).collect();
    let (items, folds) = build_without(st, convs, frozen, projects, &away);
    // The one on the screen stays listed where its fold is closed. In an open one it is there
    // already, and moving it out would move the rows under the keys that walk the list.
    let closed = |f: &&Fold| !st.finished_open.contains(&f.key);
    let shown: Vec<usize> = (folds.iter().filter(closed).flat_map(|f| &f.rows))
        .copied()
        .filter(|&i| st.finished_shown.contains(&convs[i].row()))
        .collect();
    if shown.is_empty() {
        return items;
    }
    away.retain(|i| !shown.contains(i));
    build_without(st, convs, frozen, projects, &away).0
}

/// [`build_items`] with the rows in `away` only in the folds of finished children, which are
/// returned as well.
fn build_without(
    st: &ListState,
    convs: &[Conv],
    frozen: &[FrozenItem],
    projects: &Projects,
    away: &HashSet<usize>,
) -> (Vec<Item>, Vec<Fold>) {
    let mut items = Vec::new();
    // Skipped rows have their own fold, which hides them already. Only the Projects view
    // lists them with the others.
    let asleep = convs
        .iter()
        .filter(|c| st.hides(c) && (st.view == View::Projects || !c.skipped))
        .count();
    let nothing = if asleep > 0 || !away.is_empty() {
        "Nothing awake"
    } else {
        "No live conversations"
    };
    let flat = |idx: usize| Item::Conv {
        idx,
        flat: true,
        indent: 0,
        branch: None,
        tree: 0,
    };
    // Frozen rows the Live list draws itself, so the Frozen fold leaves them out.
    let mut pulled: HashSet<usize> = HashSet::new();
    match st.view {
        View::Projects => {
            if asleep > 0 {
                items.push(Item::Asleep(asleep));
            }
            projects_view(&mut items, st, convs, frozen, projects, away);
            let folds = fold_finished(&mut items, st, convs, frozen, away, projects);
            return (items, folds);
        }
        View::Attention => {
            let mut ranked: Vec<usize> = (0..convs.len())
                .filter(|&i| !convs[i].skipped && convs[i].rank.is_some())
                .filter(|&i| !st.hides(&convs[i]) && !away.contains(&i))
                .collect();
            ranked.sort_by_key(|&i| convs[i].rank);
            if ranked.is_empty() {
                items.push(Item::Note(nothing.into()));
            }
            // Every tier renders open: idle is the list of windows free to take,
            // half of what this view is for.
            for t in TIERS {
                let mine: Vec<usize> = ranked
                    .iter()
                    .copied()
                    .filter(|&i| convs[i].tier == t)
                    .collect();
                if mine.is_empty() {
                    continue;
                }
                items.push(Item::Blank);
                items.push(Item::Tier {
                    tier: t,
                    n: mine.len(),
                });
                items.extend(mine.into_iter().map(flat));
            }
        }
        View::Recent => {
            let listed = |c: &Conv| !c.skipped && c.window_index.is_some();
            let mut ranked: Vec<usize> = (0..convs.len())
                .filter(|&i| listed(&convs[i]) && convs[i].recent.is_some())
                .filter(|&i| !st.hides(&convs[i]) && !away.contains(&i))
                .collect();
            ranked.sort_by_key(|&i| convs[i].recent);
            if ranked.is_empty() {
                // This sidebar restarts itself after an install, the dashboard does not.
                let old = convs.iter().any(|c| listed(c) && c.recent.is_none());
                items.push(Item::Note(
                    if old {
                        "Restart hive web for this view"
                    } else {
                        nothing
                    }
                    .into(),
                ));
            }
            let mut heading = None;
            for idx in ranked {
                let of = convs[idx].recent_heading;
                if heading.replace(of) != Some(of) {
                    items.push(Item::Blank);
                    items.push(Item::When(of));
                }
                items.push(flat(idx));
            }
        }
        View::Live => {
            // A manager that froze itself to wait (`hive wait`) keeps the place its
            // live row had: it is listed with the live rows, by its session.
            #[derive(Clone, Copy)]
            enum Row {
                Live(usize),
                Waiting(usize),
            }
            let waiting: Vec<(usize, Place)> = frozen
                .iter()
                .enumerate()
                .filter(|(_, f)| f.waiting())
                .map(|(i, f)| (i, place_of(&f.session_name, projects)))
                .collect();
            // `Row::Waiting` indexes `waiting`, which holds the frozen index and the place.
            let place = |r: Row| match r {
                Row::Live(i) => &convs[i].place,
                Row::Waiting(w) => &waiting[w].1,
            };
            let session = |r: Row| match r {
                Row::Live(i) => convs[i].session.as_str(),
                Row::Waiting(w) => frozen[waiting[w].0].session_name.as_str(),
            };
            let item = |r: Row, branch: Option<String>| match r {
                Row::Live(idx) => Item::Conv {
                    idx,
                    flat: false,
                    indent: 1,
                    branch,
                    tree: 0,
                },
                Row::Waiting(w) => Item::Frozen {
                    idx: waiting[w].0,
                    indent: 1,
                    branch,
                    tree: 0,
                },
            };
            let mut live: Vec<Row> = (0..convs.len())
                .filter(|&i| !convs[i].skipped && !st.hides(&convs[i]) && !away.contains(&i))
                .map(Row::Live)
                .collect();
            live.extend((0..waiting.len()).map(Row::Waiting));
            pulled.extend(waiting.iter().map(|(i, _)| *i));
            // Stable, so a session's windows (and sessions of one project) stay together.
            live.sort_by_cached_key(|&r| project_order(projects, place(r)));
            if live.is_empty() {
                items.push(Item::Note(nothing.into()));
            }
            // A worktree session with ONE conversation joins its project's
            // group; one with several keeps a group of its own, as before.
            let mut per: HashMap<(&str, &str), usize> = HashMap::new();
            for &r in &live {
                if let Some(b) = &place(r).branch {
                    *per.entry((&place(r).key, b)).or_default() += 1;
                }
            }
            let coupled = |p: &Place| {
                p.branch
                    .as_deref()
                    .is_some_and(|b| per[&(p.key.as_str(), b)] == 1)
            };
            let mut keys: Vec<&str> = Vec::new();
            for &r in &live {
                if !keys.contains(&place(r).key.as_str()) {
                    keys.push(&place(r).key);
                }
            }
            // A blank line between groups: without one the list read as cramped.
            let mut first = true;
            let mut head = |items: &mut Vec<Item>, emoji: &str, label: &str, key: &str| {
                if !first {
                    items.push(Item::Blank);
                }
                first = false;
                items.push(Item::Group {
                    emoji: emoji.to_string(),
                    label: label.to_string(),
                    key: key.to_string(),
                });
            };
            for key in keys {
                let mine: Vec<Row> = live
                    .iter()
                    .copied()
                    .filter(|&r| place(r).key == key)
                    .collect();
                // The checkout's own rows first, then the coupled worktrees.
                let mut under: Vec<Row> = mine
                    .iter()
                    .copied()
                    .filter(|&r| place(r).branch.is_none())
                    .collect();
                under.extend(mine.iter().copied().filter(|&r| coupled(place(r))));
                if let Some(&f) = under.first() {
                    let p = place(f);
                    head(&mut items, &p.emoji, &p.label, &p.key);
                    items.extend(under.into_iter().map(|r| item(r, place(r).branch.clone())));
                }
                // The worktrees with several rows, one group per session in first-seen
                // order. A waiting row is listed after the live ones, so its session
                // is not contiguous: gather by session, don't walk.
                let rest: Vec<Row> = mine
                    .into_iter()
                    .filter(|&r| place(r).branch.is_some() && !coupled(place(r)))
                    .collect();
                let mut sessions: Vec<&str> = Vec::new();
                for &r in &rest {
                    if !sessions.contains(&session(r)) {
                        sessions.push(session(r));
                    }
                }
                for name in sessions {
                    let (emoji, tail) = split_emoji(name);
                    head(
                        &mut items,
                        emoji,
                        if tail.is_empty() { name } else { tail },
                        key,
                    );
                    items.extend(
                        rest.iter()
                            .filter(|&&r| session(r) == name)
                            .map(|&r| item(r, None)),
                    );
                }
            }
        }
    }

    // A spawned conversation sits under the one that spawned it, frozen ones included:
    // pulled out of the Frozen fold below and nested in the Live list. The parent may
    // itself be a waiting manager, already placed above.
    if st.view == View::Live {
        let mut listed: HashSet<&str> = (0..convs.len())
            .filter(|i| !convs[*i].skipped && !st.hides(&convs[*i]) && !away.contains(i))
            .filter_map(|i| convs[i].session_id.as_deref())
            .collect();
        listed.extend(
            frozen
                .iter()
                .filter(|f| f.waiting())
                .map(|f| f.key.as_str()),
        );
        for (i, f) in frozen.iter().enumerate() {
            let parent = f.marks.as_ref().and_then(|m| m.reports_to.as_deref());
            if !pulled.contains(&i) && parent.is_some_and(|p| listed.contains(p)) {
                pulled.insert(i);
                items.push(Item::Frozen {
                    idx: i,
                    indent: 1,
                    branch: None,
                    tree: 0,
                });
            }
        }
        nest_children(&mut items, convs, frozen);
        if let Some(gone) = all_asleep(st, convs, &items, frozen, projects) {
            items.push(Item::Blank);
            items.push(Item::AsleepHere(gone));
        }
    }
    let folds = fold_finished(&mut items, st, convs, frozen, away, projects);
    if asleep > 0 {
        items.insert(0, Item::Asleep(asleep));
        if st.view == View::Live {
            items.insert(1, Item::Blank);
        }
    }
    let frozen_shown: Vec<usize> = (0..frozen.len()).filter(|i| !pulled.contains(i)).collect();

    // Skipped and Frozen sit below in both live views — set aside, not ranked.
    let skipped: Vec<usize> = (0..convs.len()).filter(|&i| convs[i].skipped).collect();
    if !skipped.is_empty() {
        let n = skipped
            .iter()
            .map(|&i| &convs[i].session)
            .collect::<HashSet<_>>()
            .len();
        items.push(Item::Blank);
        items.push(Item::Section {
            sect: Sect::Skipped,
            n,
            open: st.skipped_open,
        });
        if st.skipped_open {
            let entries = skipped
                .iter()
                .map(|&i| {
                    (
                        convs[i].place.clone(),
                        Item::Conv {
                            idx: i,
                            flat: false,
                            indent: 2,
                            branch: None,
                            tree: 0,
                        },
                    )
                })
                .collect();
            nested(&mut items, entries, projects);
        }
    }
    if !frozen_shown.is_empty() {
        items.push(Item::Blank);
        items.push(Item::Section {
            sect: Sect::Frozen,
            n: frozen_shown.len(),
            open: st.frozen_open,
        });
        if st.frozen_open {
            let entries = frozen_shown
                .iter()
                .map(|&i| (i, &frozen[i]))
                .map(|(i, f)| {
                    (
                        place_of(&f.session_name, projects),
                        Item::Frozen {
                            idx: i,
                            indent: 2,
                            branch: None,
                            tree: 0,
                        },
                    )
                })
                .collect();
            nested(&mut items, entries, projects);
        }
    }
    (items, folds)
}

/// The finished children under one line.
struct Fold {
    /// Their manager's id, or `p:<its project>` when that has no row.
    key: String,
    rows: Vec<usize>,
}

/// Put the lines of the finished children (`away`) into the list, and the rows of the open ones
/// below each. A line stands under the conversation that started them, after its other
/// children. Without a row for that one it ends its project, or the list when the project isn't
/// there either, and then says which one it is.
fn fold_finished(
    items: &mut Vec<Item>,
    st: &ListState,
    convs: &[Conv],
    frozen: &[FrozenItem],
    away: &HashSet<usize>,
    projects: &Projects,
) -> Vec<Fold> {
    let mut rows: Vec<usize> = away.iter().copied().collect();
    rows.sort_unstable();
    let tree = Finishes {
        st,
        convs,
        listed: items
            .iter()
            .filter_map(|it| ids_of(it, convs, frozen).0)
            .collect(),
        by_id: rows
            .iter()
            .filter_map(|&i| Some((convs[i].session_id.as_deref()?, i)))
            .collect(),
    };
    let mut folds: Vec<Fold> = Vec::new();
    for &i in &rows {
        let key = tree.fold_of(i, 0);
        match folds.iter_mut().find(|f| f.key == key) {
            Some(f) => f.rows.push(i),
            None => folds.push(Fold { key, rows: vec![i] }),
        }
    }
    let level = |it: &Item| match it {
        Item::Conv { tree, .. } | Item::Frozen { tree, .. } => Some(*tree),
        _ => None,
    };
    // The manager nearest to the top first: its line goes below all of its children, and theirs
    // are not in between yet.
    folds.sort_by_cached_key(|f| {
        let is = |it: &&Item| ids_of(it, convs, frozen).0.as_ref() == Some(&f.key);
        items.iter().find(is).and_then(level)
    });
    let mut at_end = false;
    for f in &folds {
        if tree.by_id.contains_key(f.key.as_str()) {
            continue; // it comes with its manager's row, inside another fold
        }
        let Some(project) = f.key.strip_prefix("p:") else {
            let is = |it: &Item| ids_of(it, convs, frozen).0.as_ref() == Some(&f.key);
            let Some(at) = items.iter().position(is) else {
                continue;
            };
            let mine = level(&items[at]).unwrap_or(0);
            let below = items[at + 1..].iter();
            let below = below.take_while(|it| level(it).is_some_and(|l| l > mine));
            let end = at + 1 + below.count();
            let lines = tree.lines(f, &folds, mine + 1, None);
            items.splice(end..end, lines);
            continue;
        };
        let head = items.iter().position(|it| {
            matches!(it, Item::Group { key, .. } | Item::ProjectHead { key, .. } if key == project)
        });
        let Some(head) = head else {
            if !std::mem::replace(&mut at_end, true) && !items.is_empty() {
                items.push(Item::Blank);
            }
            let name = projects.key(project);
            let name = name.map_or_else(|| project.to_string(), |p| p.display_name.clone());
            items.extend(tree.lines(f, &folds, 0, Some(name)));
            continue;
        };
        if matches!(items[head], Item::ProjectHead { open: false, .. }) {
            continue; // in a closed project there is nothing to see
        }
        let over = |it: &Item| {
            let next = matches!(it, Item::Group { .. } | Item::ProjectHead { .. });
            next || matches!(it, Item::Blank | Item::AsleepHere(_))
        };
        let rest = items[head + 1..].iter();
        let mut end = head + 1 + rest.take_while(|it| !over(it)).count();
        if matches!(&items[end - 1], Item::Note(_)) {
            items.remove(end - 1); // "No conversations"
            end -= 1;
        }
        items.splice(end..end, tree.lines(f, &folds, 0, None));
    }
    folds
}

/// The finished children of a list, as [`fold_finished`] asks about them.
struct Finishes<'a> {
    st: &'a ListState<'a>,
    convs: &'a [Conv],
    /// The ids that have a row outside of the folds.
    listed: HashSet<String>,
    /// The finished ones, by id.
    by_id: HashMap<&'a str, usize>,
}

impl Finishes<'_> {
    /// The fold that row `i` is in: that of its manager. When that one is folded away itself and
    /// can't be seen, the fold that it is in. `hops`: hand-edited data can go in a circle.
    fn fold_of(&self, i: usize, hops: usize) -> String {
        let c = &self.convs[i];
        let in_project = |key: &str| format!("p:{key}");
        let Some(f) = c.finished.as_ref().filter(|_| hops < 16) else {
            return in_project(&c.place.key);
        };
        if self.listed.contains(&f.manager) {
            return f.manager.clone();
        }
        match self.by_id.get(f.manager.as_str()) {
            Some(&up) if up != i => {
                let above = self.fold_of(up, hops + 1);
                match self.st.finished_open.contains(&above) {
                    true => f.manager.clone(),
                    false => above,
                }
            }
            _ => in_project(f.project.as_deref().unwrap_or(&c.place.key)),
        }
    }

    /// The line of fold `f`, and its rows when it is open, each with the fold of its own below.
    /// `level`: how deep they are nested under their manager, 0 = not at all, as in a flat view.
    fn lines(&self, f: &Fold, all: &[Fold], level: u8, of: Option<String>) -> Vec<Item> {
        let flat = matches!(self.st.view, View::Attention | View::Recent);
        let tree = if flat { 0 } else { level.min(2) };
        // As the rows beside them: see `nest_children` and `projects_view`.
        let indent = match self.st.view {
            _ if flat => 0,
            View::Projects => 2,
            _ => 1 + 2 * tree.saturating_sub(1),
        };
        let open = self.st.finished_open.contains(&f.key);
        let mut out = vec![Item::Finished {
            key: f.key.clone(),
            n: f.rows.len(),
            open,
            indent,
            of,
        }];
        if !open {
            return out;
        }
        for &idx in &f.rows {
            let c = &self.convs[idx];
            out.push(Item::Conv {
                idx,
                flat,
                indent,
                branch: c.place.branch.clone().filter(|_| !flat && tree == 0),
                tree,
            });
            let own = all.iter().find(|o| Some(&o.key) == c.session_id.as_ref());
            if let Some(own) = own {
                out.extend(self.lines(own, all, level + 1, None));
            }
        }
        out
    }
}

/// The projects with no row in the Live list because all of theirs sleep and are hidden, with
/// how many: "All asleep: Avateen 4 · Brain 2". A project must not vanish without a trace.
fn all_asleep(
    st: &ListState,
    convs: &[Conv],
    items: &[Item],
    frozen: &[FrozenItem],
    projects: &Projects,
) -> Option<String> {
    let shown: HashSet<String> = items
        .iter()
        .filter_map(|it| match it {
            Item::Conv { idx, .. } => Some(convs[*idx].place.key.clone()),
            Item::Frozen { idx, .. } => Some(place_of(&frozen[*idx].session_name, projects).key),
            _ => None,
        })
        .collect();
    let mut gone: Vec<(&Place, usize)> = Vec::new();
    for c in convs.iter().filter(|c| st.hides(c) && !c.skipped) {
        if shown.contains(&c.place.key) {
            continue;
        }
        match gone.iter_mut().find(|(p, _)| p.key == c.place.key) {
            Some((_, n)) => *n += 1,
            None => gone.push((&c.place, 1)),
        }
    }
    gone.sort_by_cached_key(|(p, _)| project_order(projects, p));
    let names: Vec<String> = gone
        .iter()
        .map(|(p, n)| format!("{} {n}", p.label))
        .collect();
    (!names.is_empty()).then(|| format!("All asleep: {}", names.join(" · ")))
}

/// The conversation an item is (its id) and the one that spawned it.
fn ids_of(item: &Item, convs: &[Conv], frozen: &[FrozenItem]) -> (Option<String>, Option<String>) {
    let parent =
        |m: Option<&crate::common::reports::ConvMarks>| m.and_then(|m| m.reports_to.clone());
    match item {
        Item::Conv { idx, .. } => convs
            .get(*idx)
            .map(|c| (c.session_id.clone(), parent(c.marks.as_ref())))
            .unwrap_or_default(),
        Item::Frozen { idx, .. } => frozen
            .get(*idx)
            .map(|f| (Some(f.key.clone()), parent(f.marks.as_ref())))
            .unwrap_or_default(),
        _ => (None, None),
    }
}

/// Move every row whose spawner is also listed to just under it, `tree` levels deep,
/// in list order — grandchildren under their parent in turn. Headings left with no row
/// under them go, and so do the blank lines they leave doubled. Deeper than two
/// levels is drawn at two (the cap `hive spawn` keeps).
pub fn nest_children(items: &mut Vec<Item>, convs: &[Conv], frozen: &[FrozenItem]) {
    let ids: Vec<(Option<String>, Option<String>)> =
        items.iter().map(|it| ids_of(it, convs, frozen)).collect();
    let present: HashSet<&str> = ids.iter().filter_map(|(id, _)| id.as_deref()).collect();
    let is_child = |i: usize| {
        let (id, parent) = &ids[i];
        parent
            .as_deref()
            .is_some_and(|p| present.contains(p) && id.as_deref() != Some(p))
    };
    // Children by parent id, in list order.
    let mut kids: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, (_, parent)) in ids.iter().enumerate() {
        if is_child(i) {
            kids.entry(parent.clone().unwrap_or_default())
                .or_default()
                .push(i);
        }
    }
    if kids.is_empty() {
        return;
    }
    fn place(
        out: &mut Vec<Item>,
        items: &[Item],
        ids: &[(Option<String>, Option<String>)],
        kids: &HashMap<String, Vec<usize>>,
        i: usize,
        level: u8,
        seen: &mut HashSet<usize>,
    ) {
        if !seen.insert(i) {
            return;
        }
        let mut it = items[i].clone();
        let lv = level.min(2);
        match &mut it {
            Item::Conv {
                indent,
                tree,
                branch,
                flat,
                ..
            } if lv > 0 => {
                *indent = 1 + 2 * (lv - 1);
                *tree = lv;
                *branch = None;
                *flat = false;
            }
            Item::Frozen {
                indent,
                tree,
                branch,
                ..
            } if lv > 0 => {
                *indent = 1 + 2 * (lv - 1);
                *tree = lv;
                *branch = None;
            }
            _ => {}
        }
        out.push(it);
        if let Some(id) = &ids[i].0 {
            for &k in kids.get(id).map(Vec::as_slice).unwrap_or(&[]) {
                place(out, items, ids, kids, k, level + 1, seen);
            }
        }
    }
    let mut out = Vec::with_capacity(items.len());
    let mut seen = HashSet::new();
    for i in 0..items.len() {
        if !is_child(i) {
            place(&mut out, items, &ids, &kids, i, 0, &mut seen);
        }
    }
    // A cycle in hand-edited data: whatever was never reached stays, un-nested.
    for (i, it) in items.iter().enumerate() {
        if !seen.contains(&i) {
            out.push(it.clone());
        }
    }
    // Drop headings with nothing under them, then doubled / leading blanks.
    let rowish = |it: &Item| matches!(it, Item::Conv { .. } | Item::Frozen { .. });
    let mut kept: Vec<Item> = Vec::with_capacity(out.len());
    for (n, it) in out.iter().enumerate() {
        if matches!(it, Item::Group { .. } | Item::Worktree(_)) {
            let has_row = out[n + 1..]
                .iter()
                .take_while(|x| !matches!(x, Item::Group { .. } | Item::Blank))
                .any(rowish);
            if !has_row {
                continue;
            }
        }
        if matches!(it, Item::Blank)
            && (kept.is_empty() || matches!(kept.last(), Some(Item::Blank)))
        {
            continue;
        }
        kept.push(it.clone());
    }
    while matches!(kept.last(), Some(Item::Blank)) {
        kept.pop();
    }
    *items = kept;
}

/// Entries bucketed by project, then worktree — source order kept at every level.
fn nested(items: &mut Vec<Item>, mut entries: Vec<(Place, Item)>, projects: &Projects) {
    entries.sort_by_cached_key(|(p, _)| project_order(projects, p));
    for g in bucket(entries) {
        items.push(Item::Group {
            emoji: g.place.emoji.clone(),
            label: g.place.label.clone(),
            key: g.place.key.clone(),
        });
        push_body(items, g);
    }
}

struct Bucket {
    place: Place,
    own: Vec<Item>,
    worktrees: Vec<(String, Vec<Item>)>,
}

impl Bucket {
    fn empty(place: &Place) -> Self {
        Self {
            place: Place {
                branch: None,
                ..place.clone()
            },
            own: Vec::new(),
            worktrees: Vec::new(),
        }
    }

    fn count(&self) -> usize {
        self.own.len() + self.worktrees.iter().map(|(_, v)| v.len()).sum::<usize>()
    }
}

fn bucket(entries: Vec<(Place, Item)>) -> Vec<Bucket> {
    let mut out: Vec<Bucket> = Vec::new();
    for (place, item) in entries {
        let i = match out.iter().position(|b| b.place.key == place.key) {
            Some(i) => i,
            None => {
                out.push(Bucket::empty(&place));
                out.len() - 1
            }
        };
        let b = &mut out[i];
        match place.branch {
            None => b.own.push(item),
            Some(branch) => match b.worktrees.iter_mut().find(|(n, _)| *n == branch) {
                Some((_, v)) => v.push(item),
                None => b.worktrees.push((branch, vec![item])),
            },
        }
    }
    out
}

/// The project's own rows, then each worktree that holds ONE row as that row
/// carrying its branch, then the worktrees with several under a heading each.
/// Coupled rows go before the headings: after one, a row reads as that
/// worktree's.
fn push_body(items: &mut Vec<Item>, b: Bucket) {
    items.extend(b.own);
    let (single, multi): (Vec<_>, Vec<_>) =
        b.worktrees.into_iter().partition(|(_, v)| v.len() == 1);
    for (name, v) in single {
        items.extend(v.into_iter().map(|it| match it {
            Item::Conv {
                idx, flat, indent, ..
            } => Item::Conv {
                idx,
                flat,
                indent,
                branch: Some(name.clone()),
                tree: 0,
            },
            Item::Frozen { idx, indent, .. } => Item::Frozen {
                idx,
                indent,
                branch: Some(name.clone()),
                tree: 0,
            },
            other => other,
        }));
    }
    for (branch, v) in multi {
        items.push(Item::Worktree(branch));
        items.extend(v);
    }
}

/// Every registered project, project → worktree → conversation, one project
/// open at a time. Projects with something in them come first, the rest after;
/// each group is ordered by env (auth profile), then name. Archived ones hide unless shown — but never one
/// with conversations: you can't hide what's running.
fn projects_view(
    items: &mut Vec<Item>,
    st: &ListState,
    convs: &[Conv],
    frozen: &[FrozenItem],
    projects: &Projects,
    away: &HashSet<usize>,
) {
    // Counted per project, and a project with only those stays among the busy ones.
    let mut asleep: HashMap<&str, usize> = HashMap::new();
    for c in convs.iter().filter(|c| st.hides(c)) {
        *asleep.entry(&c.place.key).or_default() += 1;
    }
    let mut entries: Vec<(Place, Item)> = convs
        .iter()
        .enumerate()
        .filter(|(i, c)| !st.hides(c) && !away.contains(i))
        .map(|(i, c)| {
            (
                c.place.clone(),
                Item::Conv {
                    idx: i,
                    flat: false,
                    indent: 2,
                    branch: None,
                    tree: 0,
                },
            )
        })
        .collect();
    entries.extend(frozen.iter().enumerate().map(|(i, f)| {
        (
            place_of(&f.session_name, projects),
            Item::Frozen {
                idx: i,
                indent: 2,
                branch: None,
                tree: 0,
            },
        )
    }));
    let mut buckets = bucket(entries);
    for c in convs.iter().filter(|c| st.hides(c)) {
        if !buckets.iter().any(|b| b.place.key == c.place.key) {
            buckets.push(Bucket::empty(&c.place));
        }
    }
    // Env first (the project's auth profile), then name — the same key the
    // empty projects below use, so the whole list reads as one ordering.
    buckets.sort_by_cached_key(|b| project_order(projects, &b.place));
    let archived: HashSet<&str> = projects
        .list
        .iter()
        .filter(|p| p.archived)
        .map(|p| p.key.as_str())
        .collect();
    let seen: HashSet<String> = buckets.iter().map(|b| b.place.key.clone()).collect();
    let mut empties: Vec<&ProjectItem> = projects
        .list
        .iter()
        .filter(|p| !seen.contains(&p.key) && (st.show_archived || !p.archived))
        .collect();
    empties.sort_by_key(|p| (p.auth_profile.to_lowercase(), p.display_name.to_lowercase()));

    let total = buckets.len() + empties.len();
    let hidden = if st.show_archived {
        0
    } else {
        archived.iter().filter(|k| !seen.contains(**k)).count()
    };
    items.push(Item::Note(format!(
        "{total} project{}{}",
        if total == 1 { "" } else { "s" },
        if hidden > 0 {
            format!(" · {hidden} archived hidden")
        } else {
            String::new()
        }
    )));

    for b in buckets {
        let key = b.place.key.clone();
        let open = st.expanded.contains(&key);
        items.push(Item::ProjectHead {
            key: key.clone(),
            emoji: b.place.emoji.clone(),
            label: b.place.label.clone(),
            archived: archived.contains(key.as_str()),
            count: b.count(),
            asleep: asleep.get(key.as_str()).copied().unwrap_or(0),
            open,
        });
        if open {
            push_body(items, b);
            if let Some(n) = asleep.get(key.as_str()) {
                items.push(Item::AsleepHere(format!("{n} asleep")));
            }
        }
    }
    for p in empties {
        let open = st.expanded.contains(&p.key);
        items.push(Item::ProjectHead {
            key: p.key.clone(),
            emoji: p.emoji.clone(),
            label: p.display_name.clone(),
            archived: p.archived,
            count: 0,
            asleep: 0,
            open,
        });
        if open {
            items.push(Item::Note("    No conversations".into()));
        }
    }
}

/// `1.2M`, `340k` — four token classes summed, for a column of figures.
pub fn fmt_tokens(n: u64) -> String {
    match n {
        0 => "0".into(),
        n if n >= 1_000_000_000 => format!("{:.1}B", n as f64 / 1e9),
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{}k", (n as f64 / 1e3).round() as u64),
        n => n.to_string(),
    }
}

pub fn fmt_cost(v: f64) -> String {
    if v >= 100.0 {
        format!("${}", v.round() as u64)
    } else {
        format!("${v:.2}")
    }
}

/// Strip the vendor prefix so the column stays narrow.
pub fn short_model(m: &str) -> &str {
    m.strip_prefix("claude-").unwrap_or(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::web_types::WindowView;

    fn card(id: &str, stage: &str, kind: &str, project: Option<&str>, parent: &str) -> BoardCard {
        serde_json::from_value(serde_json::json!({
            "id": id, "short_id": id, "stage": stage, "kind": kind, "attention": 2,
            "status": "Working", "project_key": project, "parent": parent,
        }))
        .unwrap()
    }

    #[test]
    fn project_board_rolls_worktrees_up_and_orders_by_column() {
        let cards = vec![
            card("later", "later", "frozen", Some("a"), "a"),
            card("wt", "now", "live", Some("a"), "a/feature"),
            card("other", "now", "live", Some("b"), "b"),
            card("me", "now", "live", Some("a"), "a"),
        ];
        let got: Vec<(Stage, Vec<&str>)> = project_board(&cards, "me")
            .into_iter()
            .map(|(s, col)| (s, col.iter().map(|c| c.id.as_str()).collect()))
            .collect();
        assert_eq!(
            got,
            [
                (Stage::Now, vec!["wt", "me"]),
                (Stage::Later, vec!["later"])
            ]
        );
    }

    #[test]
    fn project_board_falls_back_to_the_parent_and_is_empty_off_the_board() {
        let cards = vec![
            card("me", "now", "live", None, "x/branch"),
            card("sib", "done", "closed", None, "x"),
        ];
        assert_eq!(project_board(&cards, "me").len(), 2);
        assert!(project_board(&cards, "nobody").is_empty());
    }

    #[test]
    fn a_parked_card_ignores_its_last_known_status() {
        let frozen = card("f", "later", "frozen", None, "x");
        assert_eq!(card_state(&frozen), ("frozen", None));
        for kind in ["live", "closed"] {
            let mut nap = card("n", "now", kind, None, "x");
            nap.asleep = Some(String::new());
            assert_eq!(card_state(&nap), ("asleep", None), "{kind}");
        }
        let live = card("l", "now", "live", None, "x");
        assert_eq!(card_state(&live), ("work", Some(SessionStatus::Working)));
    }

    fn win(
        idx: &str,
        name: &str,
        tier: u8,
        rank: Option<u32>,
        status: SessionStatus,
    ) -> WindowView {
        serde_json::from_value(serde_json::json!({
            "pane_id": format!("%{idx}"), "window_index": idx, "window_name": name,
            "status": status, "cpu": 0.0, "mem_kb": 0, "ports": [], "cwd": null,
            "last_activity": "2026-10-19T10:00:00+00:00", "pane": null,
            "attention": tier, "attention_rank": rank, "state_secs": 120,
        }))
        .unwrap()
    }

    fn session(name: &str, skipped: bool, windows: Vec<WindowView>) -> SessionView {
        let mut v: SessionView = serde_json::from_value(serde_json::json!({
            "name": name, "status": null, "cpu": 0.0, "mem_kb": 0, "ports": [],
            "processes": [], "cwd": null, "last_activity": null, "attached": false,
            "pane": null, "windows": [], "skipped": skipped,
        }))
        .unwrap();
        v.windows = windows;
        v
    }

    #[test]
    fn a_ring_marks_a_row_without_a_claude_and_a_dot_one_that_sleeps() {
        let idle = win("1", "idle", 2, None, SessionStatus::Waiting);
        let mut nap = win("2", "nap", 2, None, SessionStatus::Waiting);
        nap.status = None;
        nap.asleep = Some("2026-12-30T10:00:00Z".into());
        let s = [
            session("work", false, vec![idle, nap]),
            session("shell", false, vec![]),
        ];
        let rows = conv_rows(&s, &Projects::default(), now());
        let mut marks: Vec<_> = rows
            .iter()
            .map(|c| (c.title.as_str(), super::super::render::dot(c).trim()))
            .collect();
        marks.sort_unstable();
        assert_eq!(marks, [("idle", "●"), ("nap", "●"), ("shell", "○")]);
    }

    fn project(key: &str, name: &str, archived: bool) -> ProjectItem {
        ProjectItem {
            key: key.into(),
            emoji: "📁".into(),
            display_name: name.into(),
            session_name: format!("📁 {name}"),
            archived,
            auth_profile: String::new(),
        }
    }

    fn frozen(session: &str, note: &str) -> FrozenItem {
        FrozenItem {
            key: note.into(),
            session_name: session.into(),
            window_label: "w".into(),
            note: note.into(),
            relative: "4d ago".into(),
            cache: None,
            marks: None,
            host: None,
        }
    }

    fn marked(parent: Option<&str>) -> Option<crate::common::reports::ConvMarks> {
        Some(crate::common::reports::ConvMarks {
            reports_to: parent.map(str::to_string),
            ..Default::default()
        })
    }

    #[test]
    fn a_spawned_child_sits_under_its_parent_and_its_worktree_heading_goes() {
        let p = Projects::new(vec![]);
        let w = |name: &str| win("1", name, 2, Some(0), SessionStatus::Waiting);
        let mut convs = conv_rows(
            &[
                session("🐝 hive", false, vec![w("Main")]),
                session("📁 other", false, vec![w("Other")]),
                session("🐝 [hive] messages", false, vec![w("child")]),
            ],
            &p,
            now(),
        );
        for (c, id) in convs.iter_mut().zip(["parent-id", "x", "child-id"]) {
            c.session_id = Some(id.into());
        }
        convs[2].marks = marked(Some("parent-id"));
        let st = ListState {
            view: View::Live,
            skipped_open: false,
            frozen_open: false,
            show_archived: false,
            expanded: &HashSet::new(),
            hidden: &HashSet::new(),
            finished_open: no_ids(),
            finished_shown: no_ids(),
        };
        let mut fz = frozen("🐝 [hive] old", "Waiting: reply to m_1");
        fz.key = "frozen-child".into();
        fz.marks = marked(Some("parent-id"));
        let items = build_items(&st, &convs, &[fz], &p);
        let rows: Vec<(usize, u8)> = items
            .iter()
            .filter_map(|it| match it {
                Item::Conv { idx, tree, .. } => Some((*idx, *tree)),
                Item::Frozen { tree, .. } => Some((99, *tree)),
                _ => None,
            })
            .collect();
        let parent = rows.iter().position(|r| r.0 == 0).unwrap();
        // The live child and the frozen one, right under the parent, one level in.
        assert_eq!(&rows[parent + 1..parent + 3], &[(2, 1), (99, 1)]);
        // Out of the Frozen fold: there is nothing left in it.
        assert!(!items.iter().any(|it| matches!(
            it,
            Item::Section {
                sect: Sect::Frozen,
                ..
            }
        )));
        // No heading left with nothing under it.
        for (i, it) in items.iter().enumerate() {
            if matches!(it, Item::Group { .. }) {
                assert!(matches!(
                    items.get(i + 1),
                    Some(Item::Conv { .. }) | Some(Item::Frozen { .. })
                ));
            }
        }
    }

    fn waiting_manager(session: &str, id: &str) -> FrozenItem {
        let mut f = frozen(session, "Waiting: hive/a");
        f.key = id.into();
        f.marks = Some(crate::common::reports::ConvMarks {
            waiting: Some(crate::common::reports::WaitMode::Any),
            ..Default::default()
        });
        f
    }

    fn no_ids() -> &'static HashSet<String> {
        static NONE: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
        NONE.get_or_init(HashSet::new)
    }

    fn live_state() -> ListState<'static> {
        ListState {
            view: View::Live,
            skipped_open: false,
            frozen_open: true,
            show_archived: false,
            expanded: no_ids(),
            hidden: no_ids(),
            finished_open: no_ids(),
            finished_shown: no_ids(),
        }
    }

    #[test]
    fn a_waiting_manager_stays_in_its_group_with_its_children_under_it() {
        let p = Projects::new(vec![]);
        let w = |name: &str| win("1", name, 2, Some(0), SessionStatus::Waiting);
        let mut convs = conv_rows(
            &[
                session("📁 other", false, vec![w("Other")]),
                session("🐝 [hive] feat", false, vec![w("child")]),
            ],
            &p,
            now(),
        );
        convs[0].session_id = Some("x".into());
        convs[1].session_id = Some("child-id".into());
        convs[1].marks = marked(Some("mgr"));
        // The manager is the ONLY row of its project: the header is still drawn.
        let mut kid = frozen("🐝 [hive] old", "set aside");
        kid.key = "frozen-kid".into();
        kid.marks = marked(Some("mgr"));
        let fz = [
            waiting_manager("🐝 hive", "mgr"),
            kid,
            frozen("🐝 hive", "by hand"),
        ];
        let items = build_items(&live_state(), &convs, &fz, &p);
        let at = items
            .iter()
            .position(|it| matches!(it, Item::Frozen { idx: 0, .. }))
            .expect("the waiting manager is listed");
        assert!(
            matches!(&items[at - 1], Item::Group { label, .. } if label == "hive"),
            "{items:?}"
        );
        assert!(matches!(
            items[at],
            Item::Frozen {
                tree: 0,
                indent: 1,
                ..
            }
        ));
        // Its live child and its frozen one, right under it.
        assert!(matches!(
            items[at + 1],
            Item::Conv {
                idx: 1,
                tree: 1,
                ..
            }
        ));
        assert!(matches!(
            items[at + 2],
            Item::Frozen {
                idx: 1,
                tree: 1,
                ..
            }
        ));
        // The fold holds the hand-frozen one alone, and counts only it.
        let fold = items
            .iter()
            .position(|it| {
                matches!(
                    it,
                    Item::Section {
                        sect: Sect::Frozen,
                        n: 1,
                        ..
                    }
                )
            })
            .expect("a Frozen fold of one");
        assert!(fold > at);
        let folded: Vec<usize> = items[fold..]
            .iter()
            .filter_map(|it| match it {
                Item::Frozen { idx, .. } => Some(*idx),
                _ => None,
            })
            .collect();
        assert_eq!(folded, [2]);
        // Listed once.
        let n = items
            .iter()
            .filter(|it| matches!(it, Item::Frozen { idx: 0, .. }))
            .count();
        assert_eq!(n, 1);
    }

    #[test]
    fn a_waiting_row_joins_its_worktree_group_without_repeating_headings() {
        let p = Projects::new(vec![]);
        let w = |i: &str| win(i, "c", 2, Some(0), SessionStatus::Waiting);
        let convs = conv_rows(
            &[
                session("🐝 [hive] a", false, vec![w("1")]),
                session("🐝 [hive] b", false, vec![w("1"), w("2")]),
            ],
            &p,
            now(),
        );
        // Worktree a: one live + one waiting = a group of its own, listed once.
        let fz = [waiting_manager("🐝 [hive] a", "mgr")];
        let items = build_items(&live_state(), &convs, &fz, &p);
        let heads: Vec<&str> = items
            .iter()
            .filter_map(|it| match it {
                Item::Group { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(heads, ["[hive] a", "[hive] b"], "{items:?}");
        let a = items
            .iter()
            .position(|it| matches!(it, Item::Group { label, .. } if label == "[hive] a"))
            .unwrap();
        assert!(matches!(items[a + 1], Item::Conv { idx: 0, .. }));
        assert!(matches!(items[a + 2], Item::Frozen { idx: 0, .. }));
    }

    #[test]
    fn a_waiting_manager_alone_is_not_no_live_conversations_and_leaves_no_fold() {
        let p = Projects::new(vec![]);
        let fz = [waiting_manager("🐝 [hive] feat", "mgr")];
        let items = build_items(&live_state(), &[], &fz, &p);
        assert!(!items.iter().any(|it| matches!(it, Item::Note(_))));
        assert!(!items.iter().any(|it| matches!(it, Item::Section { .. })));
        // A one-conversation worktree: coupled under its project, named by its branch.
        assert!(matches!(&items[0], Item::Group { key, .. } if key == "hive"));
        assert!(matches!(&items[1], Item::Frozen { branch: Some(b), .. } if b == "feat"));
    }

    #[test]
    fn a_waiting_manager_is_not_in_attention_and_a_hand_frozen_one_stays_folded() {
        let p = Projects::new(vec![]);
        let fz = [waiting_manager("🐝 hive", "mgr")];
        let st = ListState {
            view: View::Attention,
            ..live_state()
        };
        let items = build_items(&st, &[], &fz, &p);
        // Attention ranks live rows only; the fold below it keeps the row reachable.
        let fold = items
            .iter()
            .position(|it| {
                matches!(
                    it,
                    Item::Section {
                        sect: Sect::Frozen,
                        n: 1,
                        ..
                    }
                )
            })
            .unwrap();
        assert!(!items[..fold]
            .iter()
            .any(|it| matches!(it, Item::Frozen { .. })));
        assert!(items[fold..]
            .iter()
            .any(|it| matches!(it, Item::Frozen { idx: 0, .. })));
        // Projects merges every frozen row: listed once, under its project.
        let open: HashSet<String> = ["🐝 hive".to_string()].into();
        let st = ListState {
            view: View::Projects,
            expanded: &open,
            ..live_state()
        };
        let items = build_items(&st, &[], &fz, &p);
        let n = items
            .iter()
            .filter(|it| matches!(it, Item::Frozen { idx: 0, .. }))
            .count();
        assert_eq!(n, 1, "{items:?}");
        // By hand (no armed wait): the Live list does not take it.
        let fz = [frozen("🐝 hive", "by hand")];
        let items = build_items(&live_state(), &[], &fz, &p);
        assert!(matches!(items[0], Item::Note(_)));
        let fold = items
            .iter()
            .position(|it| matches!(it, Item::Section { n: 1, .. }))
            .unwrap();
        assert!(items[fold..]
            .iter()
            .any(|it| matches!(it, Item::Frozen { idx: 0, .. })));
    }

    fn now() -> chrono::DateTime<chrono::Utc> {
        "2026-10-19T10:30:00Z".parse().unwrap()
    }

    fn titles(items: &[Item], convs: &[Conv]) -> Vec<String> {
        items
            .iter()
            .filter_map(|i| match i {
                Item::Conv { idx, .. } => Some(convs[*idx].title.clone()),
                _ => None,
            })
            .collect()
    }

    fn state<'a>(view: View, expanded: &'a HashSet<String>) -> ListState<'a> {
        ListState {
            view,
            skipped_open: true,
            frozen_open: true,
            show_archived: false,
            expanded,
            hidden: no_ids(),
            finished_open: no_ids(),
            finished_shown: no_ids(),
        }
    }

    #[test]
    fn attention_follows_the_server_rank_across_sessions() {
        let s = vec![
            session(
                "🐝 hive",
                false,
                vec![win("1", "a", 2, Some(2), SessionStatus::Waiting)],
            ),
            session(
                "📁 other",
                false,
                vec![
                    win("1", "b", 0, Some(0), SessionStatus::QuestionAsked),
                    win("2", "c", 3, Some(3), SessionStatus::Working),
                ],
            ),
            session(
                "🌳 x",
                false,
                vec![win("1", "d", 1, Some(1), SessionStatus::Waiting)],
            ),
        ];
        let convs = conv_rows(&s, &Projects::default(), now());
        let ex = HashSet::new();
        let items = build_items(
            &state(View::Attention, &ex),
            &convs,
            &[],
            &Projects::default(),
        );
        assert_eq!(titles(&items, &convs), ["b", "d", "a", "c"]);
        let tiers: Vec<u8> = items
            .iter()
            .filter_map(|i| match i {
                Item::Tier { tier, .. } => Some(*tier),
                _ => None,
            })
            .collect();
        assert_eq!(tiers, [0, 1, 2, 3]);
    }

    #[test]
    fn live_groups_by_session_in_server_order() {
        let s = vec![
            session(
                "🐝 hive",
                false,
                vec![
                    win("1", "a", 2, Some(1), SessionStatus::Waiting),
                    win("2", "b", 2, Some(2), SessionStatus::Waiting),
                ],
            ),
            session(
                "📁 other",
                false,
                vec![win("1", "c", 2, Some(0), SessionStatus::Waiting)],
            ),
        ];
        let convs = conv_rows(&s, &Projects::default(), now());
        let ex = HashSet::new();
        let items = build_items(&state(View::Live, &ex), &convs, &[], &Projects::default());
        assert_eq!(titles(&items, &convs), ["a", "b", "c"]);
        assert!(matches!(&items[0], Item::Group { label, .. } if label == "hive"));
    }

    #[test]
    fn live_couples_a_one_conversation_worktree_to_its_project() {
        let w = |i: &str, n: &str| win(i, n, 2, Some(0), SessionStatus::Waiting);
        let s = vec![
            session("🐝 [hive] solo", false, vec![w("1", "solo")]),
            session("🐝 [hive] pair", false, vec![w("1", "p1"), w("2", "p2")]),
            session("📁 hive", false, vec![w("1", "main")]),
            session("📊 [ava] only", false, vec![w("1", "only")]),
        ];
        let projects = Projects::new(vec![project("hive", "hive", false)]);
        let convs = conv_rows(&s, &projects, now());
        let ex = HashSet::new();
        let items = build_items(&state(View::Live, &ex), &convs, &[], &projects);
        let shape: Vec<String> = items
            .iter()
            .filter_map(|i| match i {
                Item::Group { label, .. } => Some(format!("[{label}]")),
                Item::Conv { idx, branch, .. } => Some(match branch {
                    Some(b) => format!("{} ⎇ {b}", convs[*idx].title),
                    None => convs[*idx].title.clone(),
                }),
                _ => None,
            })
            .collect();
        // The checkout's row, then the coupled worktree; the two-conversation
        // worktree keeps its session group; a project with nothing but one
        // worktree conversation still gets its header.
        assert_eq!(
            shape,
            [
                "[ava]",
                "only ⎇ only",
                "[hive]",
                "main",
                "solo ⎇ solo",
                "[[hive] pair]",
                "p1",
                "p2"
            ]
        );
    }

    #[test]
    fn a_second_conversation_gives_the_worktree_its_heading_back() {
        let w = |i: &str, n: &str| win(i, n, 2, Some(0), SessionStatus::Waiting);
        let ex: HashSet<String> = ["hive".to_string()].into();
        let build = |wins| {
            let convs = conv_rows(
                &[session("🐝 [hive] wt", false, wins)],
                &Projects::default(),
                now(),
            );
            build_items(
                &state(View::Projects, &ex),
                &convs,
                &[],
                &Projects::default(),
            )
        };
        let one = build(vec![w("1", "a")]);
        assert!(!one.contains(&Item::Worktree("wt".into())));
        assert!(one
            .iter()
            .any(|i| matches!(i, Item::Conv { branch: Some(b), .. } if b == "wt")));
        let two = build(vec![w("1", "a"), w("2", "b")]);
        assert!(two.contains(&Item::Worktree("wt".into())));
        assert!(two.iter().all(|i| !matches!(
            i,
            Item::Conv {
                branch: Some(_),
                tree: 0,
                ..
            }
        )));
    }

    // Skipped windows have no rank, so the attention view leaves them to the
    // Skipped section rather than dropping them.
    #[test]
    fn skipped_and_frozen_fold_below_and_nest_by_project_then_worktree() {
        let s = vec![
            session(
                "🐝 hive",
                false,
                vec![win("1", "live", 2, Some(0), SessionStatus::Waiting)],
            ),
            session(
                "📊 [ava] wt-a",
                true,
                vec![
                    win("1", "s1", 2, None, SessionStatus::Waiting),
                    win("2", "s1b", 2, None, SessionStatus::Waiting),
                ],
            ),
            session(
                "📊 [ava] wt-b",
                true,
                vec![win("1", "s2", 2, None, SessionStatus::Waiting)],
            ),
        ];
        let convs = conv_rows(&s, &Projects::default(), now());
        let fz = vec![frozen("📊 [ava] wt-a", "parked")];
        let ex = HashSet::new();
        let items = build_items(
            &state(View::Attention, &ex),
            &convs,
            &fz,
            &Projects::default(),
        );
        // The one-conversation worktree comes first, under the project itself.
        assert_eq!(titles(&items, &convs), ["live", "s2", "s1", "s1b"]);
        assert!(items.contains(&Item::Section {
            sect: Sect::Skipped,
            n: 2,
            open: true
        }));
        // Two conversations keep their worktree heading; one is a row carrying
        // its branch, in the Frozen fold too (counted per list).
        assert!(items.contains(&Item::Worktree("wt-a".into())));
        assert!(!items.contains(&Item::Worktree("wt-b".into())));
        assert!(items
            .iter()
            .any(|i| matches!(i, Item::Conv { branch: Some(b), .. } if b == "wt-b")));
        assert!(items
            .iter()
            .any(|i| matches!(i, Item::Frozen { branch: Some(b), .. } if b == "wt-a")));
        // One project group for both skipped worktrees.
        let groups = items
            .iter()
            .filter(|i| matches!(i, Item::Group { key, .. } if key == "ava"))
            .count();
        assert_eq!(groups, 2, "one under Skipped, one under Frozen");

        let closed = ListState {
            skipped_open: false,
            frozen_open: false,
            ..state(View::Attention, &ex)
        };
        let items = build_items(&closed, &convs, &fz, &Projects::default());
        assert_eq!(titles(&items, &convs), ["live"]);
        assert!(!items.iter().any(|i| matches!(i, Item::Frozen { .. })));
    }

    /// Conversations by session: (id, last-used rank, asleep and hideable, spawned by).
    type Row<'a> = (&'a str, u32, bool, Option<&'a str>);

    fn hive() -> Projects {
        Projects::new(vec![project("hive", "hive", false)])
    }

    fn rows(sessions: &[(&str, &[Row])]) -> Vec<Conv> {
        let views: Vec<SessionView> = sessions
            .iter()
            .map(|(name, rows)| {
                let windows = rows
                    .iter()
                    .enumerate()
                    .map(|(i, (id, rank, sleeps, parent))| {
                        let at = (i + 1).to_string();
                        let mut w = win(&at, id, 2, Some(*rank), SessionStatus::Waiting);
                        w.session_id = Some(id.to_string());
                        w.recent_rank = Some(*rank);
                        w.marks = parent.and_then(|p| marked(Some(p)));
                        if *sleeps {
                            w.status = None;
                            w.asleep = Some(String::new());
                            w.hideable = true;
                        }
                        w
                    })
                    .collect();
                session(name, false, windows)
            })
            .collect();
        conv_rows(&views, &hive(), now())
    }

    /// The list as text: one entry per item, blanks left out.
    fn drawn(items: &[Item], convs: &[Conv]) -> Vec<String> {
        items
            .iter()
            .filter_map(|it| {
                Some(match it {
                    Item::Conv {
                        idx, tree, branch, ..
                    } => format!(
                        "{}{}{}",
                        "↳".repeat(*tree as usize),
                        convs[*idx].title,
                        branch
                            .as_ref()
                            .map(|b| format!(" ⎇{b}"))
                            .unwrap_or_default()
                    ),
                    Item::Asleep(n) => format!("({n} asleep)"),
                    Item::AsleepHere(s) => format!("({s})"),
                    Item::Finished { n, open, of, .. } => {
                        let of = of.as_ref().map(|p| format!(" · {p}")).unwrap_or_default();
                        format!("{} {n} finished{of}", if *open { "▾" } else { "▸" })
                    }
                    Item::When(s) => format!("[{s}]"),
                    Item::Tier { tier, n } => format!("tier {tier} {n}"),
                    Item::Group { label, .. } => format!("# {label}"),
                    Item::ProjectHead {
                        label,
                        count,
                        asleep,
                        ..
                    } => format!("# {label} {count}+{asleep}"),
                    Item::Note(s) => s.clone(),
                    Item::Worktree(b) => format!("## {b}"),
                    _ => return None,
                })
            })
            .collect()
    }

    fn view(view: View, convs: &[Conv], on_screen: &str) -> Vec<String> {
        let hidden = to_hide(convs, |c| c.session_id.as_deref() == Some(on_screen));
        let open: HashSet<String> = convs.iter().map(|c| c.place.key.clone()).collect();
        let st = ListState {
            hidden: &hidden,
            ..state(view, &open)
        };
        drawn(&build_items(&st, convs, &[], &hive()), convs)
    }

    #[test]
    fn recent_follows_the_servers_order_under_its_headings() {
        let mut convs = rows(&[
            ("📁 hive", &[("c", 2, false, None), ("a", 0, false, None)]),
            ("🐝 [hive] wt", &[("b", 1, true, None)]),
            ("📁 other", &[("d", 3, false, None), ("s", 9, false, None)]),
        ]);
        convs[0].recent_heading = "YESTERDAY";
        convs[3].recent_heading = "OLDER";
        convs[4].skipped = true;
        convs[4].recent = None;
        let ex = HashSet::new();
        let st = ListState {
            skipped_open: false,
            ..state(View::Recent, &ex)
        };
        let items = build_items(&st, &convs, &[], &hive());
        // The sleeping one is in it. The skipped one stays in its fold.
        assert_eq!(
            drawn(&items, &convs),
            ["[TODAY]", "a", "b", "[YESTERDAY]", "c", "[OLDER]", "d"]
        );
        // Each row says where it lives, so it takes the two-line form.
        assert!(items
            .iter()
            .all(|it| !matches!(it, Item::Conv { flat: false, .. })));
    }

    #[test]
    fn recent_says_so_when_the_dashboard_is_older_than_the_sidebar() {
        let mut convs = rows(&[("📁 hive", &[("a", 0, false, None)])]);
        convs[0].recent = None;
        assert_eq!(
            view(View::Recent, &convs, ""),
            ["Restart hive web for this view"]
        );
        assert_eq!(view(View::Recent, &[], ""), ["No live conversations"]);
    }

    #[test]
    fn a_heading_is_the_dashboards_group_or_the_day_from_an_older_one() {
        let heading = |group, day| {
            let mut w = win("1", "a", 2, None, SessionStatus::Waiting);
            (w.recent_group, w.recent_day) = (group, day);
            recent_heading(&w)
        };
        let all: Vec<_> = (0..5).map(|g| heading(Some(g), 0)).collect();
        assert_eq!(all, RECENT_GROUPS);
        let days: Vec<_> = (0..4).map(|d| heading(None, d)).collect();
        assert_eq!(days, ["TODAY", "YESTERDAY", "LAST 7 DAYS", "OLDER"]);
        // From a newer one.
        assert_eq!((heading(Some(9), 0), heading(None, 9)), ("OLDER", "OLDER"));
        // What an older dashboard sends has no such field.
        let sent = serde_json::to_value(win("1", "a", 2, None, SessionStatus::Waiting)).unwrap();
        assert!(sent.get("recent_group").is_none());
    }

    #[test]
    fn one_that_works_reads_as_used_now_in_recent() {
        let s = [session(
            "s",
            false,
            vec![
                win("1", "busy", 3, Some(0), SessionStatus::Working),
                win("2", "asks", 0, Some(1), SessionStatus::QuestionAsked),
                // Active for its child, a wakeup or a wait: the time is still its own.
                WindowView {
                    recent_group: Some(0),
                    ..win("3", "waits", 2, Some(2), SessionStatus::Waiting)
                },
            ],
        )];
        let convs = conv_rows(&s, &hive(), now());
        assert_eq!((&*convs[0].used, &*convs[0].age), ("now", "2m"));
        assert_eq!((&*convs[1].used, &*convs[1].age), ("30m", "2m"));
        assert_eq!(&*convs[2].used, "30m");
        let [mut away] = s;
        away.host = Some("mini".into());
        away.unreachable = true;
        let convs = conv_rows(&[away], &Projects::default(), now());
        assert_eq!(convs[0].used, "30m", "that may be over");
    }

    #[test]
    fn hiding_leaves_a_count_in_every_view_and_no_project_without_a_trace() {
        let convs = rows(&[
            ("📁 hive", &[("a", 0, false, None), ("z1", 1, true, None)]),
            ("📊 Ava", &[("z2", 2, true, None)]),
            // Its branch is not the only conversation there, but the only one drawn.
            (
                "🐝 [hive] wt",
                &[("b", 3, false, None), ("z3", 4, true, None)],
            ),
        ]);
        assert_eq!(
            view(View::Live, &convs, ""),
            ["(3 asleep)", "# hive", "a", "b ⎇wt", "(All asleep: Ava 1)"]
        );
        assert_eq!(
            view(View::Attention, &convs, ""),
            ["(3 asleep)", "tier 2 2", "a", "b"]
        );
        assert_eq!(
            view(View::Recent, &convs, ""),
            ["(3 asleep)", "[TODAY]", "a", "b"]
        );
        let projects = view(View::Projects, &convs, "");
        assert_eq!(projects[..2], ["(3 asleep)", "2 projects"]);
        assert!(projects.contains(&"# Ava 0+1".to_string()), "{projects:?}");
        assert!(projects.contains(&"(1 asleep)".to_string()), "{projects:?}");
        assert!(!projects.iter().any(|r| r == "No conversations"));
    }

    #[test]
    fn what_is_on_the_screen_or_not_marked_hideable_stays() {
        let mut convs = rows(&[(
            "📁 hive",
            &[
                ("z1", 0, true, None),
                ("z2", 1, true, None),
                ("wants", 2, true, None),
            ],
        )]);
        // It sleeps, and the dashboard says that something is open.
        convs[2].hideable = false;
        assert_eq!(
            view(View::Recent, &convs, "z1"),
            ["(1 asleep)", "[TODAY]", "z1", "wants"]
        );
    }

    #[test]
    fn with_all_of_them_asleep_the_list_says_that_and_not_that_there_are_none() {
        let convs = rows(&[("📁 hive", &[("z", 0, true, None)])]);
        for v in [View::Live, View::Attention, View::Recent] {
            let got = view(v, &convs, "");
            assert_eq!(got[..2], ["(1 asleep)", "Nothing awake"], "{v:?}");
        }
    }

    #[test]
    fn a_child_whose_manager_is_hidden_stands_on_its_own_and_takes_its_own_along() {
        let tree = |mgr: bool, kid: bool| {
            rows(&[
                ("📁 hive", &[("mgr", 0, mgr, None), ("x", 1, false, None)]),
                ("🐝 [hive] kid", &[("kid", 2, kid, Some("mgr"))]),
                ("🐝 [hive] leaf", &[("leaf", 3, false, Some("kid"))]),
            ])
        };
        assert_eq!(
            view(View::Live, &tree(false, false), ""),
            ["# hive", "mgr", "↳kid", "↳↳leaf", "x"]
        );
        // Under its project, named by its branch, with its own child under it.
        assert_eq!(
            view(View::Live, &tree(true, false), ""),
            ["(1 asleep)", "# hive", "x", "kid ⎇kid", "↳leaf"]
        );
        // The other way round only the child goes, and its own stands on its own.
        assert_eq!(
            view(View::Live, &tree(false, true), ""),
            ["(1 asleep)", "# hive", "mgr", "x", "leaf ⎇leaf"]
        );
    }

    #[test]
    fn a_frozen_child_of_a_hidden_manager_is_back_in_the_frozen_fold() {
        let convs = rows(&[("📁 hive", &[("mgr", 0, true, None), ("x", 1, false, None)])]);
        let mut fz = frozen("🐝 [hive] old", "parked");
        fz.marks = marked(Some("mgr"));
        let folded = |hidden: &HashSet<String>| {
            let ex = HashSet::new();
            let st = ListState {
                hidden,
                ..state(View::Live, &ex)
            };
            let items = build_items(&st, &convs, &[fz.clone()], &hive());
            items.iter().any(|it| matches!(it, Item::Section { .. }))
        };
        assert!(!folded(no_ids()), "nested under its manager");
        assert!(folded(&to_hide(&convs, |_| false)));
    }

    /// [`rows`], of which those in `done` are finished children of the one they name, in the
    /// project `hive`.
    fn with_finished(from: &[(&str, &[Row])], done: &[&str]) -> Vec<Conv> {
        let mut convs = rows(from);
        for c in &mut convs {
            if done.contains(&&*c.title) {
                let m = c.marks.as_ref().and_then(|m| m.reports_to.clone()).unwrap();
                c.finished = Some(Finished {
                    manager: m,
                    project: Some("hive".into()),
                });
            }
        }
        convs
    }

    /// The list with the folds in `open` open and `on_screen` on the screen. Every project is open.
    fn folded(
        view: View,
        convs: &[Conv],
        open: &[&str],
        on_screen: &str,
        hide: bool,
    ) -> Vec<String> {
        let here = |c: &Conv| c.session_id.as_deref() == Some(on_screen);
        let hidden = if hide {
            to_hide(convs, here)
        } else {
            HashSet::new()
        };
        let projects: HashSet<String> = convs.iter().map(|c| c.place.key.clone()).collect();
        let st = ListState {
            hidden: &hidden,
            finished_open: &open.iter().map(|k| k.to_string()).collect(),
            finished_shown: &finished_on_screen(convs, here),
            ..state(view, &projects)
        };
        drawn(&build_items(&st, convs, &[], &hive()), convs)
    }

    /// A manager with a child that works, one that is finished in a worktree, and one that was
    /// asked in another project.
    fn family() -> Vec<Conv> {
        with_finished(
            &[
                ("📁 hive", &[("mgr", 0, false, None), ("x", 1, false, None)]),
                ("🐝 [hive] kid", &[("kid", 2, false, Some("mgr"))]),
                ("🐝 [hive] old", &[("old", 3, true, Some("mgr"))]),
                (
                    "📊 Ava",
                    &[("asked", 4, true, Some("mgr")), ("y", 5, false, None)],
                ),
            ],
            &["old", "asked"],
        )
    }

    #[test]
    fn finished_children_are_one_line_under_their_manager_in_every_view() {
        let c = family();
        let list = |v, open: &[&str]| folded(v, &c, open, "", false);
        let live = ["# Ava", "y", "# hive", "mgr", "↳kid", "▸ 2 finished", "x"];
        assert_eq!(list(View::Live, &[]), live);
        assert_eq!(
            list(View::Live, &["mgr"]),
            [
                "# Ava",
                "y",
                "# hive",
                "mgr",
                "↳kid",
                "▾ 2 finished",
                "↳old",
                "↳asked",
                "x"
            ]
        );
        // The tier counts what it lists.
        let attention = ["tier 2 4", "mgr", "▸ 2 finished", "x", "kid", "y"];
        assert_eq!(list(View::Attention, &[]), attention);
        let recent = [
            "[TODAY]",
            "mgr",
            "▾ 2 finished",
            "old",
            "asked",
            "x",
            "kid",
            "y",
        ];
        assert_eq!(list(View::Recent, &["mgr"]), recent);
        let projects = list(View::Projects, &[]);
        let at = projects.iter().position(|r| r == "mgr").unwrap();
        assert_eq!(projects[at + 1], "▸ 2 finished", "{projects:?}");
        assert!(projects.contains(&"# Ava 1+0".to_string()), "{projects:?}");
    }

    #[test]
    fn the_finished_one_on_the_screen_keeps_its_row_and_an_open_fold_keeps_its_rows() {
        let c = family();
        assert_eq!(
            folded(View::Live, &c, &[], "old", false),
            [
                "# Ava",
                "y",
                "# hive",
                "mgr",
                "↳kid",
                "↳old",
                "▸ 1 finished",
                "x"
            ]
        );
        // In an open fold nothing moves with the screen.
        for v in [View::Live, View::Attention, View::Recent, View::Projects] {
            let open = |on: &str| folded(v, &c, &["mgr"], on, false);
            assert_eq!(open("old"), open(""), "{v:?}");
        }
    }

    #[test]
    fn without_a_row_for_the_manager_the_line_ends_its_project_or_the_list() {
        let from = [
            ("📁 hive", &[("x", 0, false, None)][..]),
            ("🐝 [hive] old", &[("old", 1, true, Some("gone"))]),
            ("📊 Ava", &[("y", 2, false, None)]),
        ];
        let c = with_finished(&from, &["old"]);
        let list = |v, open: &[&str]| folded(v, &c, open, "", false);
        let live = ["# Ava", "y", "# hive", "x", "▸ 1 finished"];
        assert_eq!(list(View::Live, &[]), live);
        let live = ["# Ava", "y", "# hive", "x", "▾ 1 finished", "old ⎇old"];
        assert_eq!(list(View::Live, &["p:hive"]), live);
        // These name the project on each row, and so does the line.
        let recent = ["[TODAY]", "x", "y", "▸ 1 finished · hive"];
        assert_eq!(list(View::Recent, &[]), recent);
        // Nothing else of that project is listed.
        let c = with_finished(&from[1..], &["old"]);
        let live = ["# Ava", "y", "▸ 1 finished · hive"];
        assert_eq!(folded(View::Live, &c, &[], "", false), live);
        let projects = folded(View::Projects, &c, &[], "", false);
        let n = projects.len();
        assert_eq!(
            projects[n - 2..],
            ["# hive 0+0", "▸ 1 finished"],
            "{projects:?}"
        );
        let c = with_finished(&from[1..2], &["old"]);
        let live = ["Nothing awake", "▸ 1 finished · hive"];
        assert_eq!(folded(View::Live, &c, &[], "", false), live);
    }

    #[test]
    fn a_finished_child_of_a_finished_child_is_counted_where_it_can_be_seen() {
        let c = with_finished(
            &[
                ("📁 hive", &[("mgr", 0, false, None)]),
                ("🐝 [hive] kid", &[("kid", 1, true, Some("mgr"))]),
                ("🐝 [hive] leaf", &[("leaf", 2, true, Some("kid"))]),
            ],
            &["kid", "leaf"],
        );
        let list = |open: &[&str]| folded(View::Live, &c, open, "", false);
        assert_eq!(list(&[]), ["# hive", "mgr", "▸ 2 finished"]);
        // Open further down alone, it can't be seen.
        assert_eq!(list(&["kid"]), list(&[]));
        assert_eq!(
            list(&["mgr"]),
            ["# hive", "mgr", "▾ 1 finished", "↳kid", "▸ 1 finished"]
        );
        let all = [
            "# hive",
            "mgr",
            "▾ 1 finished",
            "↳kid",
            "▾ 1 finished",
            "↳↳leaf",
        ];
        assert_eq!(list(&["mgr", "kid"]), all);
        // Two that name each other, in data edited by hand, are still listed.
        let c = with_finished(
            &[(
                "📁 hive",
                &[("a", 0, true, Some("b")), ("b", 1, true, Some("a"))],
            )],
            &["a", "b"],
        );
        assert_eq!(
            folded(View::Live, &c, &[], "", false),
            ["Nothing awake", "▸ 2 finished · hive"]
        );
    }

    #[test]
    fn the_line_of_a_manager_stands_below_all_of_its_children_and_their_lines() {
        // Listed in an order in which the inner fold comes first.
        let c = with_finished(
            &[
                ("📁 hive", &[("mgr", 0, false, None)]),
                ("🐝 [hive] a", &[("a", 1, true, Some("kid"))]),
                ("🐝 [hive] b", &[("b", 2, true, Some("mgr"))]),
                ("🐝 [hive] kid", &[("kid", 3, false, Some("mgr"))]),
                ("🐝 [hive] other", &[("other", 4, false, Some("mgr"))]),
            ],
            &["a", "b"],
        );
        assert_eq!(
            folded(View::Live, &c, &[], "", false),
            [
                "# hive",
                "mgr",
                "↳kid",
                "▸ 1 finished",
                "↳other",
                "▸ 1 finished"
            ]
        );
    }

    #[test]
    fn hide_sleeping_leaves_the_finished_ones_to_their_folds() {
        let mut c = family();
        c[1].asleep = true;
        c[1].hideable = true;
        let list = |open: &[&str]| folded(View::Live, &c, open, "", true);
        let closed = [
            "(1 asleep)",
            "# Ava",
            "y",
            "# hive",
            "mgr",
            "↳kid",
            "▸ 2 finished",
        ];
        assert_eq!(list(&[]), closed);
        // Opened, they are there: a click that shows nothing would be a riddle.
        assert!(list(&["mgr"]).contains(&"↳old".to_string()));
    }

    #[test]
    fn a_skipped_one_and_any_from_an_older_dashboard_is_not_folded() {
        let mut c = family();
        c.iter_mut().for_each(|c| c.finished = None);
        let plain = folded(View::Live, &c, &[], "", false);
        assert!(!plain.iter().any(|r| r.contains("finished")), "{plain:?}");
        let mut c = family();
        let old = c.iter_mut().find(|c| c.title == "old").unwrap();
        old.skipped = true;
        let list = folded(View::Live, &c, &[], "", false);
        assert!(list.contains(&"▸ 1 finished".to_string()), "{list:?}");
    }

    #[test]
    fn a_worktree_whose_claude_ended_folds_by_its_session() {
        let mut ended = session("🐝 [hive] old", false, vec![]);
        ended.finished = Some(Finished {
            manager: "mgr".into(),
            project: Some("hive".into()),
        });
        let mut all = vec![session(
            "📁 hive",
            false,
            vec![win("1", "mgr", 2, Some(0), SessionStatus::Waiting)],
        )];
        all[0].windows[0].session_id = Some("mgr".into());
        all.push(ended);
        let c = conv_rows(&all, &hive(), now());
        let list = |open: &[&str]| folded(View::Live, &c, open, "", false);
        assert_eq!(list(&[]), ["# hive", "mgr", "▸ 1 finished"]);
        assert_eq!(
            list(&["mgr"]),
            ["# hive", "mgr", "▾ 1 finished", "↳[hive] old"]
        );
    }

    #[test]
    fn projects_view_puts_busy_projects_first_and_hides_idle_archived() {
        let projects = Projects::new(vec![
            project("zed", "Zed", false),
            project("alpha", "Alpha", false),
            project("old", "Old", true),
            project("busy-old", "BusyOld", true),
        ]);
        let s = vec![session(
            "📁 BusyOld",
            false,
            vec![win("1", "a", 2, Some(0), SessionStatus::Waiting)],
        )];
        let convs = conv_rows(&s, &projects, now());
        let mut ex = HashSet::new();
        let heads = |items: &[Item]| -> Vec<String> {
            items
                .iter()
                .filter_map(|i| match i {
                    Item::ProjectHead { key, .. } => Some(key.clone()),
                    _ => None,
                })
                .collect()
        };
        let items = build_items(&state(View::Projects, &ex), &convs, &[], &projects);
        assert_eq!(heads(&items), ["busy-old", "alpha", "zed"]);
        assert_eq!(
            items[0],
            Item::Note("3 projects · 1 archived hidden".into())
        );
        assert!(titles(&items, &convs).is_empty(), "collapsed until opened");

        ex.insert("busy-old".to_string());
        let shown = ListState {
            show_archived: true,
            ..state(View::Projects, &ex)
        };
        let items = build_items(&shown, &convs, &[], &projects);
        assert_eq!(heads(&items), ["busy-old", "alpha", "old", "zed"]);
        assert_eq!(titles(&items, &convs), ["a"]);
    }

    #[test]
    fn age_is_held_time_for_working_and_blocked_else_last_activity() {
        let s = vec![session(
            "s",
            false,
            vec![
                win("1", "busy", 3, Some(0), SessionStatus::Working),
                win("2", "idle", 2, Some(1), SessionStatus::Waiting),
            ],
        )];
        let convs = conv_rows(&s, &Projects::default(), now());
        assert_eq!(convs[0].age, "2m");
        assert_eq!(convs[1].age, "30m");
    }

    #[test]
    fn windowless_session_is_one_row_targeting_the_session() {
        let convs = conv_rows(
            &[session("📁 bare", false, vec![])],
            &Projects::default(),
            now(),
        );
        assert_eq!(convs.len(), 1);
        assert_eq!(convs[0].window_index, None);
        assert_eq!(convs[0].title, "bare");
    }

    #[test]
    fn numeric_window_names_get_a_readable_title() {
        let convs = conv_rows(
            &[session(
                "s",
                false,
                vec![win("3", "2.1.45", 2, Some(0), SessionStatus::Waiting)],
            )],
            &Projects::default(),
            now(),
        );
        assert_eq!(convs[0].title, "Window 3");
    }

    #[test]
    fn place_resolves_worktrees_projects_and_strangers() {
        let projects = Projects::new(vec![project("ava", "Avateen", false)]);
        let p = place_of("📊 [ava] live-avatar", &projects);
        assert_eq!(
            (p.key.as_str(), p.label.as_str(), p.branch.as_deref()),
            ("ava", "Avateen", Some("live-avatar"))
        );
        assert_eq!(
            place_of("📊 [ava]", &projects).branch.as_deref(),
            Some("(worktree)")
        );
        assert_eq!(place_of("📁 Avateen", &projects).key, "ava");
        let stranger = place_of("🐝 hive", &projects);
        assert_eq!(
            (stranger.label.as_str(), stranger.emoji.as_str()),
            ("hive", "🐝")
        );
        assert_eq!(p.line(), "📁 Avateen · live-avatar");
    }

    #[test]
    fn item_keys_survive_a_rebuild() {
        let convs = conv_rows(
            &[session(
                "s",
                false,
                vec![win("2", "a", 2, Some(0), SessionStatus::Waiting)],
            )],
            &Projects::default(),
            now(),
        );
        let item = Item::Conv {
            idx: 0,
            flat: false,
            indent: 0,
            branch: None,
            tree: 0,
        };
        assert_eq!(item.key(&convs, &[]).as_deref(), Some("c:s:2"));
        assert!(Item::Blank.key(&convs, &[]).is_none());
        assert!(!Item::Note(String::new()).selectable());
    }

    #[test]
    fn formatting_matches_the_web_pane() {
        assert_eq!(fmt_tokens(0), "0");
        assert_eq!(fmt_tokens(999), "999");
        assert_eq!(fmt_tokens(340_400), "340k");
        assert_eq!(fmt_tokens(1_260_000), "1.3M");
        assert_eq!(fmt_cost(3.456), "$3.46");
        assert_eq!(fmt_cost(1234.4), "$1234");
        assert_eq!(short_model("claude-opus-5"), "opus-5");
        assert_eq!(
            state_word(&Some(SessionStatus::NeedsInput { reason: None })),
            "needs"
        );
        assert_eq!(dur(3600), "1h");
    }

    #[test]
    fn a_remote_session_takes_its_projects_icon_but_is_a_group_of_its_own() {
        let projects = Projects::new(vec![project("ava", "Avateen", false)]);
        let mut w = win("1", "2.1.322", 2, None, SessionStatus::Waiting);
        w.title = Some("Argus build".into());
        let mut remote = session("📁 Avateen @mini", false, vec![w]);
        remote.host = Some("mini".into());
        let local = session(
            "📁 Avateen",
            false,
            vec![win("1", "w", 2, None, SessionStatus::Waiting)],
        );
        let rows = conv_rows(&[local, remote.clone()], &projects, now());
        assert_eq!(rows[0].place.key, "ava");
        assert_eq!(rows[0].host, None);
        assert_eq!(
            rows[1].place.key, "ava @mini",
            "never merged into the local project"
        );
        assert_eq!(rows[1].place.label, "Avateen @mini");
        assert_eq!(rows[1].place.emoji, "📁", "found by the bare name");
        assert_eq!(rows[1].host.as_deref(), Some("mini"));
        // A stock tmux names the window after the process: show the conversation's title.
        assert_eq!(rows[1].title, "Argus build");

        remote.unreachable = true;
        let rows = conv_rows(&[remote], &projects, now());
        assert_eq!(rows[0].place.label, "Avateen @mini ✗");
    }
}
