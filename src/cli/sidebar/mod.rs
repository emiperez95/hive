//! `hive sidebar` — the sidebar as a terminal UI, for a Ghostty split.
//!
//! It sits in its own Ghostty split beside the one running `tmux attach`, so it
//! is outside tmux and stays put while the client moves between sessions.
//!
//! It draws, and decides nothing: rows, tiers, ranks, held-for ages, pings,
//! spend, todos and dispatch all come from the dashboard's JSON API ([`api`]),
//! computed by the web data thread's one gather. That keeps the attention order
//! identical to `Ctrl+g`, and N sidebars (one per tab) as cheap as N HTTP polls.
//!
//! Layout, top to bottom: header (counts + view / sleeping / archived / mute toggles), the
//! list (Live · Attention · Recent · Projects, with Skipped and Frozen folded below), then
//! four panes — Details (board column, spend, git), Project (every conversation in
//! this one's project, by column), Notes, Todos — each collapsible and resizable
//! by dragging its header.

mod api;
mod editor;
mod model;
#[cfg(test)]
mod parity;
mod render;
mod step;
mod theme;

use anyhow::{Context, Result};
use std::collections::HashSet;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use serde::{Deserialize, Serialize};

use crate::cli::mode_picker::{ModePicker, Picked};
use crate::common::config::HiveConfig;
use crate::common::modes::Mode;
use crate::common::terminal::{self, SIDEBAR_TITLE};
use crate::common::tmux;
use crate::serve::web_types::{BoardCard, SessionView};
use api::{Api, Focus, FrozenItem, Msg, Stats, Todos};
use editor::Editor;
use model::{Conv, Item, ListState, Projects, Sect, View};

pub use step::{step, Here, Lists, Stop};

/// Width the sidebar settles at when it opens as a split, in columns — about
/// 280px at a typical cell width.
const SIDEBAR_COLS: u16 = 40;

/// A click this soon after the pointer was over a spot counts as a click there
/// — see [`App::on_focus_gained`].
const CLICK_THROUGH: Duration = Duration::from_millis(1500);

/// How long after the mode selector opens a click on it is still part of opening it.
const DOUBLE_CLICK: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Pane {
    Details,
    Project,
    Notes,
    Todos,
}

/// Where keystrokes go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyFocus {
    List,
    Notes,
    Todos,
}

/// Remembered across launches (`~/.hive/cache/sidebar.json`) — the web page
/// keeps the same things in localStorage, for the same reason: a view that
/// resets on every restart reads as the feature not working.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    view: View,
    /// `view` is [`View::Recent`]. In the file only, see [`Prefs::to_json`].
    recent_view: bool,
    hide_asleep: bool,
    skipped_open: bool,
    frozen_open: bool,
    show_archived: bool,
    /// The projects open in the Projects view.
    expanded: HashSet<String>,
    /// The folds of finished children that are open (`model::Item::Finished`).
    finished_open: HashSet<String>,
    details_collapsed: bool,
    project_collapsed: bool,
    notes_collapsed: bool,
    todos_collapsed: bool,
    done_open: bool,
    /// Body height per pane, in rows; set by dragging a pane header.
    details_h: u16,
    project_h: u16,
    notes_h: u16,
    todos_h: u16,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            view: View::Live,
            recent_view: false,
            hide_asleep: false,
            skipped_open: false,
            frozen_open: false,
            show_archived: false,
            expanded: HashSet::new(),
            finished_open: HashSet::new(),
            details_collapsed: false,
            project_collapsed: false,
            notes_collapsed: false,
            todos_collapsed: false,
            done_open: false,
            details_h: 9,
            project_h: 6,
            notes_h: 5,
            todos_h: 7,
        }
    }
}

impl Prefs {
    fn path() -> Option<std::path::PathBuf> {
        crate::common::persistence::cache_dir().map(|d| d.join("sidebar.json"))
    }

    fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| Self::from_json(&s).ok())
            .unwrap_or_default()
    }

    /// What the sidebar shows, for the keys that follow it. `None` when no sidebar was ever
    /// used or the file can't be read, and in the Projects view also when an older build wrote
    /// it, which doesn't say which projects are open.
    pub fn saved() -> Option<Self> {
        Self::as_saved(&std::fs::read_to_string(Self::path()?).ok()?)
    }

    fn as_saved(s: &str) -> Option<Self> {
        let p = Self::from_json(s).ok()?;
        let whole = p.view != View::Projects
            || serde_json::from_str::<serde_json::Value>(s)
                .is_ok_and(|v| v.get("expanded").is_some());
        whole.then_some(p)
    }

    /// The list that these preferences draw, without the conversations in `hidden`. `shown`: the
    /// finished ones that are on the person's screen.
    fn list<'a>(
        &'a self,
        hidden: &'a HashSet<String>,
        shown: &'a HashSet<String>,
    ) -> ListState<'a> {
        ListState {
            view: self.view,
            skipped_open: self.skipped_open,
            frozen_open: self.frozen_open,
            show_archived: self.show_archived,
            expanded: &self.expanded,
            hidden,
            finished_open: &self.finished_open,
            finished_shown: shown,
        }
    }

    /// What "hide sleeping" leaves out of it.
    fn hidden(&self, convs: &[Conv], on_screen: impl Fn(&Conv) -> bool) -> HashSet<String> {
        if self.hide_asleep {
            model::to_hide(convs, on_screen)
        } else {
            HashSet::new()
        }
    }

    fn from_json(s: &str) -> serde_json::Result<Self> {
        let mut p: Self = serde_json::from_str(s)?;
        if p.recent_view {
            p.view = View::Recent;
        }
        Ok(p)
    }

    /// The Recent view is written beside `view`, which then says `live`. A build from before it
    /// refuses the whole file for a view it can't name, and saves its defaults over the rest.
    /// (Such a build drops the fields it doesn't know when it saves: only those are lost.)
    fn to_json(&self) -> serde_json::Result<String> {
        let mut out = self.clone();
        out.recent_view = self.view == View::Recent;
        if out.recent_view {
            out.view = View::Live;
        }
        serde_json::to_string_pretty(&out)
    }

    fn save(&self) {
        // The person's own file: a unit test runs with their $HOME.
        if cfg!(test) {
            return;
        }
        if let (Some(p), Ok(s)) = (Self::path(), self.to_json()) {
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(tmp, p);
            }
        }
    }

    fn collapsed(&self, p: Pane) -> bool {
        match p {
            Pane::Details => self.details_collapsed,
            Pane::Project => self.project_collapsed,
            Pane::Notes => self.notes_collapsed,
            Pane::Todos => self.todos_collapsed,
        }
    }

    fn toggle(&mut self, p: Pane) {
        match p {
            Pane::Details => self.details_collapsed ^= true,
            Pane::Project => self.project_collapsed ^= true,
            Pane::Notes => self.notes_collapsed ^= true,
            Pane::Todos => self.todos_collapsed ^= true,
        }
    }

    fn height(&self, p: Pane) -> u16 {
        match p {
            Pane::Details => self.details_h,
            Pane::Project => self.project_h,
            Pane::Notes => self.notes_h,
            Pane::Todos => self.todos_h,
        }
    }

    fn set_height(&mut self, p: Pane, h: u16) {
        match p {
            Pane::Details => self.details_h = h,
            Pane::Project => self.project_h = h,
            Pane::Notes => self.notes_h = h,
            Pane::Todos => self.todos_h = h,
        }
    }
}

/// A clickable thing on screen, recorded per row by the last draw.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Hit {
    Ctl(Ctl),
    Item(usize),
    Mute(String),
    PaneHead(Pane),
    /// Visual (row, col) inside the notes text.
    Notes(usize, usize),
    TodoAdd,
    Todo(usize, TodoBtn),
    DoneToggle,
    Done(usize),
    Dlg(DlgHit),
    /// The Details pane's mode line: open the selector on this conversation.
    Mode(String),
    /// The n-th option of the mode selector.
    ModeOption(usize),
    /// The rest of the selector's box: not a choice, and not outside either.
    ModeBox,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Ctl {
    Archived,
    Attention,
    Projects,
    Recent,
    HideAsleep,
    Mute,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TodoBtn {
    Check,
    Text,
    Delete,
    Go,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum DlgHit {
    Close,
    Send,
    New,
    Worktree,
    Branch,
    Create,
    Go,
    Inside,
}

/// The "start todo" dialog (`serve/dispatch.rs` has the rules; this mirrors
/// them so a disabled option can say why).
struct Dialog {
    session: String,
    text: String,
    /// The conversation "send" would type into: (pane id, title, blocked).
    conv: Option<(String, String, bool)>,
    /// `None` while checking; `Some(None)` = not a registered project.
    project: Option<Option<String>>,
    wt_open: bool,
    branch: Editor,
    suggesting: bool,
    source: Option<String>,
    job: Option<u64>,
    job_polled: Instant,
    msg: Option<(String, bool)>,
    /// A finished worktree's session, offered as "Go".
    landed: Option<String>,
}

/// The mode selector, with how it was opened.
struct OpenPicker {
    picker: ModePicker,
    /// Opened by a click, which is navigation: the keyboard goes back to the work
    /// split when it closes.
    by_click: bool,
    at: Instant,
}

struct Drag {
    pane: Pane,
    y0: u16,
    h0: u16,
    moved: bool,
}

pub(crate) struct App {
    api: Api,
    prefs: Prefs,
    sessions: Vec<SessionView>,
    /// The sleeping conversations left out of the list, by id (`refresh_hidden`).
    hidden: HashSet<String>,
    /// The finished children that are on the screen, and so not folded away, worked out with it.
    finished_shown: HashSet<String>,
    /// Rows that arrived while the pointer hovered a list whose rows can move.
    pending: Option<Vec<SessionView>>,
    convs: Vec<Conv>,
    frozen: Vec<FrozenItem>,
    projects: Projects,
    focus: Focus,
    error: Option<String>,
    flash: Option<(String, Instant)>,
    /// Ids clicked since the last poll: clears a ping instantly instead of when
    /// the server next sees the client land.
    seen: HashSet<String>,

    sel_key: Option<String>,
    follow_sel: bool,
    list_scroll: usize,
    /// Last pointer position and when — click-through and hover.
    hover: Option<(u16, u16, Instant)>,
    key_focus: KeyFocus,

    stats: Option<Stats>,
    stats_id: Option<String>,
    stats_at: Option<Instant>,
    stats_inflight: bool,
    details_scroll: usize,

    /// `/api/board`: the Details column line and the Project pane.
    board: Option<Vec<BoardCard>>,
    board_at: Option<Instant>,
    project_scroll: usize,

    notes: Editor,
    notes_id: Option<String>,
    notes_loading: bool,
    notes_dirty: bool,
    notes_edited: Instant,
    notes_state: String,
    notes_scroll: usize,

    todos: Option<Todos>,
    todos_session: Option<String>,
    todos_at: Option<Instant>,
    todo_input: Editor,
    /// 0 = add line, then items, then the Done toggle, then done items.
    todo_sel: usize,
    todos_scroll: usize,

    dialog: Option<Dialog>,
    mode_picker: Option<OpenPicker>,
    drag: Option<Drag>,
    theme: theme::Theme,
    /// The OS appearance the theme was read under; `None` = don't watch it
    /// (tests, which have no terminal to ask).
    os_dark: Option<bool>,
    os_dark_at: Option<Instant>,
    /// Re-reads left while the theme disagrees with the OS after a flip.
    theme_retries: u8,
    /// Drop ratatui's buffer before the next draw: something wrote to the
    /// terminal outside it (OSC theme queries) or the terminal may have lost
    /// cells (focus), and its diff would otherwise never repaint them.
    repaint: bool,

    frozen_at: Option<Instant>,
    projects_at: Option<Instant>,

    /// Filled by the draw: clickable spans per screen row.
    hits: Vec<Vec<(u16, u16, Hit)>>,
    /// Filled by the draw: list area rows, notes text width, max pane height.
    list_rows: usize,
    notes_width: usize,
    pane_max: u16,
    quit: bool,
    /// The executable this process started from, by its write time, and whether a newer
    /// one has since replaced it (see `run_sidebar`).
    binary: Option<std::time::SystemTime>,
    binary_checked: Instant,
    upgraded: bool,
}

/// Open the sidebar as a split of the current Ghostty tab (if it has none).
/// Returns false when there is no Ghostty to split.
pub fn open_split() -> bool {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "hive".to_string());
    // A new split starts with Ghostty's launchd PATH, which has no tmux.
    let path = std::env::var("PATH").unwrap_or_default();
    let debug = if crate::common::debug::is_debug_enabled() {
        " --debug"
    } else {
        ""
    };
    let command = format!(
        "env PATH={} {}{debug} sidebar --fit",
        tmux::sh_quote(&path),
        tmux::sh_quote(&exe)
    );
    match terminal::open_sidebar_split(&command) {
        terminal::SidebarSplit::Opened | terminal::SidebarSplit::AlreadyOpen => true,
        terminal::SidebarSplit::Unavailable => false,
    }
}

/// `hive start --sidebar`. As Ghostty's `initial-command` this runs while its
/// first window is still coming up, before AppleScript can see it as the front
/// window — so retry briefly, and only when Ghostty is actually the terminal.
pub fn open_split_on_start() {
    if terminal::detect() != Some(terminal::Terminal::Ghostty) {
        return;
    }
    for _ in 0..10 {
        if open_split() {
            return;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// `hive sidebar [--split] [--fit]`.
pub fn run_sidebar(split: bool, fit: bool) -> Result<()> {
    if split {
        if !open_split() {
            anyhow::bail!(
                "hive sidebar --split: needs Ghostty (detected: {:?})",
                terminal::detect()
            );
        }
        return Ok(());
    }

    crate::serve::web::ensure_web_autostart();
    let port = HiveConfig::load().web.port;
    let (tx, rx) = mpsc::channel();
    let api = Api::new(port, tx);
    api.start_loops();

    let mut term = ratatui::try_init().context("hive sidebar: needs a terminal")?;
    let os_dark = theme::os_dark();
    let palette = theme::detect();
    crossterm::execute!(
        std::io::stdout(),
        crossterm::terminal::SetTitle(SIDEBAR_TITLE),
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableFocusChange,
        crossterm::event::EnableBracketedPaste
    )?;
    if fit {
        fit_width();
    }
    let mut app = App::new(api);
    // `Ctrl+n` / `Ctrl+p` read there what is on this screen, also before anything is changed.
    app.prefs.save();
    // A first read that came back as the wrong mode (no answer in time reads
    // as dark) gets the same retries as a flip.
    if palette.dark != os_dark {
        app.theme_retries = 20;
    }
    app.theme = palette;
    app.os_dark = Some(os_dark);
    let result = app.run(&mut term, &rx);
    app.flush_notes();
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableFocusChange,
        crossterm::event::DisableMouseCapture
    );
    ratatui::restore();
    // The binary was replaced while this one was running (an install or an update): become
    // the new one, in the same split. Otherwise an open sidebar keeps running old code for
    // days — it opened remote conversations the way a build two versions back did.
    if app.upgraded {
        use std::os::unix::process::CommandExt;
        if let Ok(exe) = std::env::current_exe() {
            let err = std::process::Command::new(exe).arg("sidebar").exec();
            return Err(anyhow::anyhow!(
                "could not restart the updated sidebar: {err}"
            ));
        }
    }
    result
}

/// When this process's own executable was last written, if it can be told.
fn binary_mtime() -> Option<std::time::SystemTime> {
    std::fs::metadata(std::env::current_exe().ok()?)
        .ok()?
        .modified()
        .ok()
}

/// Whether the executable on disk is a newer one than `started_with`, and has been still
/// for a few seconds (an install writes it in place: a file caught half-written must not
/// be run).
fn binary_replaced(
    started_with: Option<std::time::SystemTime>,
    now_on_disk: Option<std::time::SystemTime>,
    now: std::time::SystemTime,
) -> bool {
    match (started_with, now_on_disk) {
        (Some(a), Some(b)) if b > a => now
            .duration_since(b)
            .is_ok_and(|still| still >= Duration::from_secs(3)),
        _ => false,
    }
}

/// Settle a freshly opened split at [`SIDEBAR_COLS`].
///
/// Ghostty resizes in screen POINTS while the pty reports PIXELS, and the ratio
/// is the display's scale factor — 2 on a retina panel, 1 on many external
/// monitors. Rather than ask which screen the window is on, resize once on a
/// retina guess, measure what that actually moved, and correct with the
/// observed columns-per-point. Measured: the naive pixel count overshot a
/// 49-column split to 31.
fn fit_width() {
    // Give Ghostty a beat to apply the title, which is how the split is found.
    std::thread::sleep(Duration::from_millis(150));
    let cols = || {
        crossterm::terminal::window_size()
            .ok()
            .map(|ws| (i32::from(ws.columns), i32::from(ws.width)))
    };
    let Some((c0, px)) = cols() else { return };
    let target = i32::from(SIDEBAR_COLS);
    if c0 <= target || px == 0 {
        return;
    }
    let guess = (c0 - target) * (px / c0) / 2;
    crate::common::debug::debug_log(&format!(
        "sidebar fit: {c0} cols, {px}px wide, first resize {guess}pt"
    ));
    if guess == 0 || !terminal::resize_sidebar_split(guess) {
        return;
    }
    std::thread::sleep(Duration::from_millis(150));
    let Some((c1, _)) = cols() else { return };
    let moved = c0 - c1;
    crate::common::debug::debug_log(&format!("sidebar fit: now {c1} cols (moved {moved})"));
    if moved > 0 && c1 != target {
        terminal::resize_sidebar_split((c1 - target) * guess / moved);
    }
}

impl App {
    fn new(api: Api) -> Self {
        Self {
            api,
            prefs: Prefs::load(),
            sessions: Vec::new(),
            hidden: HashSet::new(),
            finished_shown: HashSet::new(),
            pending: None,
            convs: Vec::new(),
            frozen: Vec::new(),
            projects: Projects::default(),
            focus: Focus::default(),
            error: None,
            flash: None,
            seen: HashSet::new(),
            sel_key: None,
            follow_sel: false,
            list_scroll: 0,
            hover: None,
            key_focus: KeyFocus::List,
            stats: None,
            stats_id: None,
            stats_at: None,
            stats_inflight: false,
            details_scroll: 0,
            board: None,
            board_at: None,
            project_scroll: 0,
            notes: Editor::default(),
            notes_id: None,
            notes_loading: false,
            notes_dirty: false,
            notes_edited: Instant::now(),
            notes_state: String::new(),
            notes_scroll: 0,
            todos: None,
            todos_session: None,
            todos_at: None,
            todo_input: Editor::default(),
            todo_sel: 0,
            todos_scroll: 0,
            dialog: None,
            mode_picker: None,
            theme: theme::Theme::default(),
            os_dark: None,
            os_dark_at: None,
            theme_retries: 0,
            repaint: false,
            drag: None,
            frozen_at: None,
            projects_at: None,
            hits: Vec::new(),
            list_rows: 0,
            notes_width: 30,
            pane_max: 30,
            quit: false,
            binary: binary_mtime(),
            binary_checked: Instant::now(),
            upgraded: false,
        }
    }

    fn run(&mut self, term: &mut ratatui::DefaultTerminal, rx: &mpsc::Receiver<Msg>) -> Result<()> {
        let mut dirty = true;
        while !self.quit {
            while let Ok(m) = rx.try_recv() {
                self.on_msg(m);
                dirty = true;
            }
            dirty |= self.tick();
            if dirty {
                if std::mem::take(&mut self.repaint) {
                    term.clear()?;
                }
                term.draw(|f| self.draw(f))?;
                dirty = false;
            }
            if event::poll(Duration::from_millis(100))? {
                dirty = self.on_event(event::read()?);
            }
        }
        Ok(())
    }

    // ── data ────────────────────────────────────────────────────────────────

    /// The conversation the tmux client is looking at.
    fn focused_conv(&self) -> Option<&Conv> {
        self.convs
            .iter()
            .find(|c| self.is_current(c) && c.session_id.is_some())
    }

    /// Whether something is drawn over the list and takes its input.
    pub(crate) fn overlaid(&self) -> bool {
        self.dialog.is_some() || self.mode_picker.is_some()
    }

    fn is_current(&self, c: &Conv) -> bool {
        self.focus.session.as_deref() == Some(c.session.as_str())
            && c.window_index.is_some()
            && self.focus.window_index == c.window_index
    }

    fn rebuild(&mut self) {
        let mut convs = model::conv_rows(&self.sessions, &self.projects, chrono::Utc::now());
        for c in &mut convs {
            if c.session_id
                .as_ref()
                .is_some_and(|id| self.seen.contains(id))
            {
                c.unseen = false;
            }
        }
        self.convs = convs;
    }

    fn hovering_recently(&self) -> bool {
        self.hover
            .is_some_and(|(_, y, at)| at.elapsed() < Duration::from_secs(2) && self.in_list(y))
    }

    fn in_list(&self, y: u16) -> bool {
        y >= 1 && (y as usize) < 1 + self.list_rows
    }

    fn on_msg(&mut self, m: Msg) {
        match m {
            Msg::Active(Ok(v)) => {
                self.error = None;
                // Don't move a click target out from under the pointer: in the
                // attention and recent views a row can jump between deciding to
                // click and clicking, and one that falls asleep can be hidden, or folded away
                // as finished.
                let moves = matches!(self.prefs.view, View::Attention | View::Recent)
                    || self.prefs.hide_asleep
                    || self.folds_change(&v);
                if moves && self.hovering_recently() {
                    self.pending = Some(v);
                } else {
                    self.apply_sessions(v);
                }
            }
            Msg::Active(Err(e)) => self.error = Some(e),
            Msg::Ambient(f) => self.focus = f,
            Msg::Frozen(v) => self.frozen = v,
            Msg::Projects(v) => {
                self.projects = Projects::new(v);
                self.rebuild();
            }
            Msg::Stats(id, s) => {
                self.stats_inflight = false;
                if Some(&id) == self.stats_id.as_ref() {
                    self.stats = Some(*s);
                    self.stats_at = Some(Instant::now());
                }
            }
            Msg::Board(v) => self.board = Some(v),
            Msg::Notes(id, text) => {
                if Some(&id) == self.notes_id.as_ref() {
                    self.notes.set(&text);
                    self.notes_loading = false;
                    self.notes_dirty = false;
                }
            }
            Msg::NotesSaved(id, ok) => {
                if Some(&id) == self.notes_id.as_ref() {
                    self.notes_state = if ok { "saved" } else { "not saved" }.into();
                }
            }
            Msg::Todos(session, t) => {
                if Some(&session) == self.todos_session.as_ref() {
                    self.todos = Some(t);
                    self.todos_at = Some(Instant::now());
                    self.todo_sel = self.todo_sel.min(self.todo_lines().saturating_sub(1));
                }
            }
            Msg::GlobalMute(b) => self.focus.global_mute = b,
            Msg::ProjectMute(key, muted) => {
                self.focus.muted_projects.retain(|k| *k != key);
                if muted {
                    self.focus.muted_projects.push(key);
                }
            }
            Msg::Refresh(err) => {
                if let Some(e) = err {
                    self.flash = Some((e, Instant::now()));
                }
                self.api.fetch_frozen();
            }
            Msg::Target(session, project) => {
                if let Some(d) = self.dialog.as_mut().filter(|d| d.session == session) {
                    d.project = Some(project);
                }
            }
            Msg::Branch(r) => {
                if let Some(d) = self.dialog.as_mut() {
                    d.suggesting = false;
                    match r {
                        // Don't clobber a name typed while the model was thinking.
                        Ok((branch, source)) if d.branch.is_empty() => {
                            d.branch.set(&branch);
                            d.source = Some(source);
                        }
                        Ok(_) => {}
                        Err(e) => d.msg = Some((e, true)),
                    }
                }
            }
            Msg::Dispatched(r) => match r {
                Ok(None) => {
                    self.dialog = None;
                    terminal::focus_work_split();
                }
                Ok(Some(job)) => {
                    if let Some(d) = self.dialog.as_mut() {
                        d.job = Some(job);
                        d.job_polled = Instant::now();
                        d.msg = Some((
                            "Creating worktree… project hooks can take a while. Esc hides this."
                                .into(),
                            false,
                        ));
                    }
                }
                Err(e) => {
                    if let Some(d) = self.dialog.as_mut() {
                        d.msg = Some((e, true));
                    }
                }
            },
            Msg::Job(j) => {
                if let Some(d) = self.dialog.as_mut() {
                    match j.state.as_str() {
                        "running" => {}
                        "ok" => {
                            d.job = None;
                            d.landed = j.session;
                            d.msg = Some((j.message, false));
                        }
                        _ => {
                            d.job = None;
                            d.msg = Some((j.message, true));
                        }
                    }
                }
            }
        }
    }

    /// What moves rows, before each draw, but not while the pointer is over the list: rows that
    /// were held back, and what "hide sleeping" leaves out. A click moves the focus, and the
    /// sleeping row it leaves would go at once and pull the others up under the pointer.
    fn settle_list(&mut self) -> bool {
        if self.hovering_recently() {
            return false;
        }
        let held = self.pending.is_some();
        self.take_pending();
        self.refresh_hidden() || held
    }

    /// Work out anew what "hide sleeping" leaves out, and which finished child is kept in the
    /// list because it is on the screen. Returns whether that changed.
    fn refresh_hidden(&mut self) -> bool {
        let now = self.prefs.hidden(&self.convs, |c| self.is_current(c));
        let shown = model::finished_on_screen(&self.convs, |c| self.is_current(c));
        let changed = now != self.hidden || shown != self.finished_shown;
        (self.hidden, self.finished_shown) = (now, shown);
        changed
    }

    /// Is another set of rows folded away as finished in `v` than in the list now?
    fn folds_change(&self, v: &[SessionView]) -> bool {
        let new = v.iter().flat_map(|s| &s.windows);
        let new = new.filter(|w| w.finished.is_some());
        let new: HashSet<_> = new.filter_map(|w| w.session_id.as_deref()).collect();
        let now = self.convs.iter().filter(|c| c.finished.is_some());
        let now: HashSet<_> = now.filter_map(|c| c.session_id.as_deref()).collect();
        new != now
    }

    /// Open or close a fold of finished children.
    fn toggle_finished(&mut self, key: &str) {
        let open = &mut self.prefs.finished_open;
        if !open.remove(key) {
            open.insert(key.to_string());
        }
        // Not for ever: one whose children are gone has no line that could close it. Those of a
        // project (`p:`) stay, there are only so many.
        let convs = &self.convs;
        open.retain(|k| {
            let mut finished = convs.iter().filter_map(|c| c.finished.as_ref());
            k == key || k.starts_with("p:") || finished.any(|f| f.manager == *k)
        });
        self.prefs.save();
        self.take_pending();
        self.refresh_hidden();
    }

    fn toggle_hide_asleep(&mut self) {
        self.prefs.hide_asleep ^= true;
        self.prefs.save();
        self.take_pending();
        self.refresh_hidden();
    }

    /// The person changed the list: what was held back for the pointer goes in now.
    fn take_pending(&mut self) {
        if let Some(p) = self.pending.take() {
            self.apply_sessions(p);
        }
    }

    fn apply_sessions(&mut self, v: Vec<SessionView>) {
        self.sessions = v;
        self.seen.clear();
        self.rebuild();
    }

    /// Timers: refetches on focus changes and TTLs, debounced note saves.
    /// Returns whether anything visible changed.
    fn tick(&mut self) -> bool {
        if self.binary_checked.elapsed() >= Duration::from_secs(5) {
            self.binary_checked = Instant::now();
            if binary_replaced(self.binary, binary_mtime(), std::time::SystemTime::now()) {
                self.upgraded = true;
                self.quit = true;
            }
        }
        let mut changed = false;
        let stale = |at: Option<Instant>, ttl: u64| at.is_none_or(|t| t.elapsed().as_secs() >= ttl);

        changed |= self.settle_list();
        if stale(self.frozen_at, 5) {
            self.frozen_at = Some(Instant::now());
            self.api.fetch_frozen();
        }
        // Light/dark switch: Ghostty recolours itself, the palette has to follow.
        // The OS flag flips before Ghostty has swapped themes, so one read at
        // the flip can still get the old background — and the dark cards then
        // stuck under light text for good. Keep re-reading (1s apart, ~20s at
        // most) until the background agrees with the OS; the cap is for a
        // terminal theme that is fixed dark or light regardless of the OS.
        if let Some(was) = self.os_dark {
            let every = if self.theme_retries > 0 { 1 } else { 3 };
            if stale(self.os_dark_at, every) {
                self.os_dark_at = Some(Instant::now());
                let now = theme::os_dark();
                if now != was {
                    self.os_dark = Some(now);
                    self.theme_retries = 20;
                }
                if self.theme_retries > 0 {
                    self.theme_retries -= 1;
                    let fresh = theme::detect();
                    if fresh.dark == now {
                        self.theme_retries = 0;
                    }
                    // The OSC round-trip writes to the tty behind ratatui's back.
                    self.repaint = true;
                    changed = true;
                    if fresh != self.theme {
                        self.theme = fresh;
                    }
                }
            }
        }
        if stale(self.projects_at, 30) {
            self.projects_at = Some(Instant::now());
            self.api.fetch_projects();
        }
        if self
            .flash
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed().as_secs() >= 4)
        {
            self.flash = None;
            changed = true;
        }

        let conv_id = self.focused_conv().and_then(|c| c.session_id.clone());
        // Stats: on a focus change at once (clearing the old numbers, so one
        // conversation's title never sits over another's spend), else every 10s.
        if conv_id != self.stats_id {
            self.stats_id = conv_id.clone();
            self.stats = None;
            self.stats_at = None;
            self.details_scroll = 0;
            self.project_scroll = 0;
            changed = true;
        }
        if let Some(id) = &self.stats_id {
            if !self.stats_inflight && !self.prefs.details_collapsed && stale(self.stats_at, 10) {
                self.stats_inflight = true;
                self.stats_at = Some(Instant::now());
                self.api.fetch_stats(id.clone());
            }
        }

        // Covers every conversation, so a focus change needs no fetch of its own.
        if conv_id.is_some()
            && !(self.prefs.details_collapsed && self.prefs.project_collapsed)
            && stale(self.board_at, 3)
        {
            self.board_at = Some(Instant::now());
            self.api.fetch_board();
        }

        // Notes follow the conversation; the previous one's edits flush first.
        if conv_id != self.notes_id {
            self.flush_notes();
            self.notes_id = conv_id.clone();
            self.notes.set("");
            self.notes_state.clear();
            self.notes_scroll = 0;
            self.notes_loading = conv_id.is_some();
            if let Some(id) = conv_id {
                self.api.fetch_notes(id);
            } else if self.key_focus == KeyFocus::Notes {
                self.key_focus = KeyFocus::List;
            }
            changed = true;
        }
        if self.notes_dirty && self.notes_edited.elapsed() >= Duration::from_millis(700) {
            self.flush_notes();
            changed = true;
        }

        // Todos follow the SESSION — todos are session-level everywhere in hive.
        if self.focus.session != self.todos_session {
            self.todos_session = self.focus.session.clone();
            self.todos = None;
            self.todos_at = None;
            self.todo_sel = 0;
            self.todos_scroll = 0;
            changed = true;
        }
        if let Some(s) = &self.todos_session {
            if stale(self.todos_at, 5) {
                self.todos_at = Some(Instant::now());
                self.api.fetch_todos(s.clone());
            }
        }

        if let Some(d) = self.dialog.as_mut() {
            if let Some(job) = d.job {
                if d.job_polled.elapsed() >= Duration::from_secs(1) {
                    d.job_polled = Instant::now();
                    self.api.fetch_job(job);
                }
            }
        }
        changed
    }

    fn flush_notes(&mut self) {
        if let (true, Some(id)) = (self.notes_dirty, self.notes_id.clone()) {
            self.notes_dirty = false;
            self.notes_state = "saving…".into();
            self.api.save_notes(id, self.notes.text());
        }
    }

    // ── list ────────────────────────────────────────────────────────────────

    pub(crate) fn items(&self) -> Vec<Item> {
        let st = self.prefs.list(&self.hidden, &self.finished_shown);
        model::build_items(&st, &self.convs, &self.frozen, &self.projects)
    }

    /// Index of the selected item in `items`, falling back to the first
    /// selectable one.
    pub(crate) fn sel_index(&self, items: &[Item]) -> Option<usize> {
        let found = self.sel_key.as_ref().and_then(|k| {
            items
                .iter()
                .position(|i| i.key(&self.convs, &self.frozen).as_ref() == Some(k))
        });
        // The line that shows the hidden ones comes first, and Enter is for a row.
        let row =
            |i: &Item| i.selectable() && !matches!(i, Item::Asleep(_) | Item::Finished { .. });
        found
            .or_else(|| items.iter().position(row))
            .or_else(|| items.iter().position(Item::selectable))
    }

    fn select(&mut self, items: &[Item], i: usize) {
        self.sel_key = items
            .get(i)
            .and_then(|it| it.key(&self.convs, &self.frozen));
    }

    fn move_sel(&mut self, down: bool) {
        let items = self.items();
        let Some(cur) = self.sel_index(&items) else {
            return;
        };
        let next = if down {
            (cur + 1..items.len()).find(|&i| items[i].selectable())
        } else {
            (0..cur).rev().find(|&i| items[i].selectable())
        };
        if let Some(i) = next {
            self.select(&items, i);
            self.follow_sel = true;
        }
    }

    /// Enter / click on a list item.
    fn activate(&mut self, item: &Item) {
        match item {
            Item::Conv { idx, .. } => {
                if let Some(c) = self.convs.get(*idx).cloned() {
                    self.switch_to(&c.session, c.window_index.as_deref());
                    if let Some(id) = c.session_id {
                        self.seen.insert(id);
                        self.rebuild();
                    }
                }
            }
            Item::Frozen { idx, .. } => {
                if let Some(f) = self.frozen.get(*idx) {
                    self.api.thaw(f.key.clone());
                }
            }
            Item::Section { sect, .. } => {
                match sect {
                    Sect::Skipped => self.prefs.skipped_open ^= true,
                    Sect::Frozen => self.prefs.frozen_open ^= true,
                }
                self.prefs.save();
            }
            Item::Asleep(_) | Item::AsleepHere(_) => self.toggle_hide_asleep(),
            Item::Finished { key, .. } => self.toggle_finished(key),
            Item::ProjectHead { key, .. } => {
                if !self.prefs.expanded.remove(key) {
                    self.prefs.expanded.insert(key.clone());
                }
                self.prefs.save();
            }
            _ => {}
        }
    }

    /// Move the tmux client, then give the keyboard back to the work split.
    fn switch_to(&mut self, session: &str, window: Option<&str>) {
        // A row that lives on another machine names a session that does not exist here
        // (`"<session> @<host>"`): open, or find, the window attached to it over ssh, and
        // move the client there.
        if let Some(host) = self
            .convs
            .iter()
            .find(|c| c.session == session)
            .and_then(|c| c.host.clone())
        {
            match crate::common::remote::open_window(&host, session, window.unwrap_or("0")) {
                Ok((local, idx)) => {
                    let clients = tmux::list_clients();
                    if let Some(c) = tmux::pick_client(&clients) {
                        tmux::switch_client_to(&c.tty, &local, Some(&idx));
                    }
                    // The marker follows the ROW, not the hidden session behind it.
                    self.focus.session = Some(session.to_string());
                    self.focus.window_index = window.map(str::to_string);
                }
                Err(e) => self.flash = Some((e.to_string(), Instant::now())),
            }
            terminal::focus_work_split();
            return;
        }
        let clients = tmux::list_clients();
        if let Some(c) = tmux::pick_client(&clients) {
            if tmux::switch_client_to(&c.tty, session, window) {
                // Opening a skipped conversation is choosing to work in it.
                crate::common::persistence::unskip_session(session);
            }
        }
        // Optimistic: move the marker now rather than when the push arrives.
        self.focus.session = Some(session.to_string());
        self.focus.window_index = window.map(str::to_string);
        terminal::focus_work_split();
    }

    fn set_view(&mut self, v: View) {
        self.prefs.view = if self.prefs.view == v { View::Live } else { v };
        self.prefs.save();
        self.list_scroll = 0;
        self.take_pending();
        self.refresh_hidden();
    }

    fn selected_project(&self) -> Option<String> {
        let items = self.items();
        match items.get(self.sel_index(&items)?)? {
            Item::Conv { idx, .. } => self.convs.get(*idx).map(|c| c.place.key.clone()),
            Item::Frozen { idx, .. } => self
                .frozen
                .get(*idx)
                .map(|f| model::place_of(&f.session_name, &self.projects).key),
            Item::ProjectHead { key, .. } => Some(key.clone()),
            _ => None,
        }
    }

    // ── todos ───────────────────────────────────────────────────────────────

    /// Selectable lines in the todos pane.
    pub(crate) fn todo_lines(&self) -> usize {
        let Some(t) = &self.todos else { return 1 };
        let done = if t.done.is_empty() {
            0
        } else if self.prefs.done_open {
            1 + t.done.len()
        } else {
            1
        };
        1 + t.todos.len() + done
    }

    /// What todo line `i` is: the add line, active item n, the Done toggle, or
    /// done item n (index into the SERVER's done list — the display is reversed,
    /// most recently finished first).
    pub(crate) fn todo_line(&self, i: usize) -> TodoLine {
        let t = self.todos.clone().unwrap_or_default();
        if i == 0 {
            return TodoLine::Add;
        }
        let i = i - 1;
        if i < t.todos.len() {
            return TodoLine::Item(i);
        }
        let i = i - t.todos.len();
        if i == 0 {
            return TodoLine::DoneToggle;
        }
        TodoLine::Done(t.done.len().saturating_sub(i))
    }

    fn todo_act(&mut self, action: &'static str, extra: serde_json::Value) {
        if let Some(s) = self.todos_session.clone() {
            self.api.todo_action(s, action, extra);
        }
    }

    fn open_dialog(&mut self, index: usize) {
        let (Some(session), Some(text)) = (
            self.todos_session.clone(),
            self.todos
                .as_ref()
                .and_then(|t| t.todos.get(index).cloned()),
        ) else {
            return;
        };
        let conv = self
            .focused_conv()
            .filter(|c| c.session == session)
            .map(|c| {
                (
                    c.pane_id.clone().unwrap_or_default(),
                    c.title.clone(),
                    c.blocks(),
                )
            });
        self.api.fetch_target(session.clone());
        self.dialog = Some(Dialog {
            session,
            text,
            conv,
            project: None,
            wt_open: false,
            branch: Editor::default(),
            suggesting: false,
            source: None,
            job: None,
            job_polled: Instant::now(),
            msg: None,
            landed: None,
        });
    }

    fn dialog_pick(&mut self, hit: DlgHit) {
        let Some(d) = self.dialog.as_mut() else {
            return;
        };
        let running = d.job.is_some();
        match hit {
            DlgHit::Close => {
                if !running {
                    self.dialog = None;
                }
            }
            DlgHit::Send if !running => {
                if let Some((pane, _, false)) = &d.conv {
                    let body = serde_json::json!({
                        "session": d.session, "text": d.text, "mode": "send", "window": pane,
                    });
                    self.api.dispatch(body);
                }
            }
            DlgHit::New if !running => {
                let body =
                    serde_json::json!({ "session": d.session, "text": d.text, "mode": "new" });
                self.api.dispatch(body);
            }
            DlgHit::Worktree if !running => {
                if matches!(d.project, Some(Some(_))) {
                    d.wt_open = true;
                    if d.branch.is_empty() && !d.suggesting && d.source.is_none() {
                        d.suggesting = true;
                        self.api.suggest_branch(d.session.clone(), d.text.clone());
                    }
                }
            }
            DlgHit::Create if !running => {
                let branch = d.branch.text().trim().to_string();
                if branch.is_empty() {
                    d.msg = Some(("Name the branch first".into(), true));
                } else {
                    let body = serde_json::json!({
                        "session": d.session, "text": d.text, "mode": "worktree", "branch": branch,
                    });
                    self.api.dispatch(body);
                }
            }
            DlgHit::Go => {
                if let Some(s) = d.landed.clone() {
                    self.dialog = None;
                    self.switch_to(&s, None);
                }
            }
            _ => {}
        }
    }

    // ── mode selector ───────────────────────────────────────────────────────

    fn open_mode_picker(&mut self, id: String, by_click: bool) {
        let Some(t) = mode_target(&self.convs, &self.frozen, &id) else {
            return;
        };
        // Another machine's mode is set there; hive's API refuses it the same way.
        if let Some(host) = &t.host {
            let short: String = id.chars().take(8).collect();
            let why = format!("{short} runs on {host}, not here");
            self.flash = Some((why, Instant::now()));
            return;
        }
        let picker = ModePicker::new(id, t.title, t.mode);
        self.mode_picker = Some(OpenPicker {
            picker,
            by_click,
            at: Instant::now(),
        });
    }

    /// Act on what the selector answered; a mode goes to the conversation it was
    /// opened on.
    fn mode_picked(&mut self, picked: Picked) {
        if picked == Picked::Open {
            return;
        }
        let Some(p) = self.mode_picker.take() else {
            return;
        };
        if let Picked::Set(mode) = picked {
            self.api.set_mode(p.picker.id, mode);
        }
        if p.by_click {
            self.key_focus = KeyFocus::List;
            terminal::focus_work_split();
        }
    }

    // ── input ───────────────────────────────────────────────────────────────

    /// Returns whether to redraw.
    fn on_event(&mut self, ev: Event) -> bool {
        match ev {
            Event::Key(k) if k.kind == KeyEventKind::Press => self.on_key(k),
            Event::Paste(s) => self.on_paste(&s),
            Event::Mouse(m) => match m.kind {
                MouseEventKind::Down(MouseButton::Left) => self.click(m.column, m.row),
                MouseEventKind::Drag(MouseButton::Left) => {
                    if let Some(d) = self.drag.as_mut() {
                        let h = i32::from(d.h0) + i32::from(d.y0) - i32::from(m.row);
                        let h = h.clamp(1, i32::from(self.pane_max.max(1))) as u16;
                        d.moved |= h != d.h0;
                        let pane = d.pane;
                        self.prefs.set_height(pane, h);
                    }
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    if let Some(d) = self.drag.take() {
                        if !d.moved {
                            self.prefs.toggle(d.pane);
                        }
                        self.prefs.save();
                    }
                }
                MouseEventKind::Moved => {
                    let before = self.hover.map(|(x, y, _)| (x, y));
                    self.hover = Some((m.column, m.row, Instant::now()));
                    if let Some(Hit::ModeOption(i)) = self.hit_at(m.column, m.row) {
                        if let Some(p) = self.mode_picker.as_mut() {
                            p.picker.select(i);
                        }
                    }
                    // Selection follows the pointer over list rows, like hover.
                    if self.key_focus == KeyFocus::List && !self.overlaid() {
                        if let Some(Hit::Item(i)) = self.hit_at(m.column, m.row) {
                            let items = self.items();
                            if items.get(i).is_some_and(Item::selectable) {
                                self.select(&items, i);
                            }
                        }
                    }
                    return before.map(|(_, y)| y) != Some(m.row);
                }
                MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                    let down = m.kind == MouseEventKind::ScrollDown;
                    if let Some(p) = self.mode_picker.as_mut() {
                        p.picker.step(down);
                        return true;
                    }
                    let step = |v: &mut usize| {
                        *v = if down { *v + 2 } else { v.saturating_sub(2) };
                    };
                    match self.pane_at(m.row) {
                        Some(Pane::Details) => step(&mut self.details_scroll),
                        Some(Pane::Project) => step(&mut self.project_scroll),
                        Some(Pane::Notes) => step(&mut self.notes_scroll),
                        Some(Pane::Todos) => step(&mut self.todos_scroll),
                        None => step(&mut self.list_scroll),
                    }
                }
                _ => return false,
            },
            Event::FocusGained => {
                self.repaint = true;
                self.on_focus_gained()
            }
            Event::Resize(..) => {}
            _ => return false,
        }
        true
    }

    /// Ghostty never passes the click that focuses an unfocused split on to the
    /// program (ghostty#6998, modelled on iTerm2), so clicking the sidebar from
    /// the work split took two clicks. Motion IS reported while unfocused
    /// (confirmed in the debug log), so the spot under the pointer is known:
    /// focus arriving right after the pointer was there is that click. The
    /// recency bound keeps a keyboard `goto_split` into the sidebar, with the
    /// pointer parked over it, from clicking anything.
    fn on_focus_gained(&mut self) {
        crate::common::debug::debug_log(&format!("sidebar: focus gained, hover {:?}", self.hover));
        if let Some((x, y, at)) = self.hover {
            if at.elapsed() < CLICK_THROUGH {
                self.click(x, y);
            }
        }
    }

    pub(crate) fn hit_at(&self, x: u16, y: u16) -> Option<Hit> {
        self.hits
            .get(y as usize)?
            .iter()
            .find(|(x0, x1, _)| x >= *x0 && x < *x1)
            .map(|(_, _, h)| h.clone())
    }

    fn pane_at(&self, y: u16) -> Option<Pane> {
        // Pane headers mark where each pane starts; rows below one belong to it
        // until the next header.
        let mut pane = None;
        for row in self.hits.iter().take(y as usize + 1) {
            if let Some((_, _, Hit::PaneHead(p))) =
                row.iter().find(|(_, _, h)| matches!(h, Hit::PaneHead(_)))
            {
                pane = Some(*p);
            }
        }
        pane
    }

    fn click(&mut self, x: u16, y: u16) {
        let hit = self.hit_at(x, y);
        if self.dialog.is_some() {
            match hit {
                Some(Hit::Dlg(DlgHit::Branch)) => {}
                Some(Hit::Dlg(h)) => self.dialog_pick(h),
                // Outside the box closes it, unless a job is running.
                _ => self.dialog_pick(DlgHit::Close),
            }
            return;
        }
        if let Some(p) = &self.mode_picker {
            // The second click of a double click on the Mode line lands wherever the
            // selector opened: it must not choose.
            if p.at.elapsed() < DOUBLE_CLICK {
                return;
            }
            match hit {
                Some(Hit::ModeOption(i)) => self.mode_picked(p.picker.pick(i)),
                Some(Hit::ModeBox) => {}
                _ => self.mode_picked(Picked::Cancel),
            }
            return;
        }
        let Some(hit) = hit else { return };
        // Clicks in the header and list are navigation: hand the keyboard back
        // to the work split afterwards, or the next thing typed (a `q`) lands
        // in the sidebar. Notes and todos keep it — you clicked there to type.
        let mut refocus = true;
        match hit {
            Hit::Ctl(Ctl::Archived) => {
                self.prefs.show_archived ^= true;
                self.prefs.save();
            }
            Hit::Ctl(Ctl::Attention) => self.set_view(View::Attention),
            Hit::Ctl(Ctl::Projects) => self.set_view(View::Projects),
            Hit::Ctl(Ctl::Recent) => self.set_view(View::Recent),
            Hit::Ctl(Ctl::HideAsleep) => self.toggle_hide_asleep(),
            Hit::Ctl(Ctl::Mute) => self.api.toggle_mute(),
            Hit::Mute(key) => self.api.toggle_project_mute(key),
            Hit::Mode(id) => {
                self.open_mode_picker(id, true);
                // Its keys (arrows, Enter, Esc) need the keyboard here.
                refocus = self.mode_picker.is_none();
            }
            Hit::Item(i) => {
                let items = self.items();
                if let Some(item) = items.get(i).cloned() {
                    if item.selectable() {
                        self.select(&items, i);
                    }
                    // A switch refocuses by itself.
                    refocus = !matches!(item, Item::Conv { .. });
                    self.activate(&item);
                }
            }
            Hit::PaneHead(p) => {
                self.drag = Some(Drag {
                    pane: p,
                    y0: y,
                    h0: self.prefs.height(p),
                    moved: false,
                });
                refocus = false;
            }
            Hit::Notes(row, _) => {
                self.key_focus = KeyFocus::Notes;
                let w = self.notes_width;
                // Text starts one column in from the pane edge.
                self.notes.place(row, x.saturating_sub(1) as usize, w);
                refocus = false;
            }
            Hit::TodoAdd => {
                self.key_focus = KeyFocus::Todos;
                self.todo_sel = 0;
                refocus = false;
            }
            Hit::Todo(i, btn) => {
                self.key_focus = KeyFocus::Todos;
                self.todo_sel = 1 + i;
                refocus = false;
                match btn {
                    TodoBtn::Check => self.todo_act("done", serde_json::json!({ "index": i })),
                    TodoBtn::Delete => self.todo_act("delete", serde_json::json!({ "index": i })),
                    TodoBtn::Go => self.open_dialog(i),
                    TodoBtn::Text => {}
                }
            }
            Hit::DoneToggle => {
                self.prefs.done_open ^= true;
                self.prefs.save();
                refocus = false;
            }
            Hit::Done(i) => {
                self.todo_act("reopen", serde_json::json!({ "index": i }));
                refocus = false;
            }
            Hit::Dlg(_) | Hit::ModeOption(_) | Hit::ModeBox => {}
        }
        if refocus {
            self.key_focus = KeyFocus::List;
            terminal::focus_work_split();
        }
    }

    fn on_paste(&mut self, s: &str) {
        if self.mode_picker.is_some() {
            return;
        }
        if let Some(d) = self.dialog.as_mut() {
            if d.wt_open {
                d.branch.insert_str(&s.replace(['\n', '\r'], ""));
            }
            return;
        }
        match self.key_focus {
            KeyFocus::Notes if !self.notes_loading => {
                self.notes.insert_str(s);
                self.notes_touched();
            }
            KeyFocus::Todos if self.todo_sel == 0 => {
                self.todo_input.insert_str(&s.replace(['\n', '\r'], " "));
            }
            _ => {}
        }
    }

    fn notes_touched(&mut self) {
        self.notes_dirty = true;
        self.notes_edited = Instant::now();
        self.notes_state = "…".into();
    }

    fn next_pane(&mut self) {
        let has_notes = self.notes_id.is_some() && !self.prefs.notes_collapsed;
        let has_todos = self.todos_session.is_some() && !self.prefs.todos_collapsed;
        self.key_focus = match self.key_focus {
            KeyFocus::List if has_notes => KeyFocus::Notes,
            KeyFocus::List | KeyFocus::Notes if has_todos => KeyFocus::Todos,
            _ => KeyFocus::List,
        };
        if self.key_focus != KeyFocus::Notes {
            self.flush_notes();
        }
    }

    fn on_key(&mut self, k: KeyEvent) {
        if self.dialog.is_some() {
            self.dialog_key(k);
            return;
        }
        if let Some(p) = self.mode_picker.as_mut() {
            let picked = p.picker.key(k.code);
            self.mode_picked(picked);
            return;
        }
        if k.code == KeyCode::Tab {
            self.next_pane();
            return;
        }
        match self.key_focus {
            KeyFocus::List => self.list_key(k),
            KeyFocus::Notes => self.notes_key(k),
            KeyFocus::Todos => self.todos_key(k),
        }
    }

    fn list_key(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            // Back to the terminal without picking anything.
            KeyCode::Esc => {
                terminal::focus_work_split();
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(true),
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(false),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Char(' ') => {
                let items = self.items();
                if let Some(item) = self.sel_index(&items).and_then(|i| items.get(i).cloned()) {
                    self.activate(&item);
                }
            }
            KeyCode::Char('a') => self.set_view(View::Attention),
            KeyCode::Char('p') => self.set_view(View::Projects),
            KeyCode::Char('r') => self.set_view(View::Recent),
            KeyCode::Char('z') => self.toggle_hide_asleep(),
            KeyCode::Char('A') => {
                self.prefs.show_archived ^= true;
                self.prefs.save();
            }
            KeyCode::Char('m') => self.api.toggle_mute(),
            // The selected row's mode, as in the TUI.
            KeyCode::Char('o') => {
                let items = self.items();
                let id = match self.sel_index(&items).and_then(|i| items.get(i)) {
                    Some(Item::Conv { idx, .. }) => {
                        self.convs.get(*idx).and_then(|c| c.session_id.clone())
                    }
                    // A waiting manager sits in the list too, with its mode drawn.
                    Some(Item::Frozen { idx, .. }) => self.frozen.get(*idx).map(|f| f.key.clone()),
                    _ => None,
                };
                if let Some(id) = id {
                    self.open_mode_picker(id, false);
                }
            }
            KeyCode::Char('M') => {
                if let Some(key) = self.selected_project() {
                    self.api.toggle_project_mute(key);
                }
            }
            _ => {}
        }
    }

    fn notes_key(&mut self, k: KeyEvent) {
        if self.notes_loading {
            if k.code == KeyCode::Esc {
                self.key_focus = KeyFocus::List;
            }
            return;
        }
        let w = self.notes_width;
        match k.code {
            KeyCode::Esc => {
                self.flush_notes();
                self.key_focus = KeyFocus::List;
                return;
            }
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                self.notes.insert(c)
            }
            KeyCode::Enter => self.notes.insert('\n'),
            KeyCode::Backspace => self.notes.backspace(),
            KeyCode::Delete => self.notes.delete(),
            KeyCode::Left => return self.notes.left(),
            KeyCode::Right => return self.notes.right(),
            KeyCode::Up => return self.notes.up(w),
            KeyCode::Down => return self.notes.down(w),
            KeyCode::Home => return self.notes.home(),
            KeyCode::End => return self.notes.end(),
            _ => return,
        }
        self.notes_touched();
    }

    fn todos_key(&mut self, k: KeyEvent) {
        let lines = self.todo_lines();
        match k.code {
            KeyCode::Esc => {
                self.key_focus = KeyFocus::List;
                return;
            }
            KeyCode::Down => {
                self.todo_sel = (self.todo_sel + 1).min(lines - 1);
                return;
            }
            KeyCode::Up => {
                self.todo_sel = self.todo_sel.saturating_sub(1);
                return;
            }
            _ => {}
        }
        match self.todo_line(self.todo_sel) {
            TodoLine::Add => match k.code {
                KeyCode::Enter => {
                    let text = self.todo_input.text().trim().to_string();
                    if !text.is_empty() {
                        self.todo_input.set("");
                        self.todo_act("add", serde_json::json!({ "text": text }));
                    }
                }
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.todo_input.insert(c)
                }
                KeyCode::Backspace => self.todo_input.backspace(),
                KeyCode::Left => self.todo_input.left(),
                KeyCode::Right => self.todo_input.right(),
                _ => {}
            },
            TodoLine::Item(i) => match k.code {
                KeyCode::Char('x') | KeyCode::Char(' ') => {
                    self.todo_act("done", serde_json::json!({ "index": i }))
                }
                KeyCode::Char('d') | KeyCode::Delete | KeyCode::Backspace => {
                    self.todo_act("delete", serde_json::json!({ "index": i }))
                }
                KeyCode::Enter | KeyCode::Char('s') => self.open_dialog(i),
                _ => {}
            },
            TodoLine::DoneToggle => {
                if matches!(k.code, KeyCode::Enter | KeyCode::Char(' ')) {
                    self.prefs.done_open ^= true;
                    self.prefs.save();
                }
            }
            TodoLine::Done(i) => {
                if matches!(k.code, KeyCode::Enter | KeyCode::Char(' ')) {
                    self.todo_act("reopen", serde_json::json!({ "index": i }));
                }
            }
        }
    }

    fn dialog_key(&mut self, k: KeyEvent) {
        let Some(d) = self.dialog.as_mut() else {
            return;
        };
        if k.code == KeyCode::Esc {
            // A running job keeps going server-side; Esc only hides it.
            self.dialog = None;
            return;
        }
        if d.landed.is_some() && matches!(k.code, KeyCode::Enter | KeyCode::Char('g')) {
            return self.dialog_pick(DlgHit::Go);
        }
        if d.wt_open && d.job.is_none() {
            match k.code {
                KeyCode::Enter => return self.dialog_pick(DlgHit::Create),
                KeyCode::Char(c)
                    if !c.is_whitespace() && !k.modifiers.contains(KeyModifiers::CONTROL) =>
                {
                    d.branch.insert(c);
                    d.source = None;
                    return;
                }
                KeyCode::Backspace => return d.branch.backspace(),
                KeyCode::Left => return d.branch.left(),
                KeyCode::Right => return d.branch.right(),
                _ => {}
            }
        }
        match k.code {
            KeyCode::Char('1') => self.dialog_pick(DlgHit::Send),
            KeyCode::Char('2') => self.dialog_pick(DlgHit::New),
            KeyCode::Char('3') => self.dialog_pick(DlgHit::Worktree),
            _ => {}
        }
    }
}

/// What the mode selector needs of a listed conversation, running or frozen.
pub(crate) struct ModeTarget {
    title: String,
    pub(crate) mode: Option<Mode>,
    pub(crate) untold: bool,
    host: Option<String>,
}

pub(crate) fn mode_target(convs: &[Conv], frozen: &[FrozenItem], id: &str) -> Option<ModeTarget> {
    if let Some(c) = convs.iter().find(|c| c.session_id.as_deref() == Some(id)) {
        return Some(ModeTarget {
            title: c.title.clone(),
            mode: c.marks.as_ref().and_then(|m| m.mode),
            untold: c.marks.as_ref().is_some_and(|m| m.mode_untold.is_some()),
            host: c.host.clone(),
        });
    }
    frozen.iter().find(|f| f.key == id).map(|f| ModeTarget {
        title: if f.window_label.is_empty() {
            f.session_name.clone()
        } else {
            f.window_label.clone()
        },
        mode: f.marks.as_ref().and_then(|m| m.mode),
        untold: f.marks.as_ref().is_some_and(|m| m.mode_untold.is_some()),
        host: f.host.clone(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TodoLine {
    Add,
    Item(usize),
    DoneToggle,
    Done(usize),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::messages::SessionStatus;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use serde_json::Value;

    fn app() -> App {
        let (tx, _rx) = mpsc::channel();
        let mut a = App::new(Api::new(0, tx));
        a.prefs = Prefs::default();
        let w = serde_json::json!({
            "pane_id": "%1", "window_index": "1", "window_name": "fix the bug",
            "session_id": "abc", "status": "Waiting", "cpu": 0.0, "mem_kb": 0, "ports": [],
            "cwd": null, "last_activity": "2026-10-19T10:00:00+00:00", "pane": null,
            "attention": 2, "attention_rank": 0,
        });
        a.sessions = vec![serde_json::from_value(serde_json::json!({
            "name": "🐝 hive", "status": null, "cpu": 0.0, "mem_kb": 0, "ports": [],
            "processes": [], "cwd": null, "last_activity": null, "attached": true,
            "pane": null, "windows": [w], "skipped": false,
        }))
        .unwrap()];
        a.rebuild();
        a.focus = Focus {
            session: Some("🐝 hive".into()),
            window_index: Some("1".into()),
            ..Focus::default()
        };
        a.notes_id = Some("abc".into());
        a.stats_id = Some("abc".into());
        a.todos_session = Some("🐝 hive".into());
        a.todos = Some(Todos {
            todos: vec!["write the docs".into()],
            done: vec!["ship it".into()],
        });
        a
    }

    fn screen(a: &mut App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| a.draw(f)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The preferences as builds before the Recent view read and wrote them.
    #[derive(Serialize, Deserialize)]
    #[serde(default)]
    struct OldPrefs {
        view: OldView,
        frozen_open: bool,
        notes_h: u16,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum OldView {
        Live,
        Attention,
        Projects,
    }

    impl Default for OldPrefs {
        fn default() -> Self {
            Self {
                view: OldView::Live,
                frozen_open: false,
                notes_h: 5,
            }
        }
    }

    #[test]
    fn the_preferences_survive_an_older_build_and_come_from_one() {
        let mine = Prefs {
            view: View::Recent,
            hide_asleep: true,
            frozen_open: true,
            notes_h: 17,
            ..Prefs::default()
        };
        let text = mine.to_json().unwrap();
        let back = Prefs::from_json(&text).unwrap();
        assert!(back.view == View::Recent && back.hide_asleep, "{text}");
        // The older build reads the file, falls back to Live, and keeps the rest.
        let old: OldPrefs = serde_json::from_str(&text).unwrap();
        assert_eq!(old.view, OldView::Live);
        assert!(old.frozen_open && old.notes_h == 17);
        // Another view chosen there wins: it drops the field that said Recent.
        let theirs = serde_json::to_string(&OldPrefs {
            view: OldView::Projects,
            ..old
        });
        let back = Prefs::from_json(&theirs.unwrap()).unwrap();
        assert_eq!(back.view, View::Projects);
        assert!(!back.hide_asleep, "off until it is asked for");
        assert!(back.frozen_open && back.notes_h == 17);
        // And one chosen here after Recent.
        let left = Prefs {
            view: View::Attention,
            ..back
        };
        let back = Prefs::from_json(&left.to_json().unwrap()).unwrap();
        assert_eq!(back.view, View::Attention);
    }

    #[test]
    fn the_keys_follow_the_file_unless_it_cannot_say_what_is_on_screen() {
        for bad in ["", "{", r#"{"view":"timeline"}"#] {
            assert!(Prefs::as_saved(bad).is_none(), "{bad}");
        }
        let old = |view: &str| Prefs::as_saved(&format!(r#"{{"view":"{view}"}}"#));
        assert_eq!(old("attention").unwrap().view, View::Attention);
        assert!(
            old("projects").is_none(),
            "which ones are open is not known"
        );
        let mut a = app();
        a.prefs.view = View::Projects;
        let saved = |a: &App| Prefs::as_saved(&a.prefs.to_json().unwrap()).unwrap();
        assert!(saved(&a).expanded.is_empty());
        let head = a.items().into_iter().find(Item::selectable).unwrap();
        a.activate(&head);
        assert_eq!(saved(&a).expanded, a.prefs.expanded);
        assert_eq!(a.prefs.expanded.len(), 1);
        a.activate(&a.items()[1].clone());
        assert!(saved(&a).expanded.is_empty());
    }

    /// `app()` with a second conversation beside the one on screen, both asleep.
    fn sleepy() -> App {
        let mut a = app();
        let first = &mut a.sessions[0].windows[0];
        first.status = None;
        first.asleep = Some(String::new());
        first.hideable = true;
        first.recent_rank = Some(0);
        let mut second = first.clone();
        second.window_index = "2".into();
        second.window_name = "the other one".into();
        second.session_id = Some("def".into());
        second.recent_rank = Some(1);
        a.sessions[0].windows.push(second);
        a.rebuild();
        a.prefs.hide_asleep = true;
        a.refresh_hidden();
        a
    }

    #[test]
    fn a_row_is_not_hidden_while_the_pointer_is_over_the_list() {
        let mut a = sleepy();
        assert_eq!(a.hidden, HashSet::from(["def".to_string()]));
        let s = screen(&mut a, 40, 40);
        assert!(s.contains("fix the bug") && s.contains("1 asleep"), "{s}");
        assert!(!s.contains("the other one"), "{s}");
        // The person moves on to the other one, with the pointer over the list.
        a.hover = Some((5, 2, Instant::now()));
        assert!(a.hovering_recently());
        a.focus.window_index = Some("2".into());
        assert!(!a.settle_list());
        assert_eq!(a.hidden, HashSet::from(["def".to_string()]));
        // A list that would hide it waits too, in every view.
        let mut next = a.sessions.clone();
        next[0].windows[1].window_name = "renamed".into();
        a.on_msg(Msg::Active(Ok(next)));
        assert_eq!(a.convs[1].title, "the other one");
        a.hover = None;
        assert!(a.settle_list());
        assert_eq!(a.convs[1].title, "renamed");
        assert_eq!(a.hidden, HashSet::from(["abc".to_string()]));
    }

    /// `app()` with a finished child of the conversation on screen.
    fn with_finished() -> App {
        let mut a = sleepy();
        a.prefs.hide_asleep = false;
        let w = &mut a.sessions[0].windows;
        w[1].finished = Some(crate::common::finished::Finished {
            manager: w[0].session_id.clone().unwrap(),
            project: None,
        });
        a.rebuild();
        a.refresh_hidden();
        a
    }

    #[test]
    fn a_click_opens_the_finished_ones_and_closes_them_and_that_is_kept() {
        let mut a = with_finished();
        let y = |s: &str| s.lines().position(|l| l.contains("1 finished")).unwrap();
        let s = screen(&mut a, 40, 40);
        assert!(
            s.contains("▸ 1 finished") && !s.contains("the other one"),
            "{s}"
        );
        assert!(s.contains("1 LIVE"), "{s}");
        // Anywhere on the line.
        for x in [0, 20, 39] {
            assert!(matches!(a.hit_at(x, y(&s) as u16), Some(Hit::Item(_))));
        }
        let Some(Hit::Item(i)) = a.hit_at(20, y(&s) as u16) else {
            panic!("{s}");
        };
        let line = a.items()[i].clone();
        a.activate(&line);
        let s = screen(&mut a, 40, 40);
        assert!(
            s.contains("▾ 1 finished") && s.contains("the other one"),
            "{s}"
        );
        let kept = Prefs::from_json(&a.prefs.to_json().unwrap()).unwrap();
        assert_eq!(kept.finished_open, a.prefs.finished_open);
        assert_eq!(kept.finished_open.len(), 1);
        // Enter without a choice is for a row, and not for this line.
        a.sel_key = None;
        let items = a.items();
        let first = a.sel_index(&items).unwrap();
        assert!(matches!(items[first], Item::Conv { .. }));
        a.activate(&line);
        assert!(a.prefs.finished_open.is_empty());
        for w in [3, 9, 15] {
            screen(&mut a, w, 30);
        }
        // One whose children are gone is forgotten with the next click.
        a.prefs.finished_open.insert("long gone".into());
        a.activate(&line);
        assert_eq!(a.prefs.finished_open, kept.finished_open);
    }

    #[test]
    fn a_child_that_finishes_or_is_left_stays_while_the_pointer_is_over_the_list() {
        let mut a = with_finished();
        let done = a.sessions.clone();
        let mut before = done.clone();
        before[0].windows[1].finished = None;
        a.on_msg(Msg::Active(Ok(before)));
        screen(&mut a, 40, 40);
        a.hover = Some((5, 2, Instant::now()));
        a.on_msg(Msg::Active(Ok(done)));
        assert!(screen(&mut a, 40, 40).contains("the other one"));
        a.hover = None;
        assert!(a.settle_list());
        assert!(!screen(&mut a, 40, 40).contains("the other one"));
        // The one on the screen has its row, until another one is.
        a.focus.window_index = Some("2".into());
        assert!(a.settle_list());
        let s = screen(&mut a, 40, 40);
        assert!(
            s.contains("the other one") && !s.contains("finished"),
            "{s}"
        );
        a.focus.window_index = Some("1".into());
        assert!(a.settle_list());
        assert!(screen(&mut a, 40, 40).contains("▸ 1 finished"));
    }

    #[test]
    fn the_views_whose_rows_can_move_hold_a_refresh_under_the_pointer() {
        for (view, holds) in [
            (View::Recent, true),
            (View::Attention, true),
            (View::Live, false),
            (View::Projects, false),
        ] {
            let mut a = sleepy();
            a.prefs.hide_asleep = false;
            a.refresh_hidden();
            a.prefs.view = view;
            screen(&mut a, 40, 40);
            a.hover = Some((5, 2, Instant::now()));
            a.on_msg(Msg::Active(Ok(Vec::new())));
            assert_eq!(a.pending.is_some(), holds, "{view:?}");
            assert_eq!(a.convs.is_empty(), !holds, "{view:?}");
            a.hover = None;
            assert_eq!(a.settle_list(), holds, "{view:?}");
            assert!(a.convs.is_empty(), "{view:?}");
        }
    }

    #[test]
    fn r_and_z_draw_recent_and_hide_what_sleeps_and_the_line_shows_it_again() {
        let mut a = sleepy();
        a.prefs.hide_asleep = false;
        let first = &mut a.sessions[0].windows[0];
        first.status = Some(SessionStatus::Working);
        first.asleep = None;
        first.hideable = false;
        first.attention = 3;
        first.state_secs = Some(2400);
        first.recent_group = Some(0);
        a.sessions[0].windows[1].recent_group = Some(2);
        a.rebuild();
        a.on_key(KeyEvent::from(KeyCode::Char('r')));
        let s = screen(&mut a, 40, 40);
        let line = |s: &str, what: &str| s.lines().position(|l| l.contains(what));
        let at = |what| line(&s, what).unwrap_or_else(|| panic!("no {what}: {s}"));
        assert!(at(" ACTIVE") < at("fix the bug"), "{s}");
        assert!(at("fix the bug") < at("LAST 24 HOURS"), "{s}");
        assert!(at("LAST 24 HOURS") < at("the other one"), "{s}");
        let row = s.lines().nth(at("fix the bug")).unwrap();
        assert!(row.contains("now") && !row.contains("40m"), "{s}");
        a.on_key(KeyEvent::from(KeyCode::Char('z')));
        let s = screen(&mut a, 40, 40);
        assert_eq!(line(&s, "the other one"), None, "{s}");
        // Anywhere on the line. (Not through `click`, which hands the focus to the terminal.)
        let y = line(&s, "1 asleep").unwrap() as u16;
        let Some(Hit::Item(i)) = a.hit_at(20, y) else {
            panic!("{s}");
        };
        let item = a.items()[i].clone();
        a.activate(&item);
        assert!(screen(&mut a, 40, 40).contains("the other one"));
        let button = |a: &App, ctl| (0..40).any(|x| a.hit_at(x, 0) == Some(Hit::Ctl(ctl)));
        assert!(button(&a, Ctl::Recent) && button(&a, Ctl::HideAsleep));
    }

    #[test]
    fn the_quiet_line_shows_them_again_and_enter_never_lands_on_it_first() {
        let mut a = sleepy();
        let items = a.items();
        assert!(matches!(items[0], Item::Asleep(1)));
        let first = a.sel_index(&items).unwrap();
        assert!(matches!(items[first], Item::Conv { .. }));
        a.toggle_hide_asleep();
        assert!(a.hidden.is_empty());
        let s = screen(&mut a, 40, 40);
        assert!(s.contains("the other one") && !s.contains("asleep"), "{s}");
    }

    #[test]
    fn an_active_row_says_why_in_recent_and_the_details_say_all_of_it() {
        let mut a = app();
        let w = &mut a.sessions[0].windows[0];
        (w.recent_rank, w.recent_group) = (Some(0), Some(0));
        w.active_why = vec!["1 child working".into(), "wakes at 15:40".into()];
        a.rebuild();
        a.prefs.view = View::Recent;
        let row = |s: &str| {
            let at = s.lines().position(|l| l.contains("fix the")).unwrap();
            s.lines().nth(at + 1).unwrap().trim_end().to_string()
        };
        let s = screen(&mut a, 44, 40);
        assert!(row(&s).ends_with("· 1 child working"), "{s}");
        assert!(s.contains("Waits  1 child working · wakes at 15:40"), "{s}");
        let s = screen(&mut a, 22, 40);
        assert!(row(&s).contains("1 child working"), "{s}");
        for w in [3, 9, 15] {
            screen(&mut a, w, 30);
        }
        // The other view is about something else.
        a.prefs.view = View::Attention;
        let s = screen(&mut a, 44, 40);
        assert!(!row(&s).contains("child"), "{s}");
        // One that works, and any from an older dashboard.
        a.sessions[0].windows[0].active_why.clear();
        a.rebuild();
        a.prefs.view = View::Recent;
        let s = screen(&mut a, 44, 40);
        assert!(!s.contains("Waits") && !s.contains("child"), "{s}");
    }

    #[test]
    fn an_unsent_draft_marks_its_row_until_it_is_on_screen_and_the_details_say_why() {
        use crate::common::auto_sleep::KeptAwake;
        let mut a = app();
        let w = &mut a.sessions[0].windows[0];
        w.kept_awake = Some(KeptAwake {
            why: "unsent draft".into(),
            seen_ms: chrono::Utc::now().timestamp_millis() - 12 * 60_000,
            draft: true,
        });
        a.rebuild();
        let s = screen(&mut a, 40, 40);
        assert!(s.contains("Awake  unsent draft · seen 12m ago"), "{s}");
        assert!(
            !s.contains('❯'),
            "on screen: the draft is there to see\n{s}"
        );
        a.focus.window_index = Some("9".into());
        let s = screen(&mut a, 40, 40);
        let row = s.lines().find(|l| l.contains("fix the bug")).unwrap();
        assert!(row.contains("❯ "), "{s}");
        assert!(!s.contains("unsent draft"), "{s}");
        // A reply it owes goes first. A reason that is no draft leaves no mark.
        let owes = crate::common::reports::ConvMarks {
            mark: Some(crate::common::reports::MsgMark::Owes),
            ..Default::default()
        };
        a.sessions[0].windows[0].marks = Some(owes);
        a.rebuild();
        let s = screen(&mut a, 40, 40);
        assert!(s.contains("? ") && !s.contains('❯'), "{s}");
        let w = &mut a.sessions[0].windows[0];
        w.marks = None;
        w.kept_awake.as_mut().unwrap().draft = false;
        a.rebuild();
        assert!(!screen(&mut a, 40, 40).contains('❯'));
        // A long reason is wrapped, and a narrow split takes it.
        a.focus.window_index = Some("1".into());
        let why = "a Monitor is watching (the deploy of the staging server, and then the next)";
        a.sessions[0].windows[0].kept_awake.as_mut().unwrap().why = why.into();
        a.rebuild();
        a.prefs.details_h = 14;
        let s = screen(&mut a, 40, 50);
        assert!(
            s.contains("a Monitor is watching") && s.contains("seen 12m"),
            "{s}"
        );
        for w in [4, 12, 20] {
            screen(&mut a, w, 20);
        }
    }

    #[test]
    fn the_header_keeps_its_buttons_and_what_needs_you_in_a_narrow_split() {
        let mut a = sleepy();
        let mut asks = a.sessions[0].windows[0].clone();
        asks.window_index = "3".into();
        asks.status = Some(SessionStatus::PlanReview);
        asks.asleep = None;
        a.sessions[0].windows.extend(vec![asks; 8]);
        a.rebuild();
        let head = |a: &mut App, w| screen(a, w, 30).lines().next().unwrap().to_string();
        let wide = head(&mut a, 60);
        assert!(wide.contains("10 LIVE · 8 NEED YOU"), "{wide}");
        let narrow = head(&mut a, SIDEBAR_COLS);
        assert!(narrow.starts_with(" 8 NEED YOU "), "{narrow}");
        for button in [" Z ", " R ", " ! ", " P "] {
            assert!(narrow.contains(button), "{narrow}");
        }
        for w in [4, 12, 20] {
            head(&mut a, w);
        }
    }

    #[test]
    fn details_shows_the_column_and_project_lists_its_conversations() {
        let mut a = app();
        let card = |id: &str, title: &str, stage: &str, kind: &str, project: &str, note: Value| {
            serde_json::from_value(serde_json::json!({
                "id": id, "short_id": id, "title": title, "stage": stage, "kind": kind,
                "status": "Waiting", "attention": 2, "project_key": project,
                "stage_note": note,
            }))
            .unwrap()
        };
        a.board = Some(vec![
            card(
                "abc",
                "this one",
                "waiting",
                "live",
                "hive",
                "the creds".into(),
            ),
            card(
                "def",
                "parked sibling",
                "later",
                "frozen",
                "hive",
                Value::Null,
            ),
            card("zzz", "elsewhere", "now", "live", "other", Value::Null),
        ]);
        let s = screen(&mut a, 40, 40);
        assert!(s.contains("Column Waiting"), "{s}");
        assert!(s.contains("the creds"), "{s}");
        assert!(s.contains("Project · hive"), "{s}");
        assert!(s.contains("LATER 1"), "{s}");
        assert!(s.contains("parked sibling"), "{s}");
        assert!(s.contains("frozen"), "{s}");
        assert!(!s.contains("elsewhere"), "{s}");
    }

    #[test]
    fn a_nested_task_child_says_which_project_it_works_in() {
        let mut a = app();
        a.prefs.view = View::Live;
        a.convs.push(a.convs[0].clone());
        a.convs[0].session_id = Some("mgr".into());
        let kid = &mut a.convs[1];
        kid.session_id = Some("kid".into());
        kid.title = "NAS".into();
        kid.place.emoji = "N".into();
        kid.place.label = "net".into();
        kid.place.branch = None;
        kid.marks = Some(crate::common::reports::ConvMarks {
            mode: Some(crate::common::modes::Mode::Task),
            reports_to: Some("mgr".into()),
            ..Default::default()
        });
        let s = screen(&mut a, 40, 40);
        assert!(s.contains("↳ ⚑ N net · NAS"), "{s}");
        // On its own it sits under its project's heading: the title is enough.
        a.convs[1].marks.as_mut().unwrap().reports_to = None;
        let s = screen(&mut a, 40, 40);
        assert!(s.contains("⚑ NAS") && !s.contains("net · NAS"), "{s}");
    }

    #[test]
    fn a_waiting_manager_is_drawn_in_place_with_the_hourglass_and_what_it_waits_for() {
        let mut a = app();
        a.prefs.view = View::Live;
        a.frozen = vec![
            serde_json::from_value(serde_json::json!({
                "key": "mgr", "session_name": "🐝 hive", "window_label": "Orchestrator",
                "note": "Waiting: hive/a", "relative": "5m ago",
                "marks": { "mode": "orchestrator", "waiting": "any", "mark": "waiting_reply" },
            }))
            .unwrap(),
            serde_json::from_value(serde_json::json!({
                "key": "hand", "session_name": "🐝 hive", "window_label": "w",
                "note": "parked by hand", "relative": "4d ago",
            }))
            .unwrap(),
        ];
        let s = screen(&mut a, 40, 40);
        let lines: Vec<&str> = s.lines().collect();
        let row = lines
            .iter()
            .position(|l| l.contains("Orchestrator"))
            .unwrap_or_else(|| panic!("{s}"));
        // In the Live list, above the Frozen fold, which counts only the other one.
        let fold = lines.iter().position(|l| l.contains("FROZEN")).unwrap();
        assert!(row < fold, "{s}");
        assert!(lines[fold].contains('1'), "{s}");
        assert!(lines[row].contains("◆ ⧗ Orchestrator"), "{s}");
        assert_eq!(lines[row].matches('⧗').count(), 1, "{s}");
        assert!(!lines[row].contains("💤"), "{s}");
        assert!(lines[row + 1].contains("Waiting: hive/a"), "{s}");
    }

    #[test]
    fn a_waiting_row_names_its_branch_keeps_other_marks_and_never_repeats_its_name() {
        let mut a = app();
        a.prefs.view = View::Live;
        a.frozen = vec![
            // Coupled worktree, owes a reply, no note: one line, `?` kept.
            serde_json::from_value(serde_json::json!({
                "key": "m1", "session_name": "🐝 [hive] feat", "window_label": "Lead",
                "note": "", "relative": "5m ago",
                "marks": { "waiting": "all", "mark": "owes", "owed": 1 },
            }))
            .unwrap(),
            // No window name: the session stands in, the question is the reason.
            serde_json::from_value(serde_json::json!({
                "key": "m2", "session_name": "📁 other", "window_label": "",
                "note": "Waiting: x", "relative": "1m ago",
                "marks": { "waiting": "reply", "mark": "waiting_reply",
                           "waiting_for": "v1 API?" },
            }))
            .unwrap(),
        ];
        let s = screen(&mut a, 40, 60);
        let lines: Vec<&str> = s.lines().collect();
        let row = lines.iter().position(|l| l.contains("⧗ ⎇ feat")).unwrap();
        assert!(lines[row].contains('?'), "{s}");
        assert!(!lines[row + 1].contains("Lead"), "{s}");
        assert!(!lines[row + 1].contains("feat"), "{s}");
        let row = lines
            .iter()
            .position(|l| l.contains("⧗") && l.contains("other"))
            .unwrap_or_else(|| panic!("{s}"));
        assert!(lines[row + 1].contains("v1 API?"), "{s}");
        for w in [4, 12, 20] {
            screen(&mut a, w, 20);
        }
    }

    #[test]
    fn a_nested_waiting_manager_keeps_its_name() {
        let mut a = app();
        a.prefs.view = View::Live;
        a.frozen = vec![serde_json::from_value(serde_json::json!({
            "key": "mid", "session_name": "🐝 [hive] mid", "window_label": "Mid manager",
            "note": "Waiting: hive/leaf", "relative": "5m ago",
            "marks": { "waiting": "any", "mark": "waiting_reply", "reports_to": "abc" },
        }))
        .unwrap()];
        let s = screen(&mut a, 40, 40);
        let lines: Vec<&str> = s.lines().collect();
        let row = lines
            .iter()
            .position(|l| l.contains("↳ ⧗ Mid manager"))
            .unwrap_or_else(|| panic!("{s}"));
        assert!(lines[row + 1].contains("Waiting: hive/leaf"), "{s}");
    }

    #[test]
    fn marks_from_a_newer_server_with_an_unknown_wait_still_load() {
        let m: crate::common::reports::ConvMarks =
            serde_json::from_value(serde_json::json!({ "waiting": "someday", "children": 2 }))
                .unwrap();
        assert_eq!(m.waiting, None);
        assert_eq!(m.children, 2);
    }

    #[test]
    fn draws_list_and_all_three_panes() {
        let mut a = app();
        let s = screen(&mut a, 40, 40);
        assert!(s.contains("1 LIVE"), "{s}");
        assert!(s.contains("fix the bug"));
        assert!(s.contains("Details"));
        assert!(s.contains("Notes"));
        assert!(s.contains("Todos"));
        assert!(s.contains("write the docs"));
    }

    // Every row the draw records as clickable must be a row that exists.
    #[test]
    fn hit_map_matches_the_screen() {
        let mut a = app();
        screen(&mut a, 40, 40);
        assert_eq!(a.hits.len(), 40);
        let todo_row = a
            .hits
            .iter()
            .position(|r| {
                r.iter()
                    .any(|(_, _, h)| matches!(h, Hit::Todo(0, TodoBtn::Go)))
            })
            .expect("the todo's start button is clickable");
        assert_eq!(
            a.hit_at(39, todo_row as u16),
            Some(Hit::Todo(0, TodoBtn::Go))
        );
        assert_eq!(
            a.hit_at(1, todo_row as u16),
            Some(Hit::Todo(0, TodoBtn::Check))
        );
    }

    #[test]
    fn dialog_draws_over_everything_and_owns_its_clicks() {
        let mut a = app();
        a.open_dialog(0);
        let d = a.dialog.as_mut().unwrap();
        d.project = Some(Some("hive".into()));
        d.wt_open = true;
        d.branch.set("docs");
        let s = screen(&mut a, 40, 40);
        assert!(s.contains("Start todo"), "{s}");
        assert!(s.contains("New worktree"));
        assert!(s.contains("Project hive"));
        assert!(s.contains("branch: docs"));
        // The focused conversation is idle, so "send" is offered with its title.
        assert!(s.contains("fix the bug"));
        let create = a
            .hits
            .iter()
            .any(|r| r.iter().any(|(_, _, h)| *h == Hit::Dlg(DlgHit::Create)));
        assert!(create);
    }

    /// Open the selector on the focused conversation by clicking its Mode line.
    fn open_by_click(a: &mut App, w: u16, h: u16) {
        screen(a, w, h);
        let (x, y) = spot(a, &Hit::Mode("abc".into()));
        a.click(x, y);
        let p = a.mode_picker.as_mut().expect("opened");
        assert_eq!(p.picker.id, "abc");
        // As if the double-click window had passed.
        p.at -= DOUBLE_CLICK;
        screen(a, w, h);
    }

    fn spot(a: &App, hit: &Hit) -> (u16, u16) {
        a.hits
            .iter()
            .enumerate()
            .find_map(|(y, r)| r.iter().find(|s| s.2 == *hit).map(|s| (s.0, y as u16)))
            .unwrap_or_else(|| panic!("{hit:?} is not on screen"))
    }

    /// An app whose requests can be read back: `set_mode` posts to a local listener.
    fn app_with_server() -> (App, std::net::TcpListener) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut a = app();
        let (tx, _rx) = mpsc::channel();
        a.api = Api::new(l.local_addr().unwrap().port(), tx);
        (a, l)
    }

    /// The next `POST /api/mode`'s body.
    fn posted_mode(l: &std::net::TcpListener) -> Value {
        use std::io::{Read, Write};
        // Bounded: a request that never comes must fail the test, not hang it.
        l.set_nonblocking(true).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        let mut s = loop {
            match l.accept() {
                Ok((s, _)) => break s,
                Err(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(10)),
                Err(e) => panic!("no POST /api/mode: {e}"),
            }
        };
        s.set_nonblocking(false).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut got = String::new();
        let mut buf = [0; 1024];
        while !got.ends_with('}') {
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "{got}");
            got.push_str(std::str::from_utf8(&buf[..n]).unwrap());
        }
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}");
        assert!(got.starts_with("POST /api/mode "), "{got}");
        serde_json::from_str(got.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    }

    #[test]
    fn a_click_on_the_mode_line_opens_the_selector_and_a_click_picks() {
        let (mut a, l) = app_with_server();
        open_by_click(&mut a, 40, 40);
        let s = screen(&mut a, 40, 40);
        for m in crate::common::modes::CHOICES {
            assert!(s.contains(crate::common::modes::label(m)), "{s}");
        }
        assert!(!s.contains("Task"), "{s}");
        // The client moves on and the conversation leaves the list: the mode still
        // goes to the one the selector was opened on.
        a.focus.window_index = Some("9".into());
        a.convs[0].session_id = Some("other".into());
        screen(&mut a, 40, 40);
        let (x, y) = spot(&a, &Hit::ModeOption(4));
        a.click(x, y);
        assert!(a.mode_picker.is_none());
        let body = posted_mode(&l);
        assert_eq!(body, serde_json::json!({ "id": "abc", "mode": "ship" }));
    }

    #[test]
    fn the_mode_selector_owns_input_and_cancels_without_setting_anything() {
        let (mut a, l) = app_with_server();
        l.set_nonblocking(true).unwrap();
        // The second click of a double click does not choose.
        screen(&mut a, 40, 40);
        let (x, y) = spot(&a, &Hit::Mode("abc".into()));
        a.click(x, y);
        screen(&mut a, 40, 40);
        let (x, y) = spot(&a, &Hit::ModeOption(1));
        a.mode_picker.as_mut().unwrap().at = Instant::now();
        a.click(x, y);
        assert!(a.mode_picker.is_some());
        // Its border is not a choice, `q` closes it and not the sidebar, and a click
        // outside only closes it.
        a.mode_picker.as_mut().unwrap().at -= DOUBLE_CLICK;
        let (x, y) = spot(&a, &Hit::ModeBox);
        a.click(x, y);
        assert!(a.mode_picker.is_some());
        a.on_key(KeyCode::Char('q').into());
        assert!(a.mode_picker.is_none() && !a.quit);
        open_by_click(&mut a, 40, 40);
        a.click(0, 0);
        assert!(a.mode_picker.is_none());
        open_by_click(&mut a, 40, 40);
        a.on_key(KeyCode::Esc.into());
        assert!(a.mode_picker.is_none());
        std::thread::sleep(Duration::from_millis(100));
        assert!(l.accept().is_err(), "nothing was posted");
    }

    #[test]
    fn the_keyboard_opens_the_selector_on_the_selected_row_and_picks() {
        let (mut a, l) = app_with_server();
        a.on_key(KeyCode::Char('o').into());
        let p = a.mode_picker.as_ref().unwrap();
        assert!(!p.by_click);
        a.on_key(KeyCode::Down.into());
        a.on_key(KeyCode::Enter.into());
        let body = posted_mode(&l);
        assert_eq!(
            body,
            serde_json::json!({ "id": "abc", "mode": "orchestrator" })
        );
    }

    /// The icon stays where it is and goes dim; Details and the selector say it in words.
    #[test]
    fn a_mode_claude_was_not_told_of_is_dimmed_and_named() {
        use ratatui::style::Modifier;
        let mut a = app();
        // (mode, untold) → the row's icon, dimmed or not, and the Details line.
        for (mode, untold, icon, dimmed, line) in [
            (Some(Mode::Ship), None, "⇡", false, "Mode ⇡ ship [change]"),
            (
                Some(Mode::Orchestrator),
                Some(Mode::Orchestrator),
                "◆",
                true,
                "Mode ◆ orchestrator · not told yet",
            ),
            (
                None,
                Some(Mode::Orchestrator),
                "◆",
                true,
                "Mode ◆ orchestrator off · not told yet",
            ),
            (
                None,
                Some(Mode::Ship),
                "⇡",
                true,
                "Mode ⇡ ship off · not told yet [change]",
            ),
        ] {
            a.convs[0].marks = Some(crate::common::reports::ConvMarks {
                mode,
                mode_untold: untold,
                ..Default::default()
            });
            let mut term = Terminal::new(TestBackend::new(40, 40)).unwrap();
            term.draw(|f| a.draw(f)).unwrap();
            let buf = term.backend().buffer();
            let text = |y| (0..40).map(|x| buf[(x, y)].symbol()).collect::<String>();
            let row = (0..40).find(|y| text(*y).contains("fix the bug")).unwrap();
            assert!(text(row).contains(&format!("{icon} fix the bug")));
            let cell = (0..40).find(|x| buf[(*x, row)].symbol() == icon).unwrap();
            let is_dim = buf[(cell, row)].modifier.contains(Modifier::DIM);
            assert_eq!(is_dim, dimmed, "{line}");
            let all = (0..40).map(text).collect::<Vec<_>>().join("\n");
            assert!(all.contains(line), "{line}: {all}");
            // `[change]` is whole or not there.
            assert_eq!(all.contains("[ch"), line.contains("[change]"), "{all}");
        }
        a.open_mode_picker("abc".into(), false);
        let s = screen(&mut a, 40, 40);
        let none = s.lines().find(|l| l.contains("1   None")).unwrap();
        assert!(none.contains("not told yet"), "{s}");
    }

    #[test]
    fn a_task_child_shows_task_and_can_leave_it() {
        let mut a = app();
        a.convs[0].marks = Some(crate::common::reports::ConvMarks {
            mode: Some(Mode::Task),
            ..Default::default()
        });
        open_by_click(&mut a, 40, 40);
        let s = screen(&mut a, 40, 40);
        let line = s.lines().find(|l| l.contains("6 ⚑ Task")).unwrap();
        assert!(line.contains('✓'), "{s}");
        let p = &a.mode_picker.as_ref().unwrap().picker;
        assert_eq!(p.pick(0), Picked::Set(None));
        // The mark follows a change made elsewhere.
        a.convs[0].marks.as_mut().unwrap().mode = Some(Mode::Ship);
        let s = screen(&mut a, 40, 40);
        let line = s.lines().find(|l| l.contains("⇡ Ship")).unwrap();
        assert!(line.contains('✓'), "{s}");
    }

    #[test]
    fn a_waiting_managers_mode_can_be_chosen_from_its_row() {
        let mut a = app();
        a.frozen = vec![serde_json::from_value(serde_json::json!({
            "key": "mgr", "session_name": "🐝 hive", "window_label": "Lead",
            "note": "Waiting: hive/a", "relative": "5m ago",
            "marks": { "mode": "orchestrator", "mode_untold": "orchestrator", "waiting": "any" },
        }))
        .unwrap()];
        let items = a.items();
        let at = items.iter().position(|i| matches!(i, Item::Frozen { .. }));
        a.select(&items, at.unwrap());
        a.on_key(KeyCode::Char('o').into());
        assert_eq!(a.mode_picker.as_ref().unwrap().picker.id, "mgr");
        let s = screen(&mut a, 40, 40);
        let line = s.lines().find(|l| l.contains("2 ◆ Orchestrator")).unwrap();
        assert!(s.contains("Mode · Lead") && line.contains('✓'), "{s}");
        assert!(line.contains("not told yet"), "{s}");
    }

    #[test]
    fn another_machines_mode_is_refused_before_the_selector_opens() {
        let mut a = app();
        a.convs[0].host = Some("pc".into());
        a.open_mode_picker("abc".into(), true);
        assert!(a.mode_picker.is_none());
        assert!(a.flash.unwrap().0.contains("runs on pc, not here"));
    }

    #[test]
    fn todo_lines_map_done_items_newest_first() {
        let mut a = app();
        a.todos = Some(Todos {
            todos: vec!["a".into()],
            done: vec!["old".into(), "new".into()],
        });
        a.prefs.done_open = true;
        assert_eq!(a.todo_lines(), 1 + 1 + 1 + 2);
        assert_eq!(a.todo_line(0), TodoLine::Add);
        assert_eq!(a.todo_line(1), TodoLine::Item(0));
        assert_eq!(a.todo_line(2), TodoLine::DoneToggle);
        // Displayed newest first, but the index is the server's.
        assert_eq!(a.todo_line(3), TodoLine::Done(1));
        assert_eq!(a.todo_line(4), TodoLine::Done(0));
    }

    #[test]
    fn tiny_and_narrow_terminals_do_not_panic() {
        for (w, h) in [(4, 3), (12, 8), (40, 5), (200, 60)] {
            let mut a = app();
            a.open_dialog(0);
            screen(&mut a, w, h);
            a.dialog = None;
            screen(&mut a, w, h);
            a.open_mode_picker("abc".into(), false);
            screen(&mut a, w, h);
        }
    }

    /// The colour of the first cell of `needle` on screen.
    fn colour_of(a: &mut App, needle: &str) -> ratatui::style::Color {
        let (w, h) = (40, 40);
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| a.draw(f)).unwrap();
        let buf = term.backend().buffer().clone();
        for y in 0..h {
            let row: Vec<&str> = (0..w).map(|x| buf[(x, y)].symbol()).collect();
            if let Some(x) = (0..row.len()).find(|&x| row[x..].concat().starts_with(needle)) {
                return buf[(x as u16, y)].fg;
            }
        }
        panic!("{needle:?} is not on screen");
    }

    #[test]
    fn the_age_is_yellow_when_the_cache_is_expiring_and_red_once_cold() {
        use crate::common::cache_warmth::CacheInfo;
        use crate::ipc::messages::SessionStatus;
        let mut a = app();
        let t = a.theme;
        let now = chrono::Utc::now();
        let in_mins = |m: i64| {
            Some(CacheInfo {
                expires_ms: (now + chrono::Duration::minutes(m)).timestamp_millis(),
                ttl_secs: 3600,
                tokens: 190_000,
            })
        };
        a.sessions[0].windows[0].last_activity =
            Some((now - chrono::Duration::hours(7)).to_rfc3339());
        a.prefs.frozen_open = true;
        a.frozen = vec![FrozenItem {
            key: "k".into(),
            session_name: "🐝 hive".into(),
            window_label: "w".into(),
            note: "parked".into(),
            relative: "9d ago".into(),
            cache: None,
            marks: None,
            host: None,
        }];
        assert!(
            !screen(&mut a, 40, 40).contains("Cache  "),
            "unknown: no line"
        );
        for (cache, want) in [
            (None, t.faint),
            (in_mins(30), t.faint),
            (in_mins(5), t.attention),
            (in_mins(-1), t.busy),
        ] {
            a.sessions[0].windows[0].cache = cache;
            a.frozen[0].cache = cache;
            a.rebuild();
            assert_eq!(colour_of(&mut a, "7h"), want, "{cache:?}");
            assert_eq!(colour_of(&mut a, "9d"), want, "frozen {cache:?}");
            if cache == in_mins(5) {
                let s = screen(&mut a, 40, 40);
                assert!(s.contains("Cache  warm, 5m left"), "{s}");
            }
        }
        let s = screen(&mut a, 40, 40);
        assert!(s.contains("Cache  cold · 190k tokens to rewrite"), "{s}");

        // A working row's number is time in state: cold or not, it keeps its colour.
        let w = &mut a.sessions[0].windows[0];
        w.status = Some(SessionStatus::Working);
        w.attention = 3;
        w.state_secs = Some(7 * 3600);
        a.rebuild();
        assert_eq!(colour_of(&mut a, "7h"), t.faint);

        // In a skipped session too, whose tier the server leaves at idle.
        let w = &mut a.sessions[0].windows[0];
        w.attention = 2;
        a.rebuild();
        assert_eq!(colour_of(&mut a, "7h"), t.faint);
    }

    #[test]
    fn keyboard_moves_between_selectable_rows_and_panes() {
        let mut a = app();
        a.prefs.frozen_open = true;
        a.frozen = vec![FrozenItem {
            key: "k".into(),
            session_name: "🐝 hive".into(),
            window_label: "w".into(),
            note: "parked".into(),
            relative: "2d ago".into(),
            cache: None,
            marks: None,
            host: None,
        }];
        screen(&mut a, 40, 40);
        let items = a.items();
        let first = a.sel_index(&items).unwrap();
        assert!(matches!(items[first], Item::Conv { .. }));
        a.move_sel(true);
        let items = a.items();
        assert!(matches!(
            items[a.sel_index(&items).unwrap()],
            Item::Section {
                sect: Sect::Frozen,
                ..
            }
        ));
        a.next_pane();
        assert_eq!(a.key_focus, KeyFocus::Notes);
        a.next_pane();
        assert_eq!(a.key_focus, KeyFocus::Todos);
        a.next_pane();
        assert_eq!(a.key_focus, KeyFocus::List);
    }

    #[test]
    fn an_open_sidebar_restarts_only_for_a_newer_binary_that_has_settled() {
        use std::time::{Duration, SystemTime};
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let later = |s: u64| t0 + Duration::from_secs(s);
        assert!(
            !binary_replaced(Some(t0), Some(t0), later(100)),
            "same file"
        );
        assert!(binary_replaced(Some(t0), Some(later(10)), later(20)));
        assert!(
            !binary_replaced(Some(t0), Some(later(10)), later(11)),
            "still being written"
        );
        assert!(!binary_replaced(None, Some(later(10)), later(20)));
        assert!(
            !binary_replaced(Some(t0), None, later(20)),
            "gone: keep running"
        );
    }
}
