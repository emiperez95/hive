//! Drawing. Every draw also records what is clickable where (`App::hits`), so
//! mouse handling never re-derives the layout.

use crate::common::cache_warmth::Warmth;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::model::{self, Conv, Item, Sect, View};
use super::theme::Theme;
use super::{App, Ctl, DlgHit, Hit, KeyFocus, Pane, TodoBtn, TodoLine};
use crate::cli::conversations::fit_cells;
use crate::common::registry::Stage;
use crate::ipc::messages::SessionStatus;
use crate::serve::web_types::BoardCard;

/// The list never shrinks below this many rows: it is the reason the panel
/// exists, and a pane dragged over it would hide the thing you switch with.
const LIST_MIN: u16 = 6;

/// Lines plus, per line, the clickable spans on it.
#[derive(Default)]
struct Out {
    lines: Vec<Line<'static>>,
    hits: Vec<Vec<(u16, u16, Hit)>>,
}

impl Out {
    fn push(&mut self, line: Line<'static>, hits: Vec<(u16, u16, Hit)>) {
        self.lines.push(line);
        self.hits.push(hits);
    }
}

/// Split the rows below the header between the list and the panes: each pane
/// gets its header plus its body height (0 when collapsed), shrinking the
/// tallest bodies first until the list keeps [`LIST_MIN`] rows.
pub(crate) fn layout(height: u16, panes: &[(bool, u16)]) -> (u16, Vec<u16>) {
    let avail = height.saturating_sub(1);
    let heads = panes.len() as u16;
    let mut bodies: Vec<u16> = panes
        .iter()
        .map(|&(collapsed, want)| if collapsed { 0 } else { want.max(1) })
        .collect();
    while heads + bodies.iter().sum::<u16>() + LIST_MIN > avail {
        match bodies.iter_mut().filter(|b| **b > 1).max_by_key(|b| **b) {
            Some(b) => *b -= 1,
            None => break,
        }
    }
    (
        avail.saturating_sub(heads + bodies.iter().sum::<u16>()),
        bodies,
    )
}

impl Theme {
    /// The web's `statusInfo` colours: blocked orange, idle green, a workflow
    /// blue, anything else busy red. Gray without a Claude: a sleeping conversation has none.
    fn state(&self, st: &Option<SessionStatus>) -> Color {
        match st {
            Some(s) if s.blocks_human() => self.attention,
            Some(SessionStatus::Waiting) => self.idle,
            Some(SessionStatus::RunningWorkflow { .. }) => self.primary,
            Some(_) => self.busy,
            None => self.faint,
        }
    }

    fn dim(&self) -> Style {
        Style::new().fg(self.faint)
    }

    /// Group, tier, section and project headings: small, bold, uppercase —
    /// labels, not rows, so they never compete with the cards under them.
    fn label(&self) -> Style {
        Style::new().fg(self.muted).add_modifier(Modifier::BOLD)
    }
}

/// The state mark of a row. A ring where no Claude is known to run, so that a gray dot only
/// means asleep.
pub(super) fn dot(c: &model::Conv) -> &'static str {
    match c.status.is_some() || c.asleep {
        true => "● ",
        false => "○ ",
    }
}

const TIERS: [&str; 4] = ["NEEDS YOU", "READY FOR REVIEW", "IDLE", "WORKING"];

/// `place · why` for a second line of `room` cells. The reason is what the line is read for, so
/// the place is cut for it, and goes when nothing readable of it would be left. A reason that is
/// too long for the line leaves a third of it to the place, and is for the caller to cut.
fn place_and_why(place: &str, why: Option<&str>, room: usize) -> String {
    const LEAST: usize = 6;
    let Some(why) = why else {
        return place.to_string();
    };
    let left = match width(why) > room {
        true => room / 3,
        false => room.saturating_sub(width(why) + 3),
    };
    match width(place) <= left || left >= LEAST {
        true => format!("{} · {why}", fit_cells(place, left).trim_end()),
        false => why.to_string(),
    }
}

/// `⎇ branch ` ahead of a coupled FROZEN row's note, cut so the note keeps at
/// least half the room: the branch says which worktree, the note says why it
/// is parked. (A live coupled row shows the branch alone.)
fn branch_tag(branch: Option<&str>, room: usize) -> String {
    let Some(b) = branch else {
        return String::new();
    };
    let tag = format!("⎇ {b}");
    let cap = (room / 2).saturating_sub(1);
    if cap < 3 {
        return String::new();
    }
    let cut = if width(&tag) > cap {
        fit_cells(&tag, cap).trim_end().to_string()
    } else {
        tag
    };
    format!("{cut} ")
}

/// What goes before a row's title: `↳ ` for a spawned child (the tree), then the
/// mode's icon — `◆` orchestrator, `❖` coordinator, `✎` discuss (magenta), `⇡` ship
/// (blue), `⚑` task (dim). Dimmed while Claude has not been told of the mode, or that it
/// is off. Nothing for a plain row.
fn lead_marks(
    tree: u8,
    marks: Option<&crate::common::reports::ConvMarks>,
    card: Style,
    t: &super::theme::Theme,
) -> Vec<Span<'static>> {
    use crate::common::modes::Mode;
    let mut v = Vec::new();
    if tree > 0 {
        v.push(Span::styled("↳ ", card.fg(t.faint)));
    }
    let untold = marks.and_then(|m| m.mode_untold);
    if let Some(m) = untold.or(marks.and_then(|m| m.mode)) {
        let fg = match m {
            Mode::Ship => t.primary,
            Mode::Discuss => ratatui::style::Color::Magenta,
            Mode::Orchestrator | Mode::Coordinator => t.text,
            Mode::Task => t.faint,
        };
        let mut style = card.fg(fg);
        if untold.is_some() {
            style = style.add_modifier(Modifier::DIM);
        }
        v.push(Span::styled(format!("{} ", m.icon()), style));
    }
    v
}

/// The message column, two cells before the age: `?` owes a reply (yellow), `✉`
/// unread, `⧗` frozen by its own wait (dim); blank otherwise. A live row without one may show
/// `❯` there, an unsent draft.
fn msg_mark(
    marks: Option<&crate::common::reports::ConvMarks>,
    card: Style,
    t: &super::theme::Theme,
) -> Span<'static> {
    use crate::common::reports::MsgMark;
    match marks.and_then(|m| m.mark) {
        Some(m) => {
            let fg = match m {
                MsgMark::Owes => t.attention,
                MsgMark::Unread => t.text,
                MsgMark::Waiting => t.faint,
            };
            Span::styled(format!("{} ", m.glyph()), card.fg(fg))
        }
        None => Span::styled("  ", card),
    }
}

fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

impl App {
    pub(crate) fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        let (w, h) = (area.width as usize, area.height);
        self.hits = vec![Vec::new(); h as usize];

        let has_conv = self.focused_conv().is_some();
        let mut panes = vec![(Pane::Details, self.prefs.details_collapsed || !has_conv)];
        if has_conv {
            panes.push((Pane::Project, self.prefs.project_collapsed));
            panes.push((Pane::Notes, self.prefs.notes_collapsed));
        }
        if self.todos_session.is_some() {
            panes.push((Pane::Todos, self.prefs.todos_collapsed));
        }
        let spec: Vec<(bool, u16)> = panes
            .iter()
            .map(|&(p, c)| (c, self.prefs.height(p)))
            .collect();
        let (list_h, bodies) = layout(h, &spec);
        self.list_rows = list_h as usize;
        self.pane_max = h.saturating_sub(1 + panes.len() as u16 + LIST_MIN).max(1);

        self.draw_header(f, Rect::new(area.x, area.y, area.width, 1.min(h)));
        self.draw_list(f, Rect::new(area.x, area.y + 1, area.width, list_h));

        let mut y = 1 + list_h;
        for (i, &(pane, _)) in panes.iter().enumerate() {
            if y >= h {
                break;
            }
            self.draw_pane_head(f, pane, Rect::new(area.x, area.y + y, area.width, 1));
            let body = Rect::new(area.x, area.y + y + 1, area.width, bodies[i].min(h - y - 1));
            if body.height > 0 {
                match pane {
                    Pane::Details => self.draw_details(f, body),
                    Pane::Project => self.draw_project(f, body),
                    Pane::Notes => self.draw_notes(f, body),
                    Pane::Todos => self.draw_todos(f, body),
                }
            }
            y += 1 + bodies[i];
        }

        if self.dialog.is_some() {
            self.draw_dialog(f, area, w);
        }
        self.draw_mode_picker(f, area);
    }

    /// Copy region hits into the screen-row map.
    fn place_hits(&mut self, top: u16, rows: Vec<Vec<(u16, u16, Hit)>>) {
        for (i, row) in rows.into_iter().enumerate() {
            if let Some(slot) = self.hits.get_mut(top as usize + i) {
                *slot = row;
            }
        }
    }

    fn draw_header(&mut self, f: &mut Frame, r: Rect) {
        if r.height == 0 {
            return;
        }
        let w = r.width;
        let live: Vec<_> = self
            .convs
            .iter()
            .filter(|c| !c.skipped && c.window_index.is_some() && !c.folds())
            .collect();
        let need = live.iter().filter(|c| c.blocks()).count();
        // `@pc ✗`: a machine listed here is not answering; its rows are as last seen.
        let down = |title: String| {
            let down = self.focus.remotes_down.iter();
            down.fold(title, |t, name| format!("{t} · @{name} ✗"))
        };
        // In the order they are tried: a narrow split has no room for both counts.
        let titles = if self.prefs.view == View::Projects {
            vec![down("PROJECTS".to_string())]
        } else if need > 0 {
            vec![
                down(format!("{} LIVE · {need} NEED YOU", live.len())),
                down(format!("{need} NEED YOU")),
            ]
        } else {
            vec![down(format!("{} LIVE", live.len()))]
        };

        // Right to left: mute, the views, sleeping, archived. Archived is the
        // leftmost so it's the only one that moves when it appears — the view
        // toggles are the way back and must stay put (same rule as the web).
        let t = self.theme;
        let on = |b: bool| {
            if b {
                Style::new()
                    .fg(t.primary)
                    .bg(t.current)
                    .add_modifier(Modifier::BOLD)
            } else {
                t.dim()
            }
        };
        let view = self.prefs.view;
        let mut ctls: Vec<(String, Style, Ctl)> = vec![
            (
                if self.focus.global_mute {
                    "🔕"
                } else {
                    "🔔"
                }
                .into(),
                if self.focus.global_mute {
                    Style::new().fg(t.busy)
                } else {
                    Style::new()
                },
                Ctl::Mute,
            ),
            (" P ".into(), on(view == View::Projects), Ctl::Projects),
            (" ! ".into(), on(view == View::Attention), Ctl::Attention),
            (" R ".into(), on(view == View::Recent), Ctl::Recent),
            (" Z ".into(), on(self.prefs.hide_asleep), Ctl::HideAsleep),
        ];
        if view == View::Projects {
            ctls.push((" A ".into(), on(self.prefs.show_archived), Ctl::Archived));
        }
        let mut x = w;
        let mut placed = Vec::new();
        let mut hits = Vec::new();
        for (label, style, ctl) in ctls {
            let cw = width(&label) as u16;
            x = x.saturating_sub(cw + 1);
            hits.push((x, x + cw, Hit::Ctl(ctl)));
            placed.push((x, label, style));
        }
        placed.reverse();
        // No bee here: it read as part of the first project when that one is hive.
        let room = (x as usize).saturating_sub(1);
        let title = titles
            .iter()
            .find(|t| width(t) < room)
            .or(titles.last())
            .map_or("", String::as_str);
        let left = fit_cells(&format!(" {title}"), room);
        let mut spans = vec![Span::styled(
            left,
            Style::new().fg(t.text).add_modifier(Modifier::BOLD),
        )];
        let mut cur = x.saturating_sub(1) as usize;
        cur = cur.max(spans[0].width());
        for (px, label, style) in placed {
            if (px as usize) > cur {
                spans.push(Span::raw(" ".repeat(px as usize - cur)));
            }
            cur = px as usize + width(&label);
            spans.push(Span::styled(label, style));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), r);
        self.place_hits(r.y, vec![hits]);
    }

    fn draw_list(&mut self, f: &mut Frame, r: Rect) {
        if r.height == 0 {
            return;
        }
        let w = r.width as usize;
        let items = self.items();
        let sel = self.sel_index(&items);
        let hover_row = self.hover.map(|(_, y, _)| y);
        let mut out = Out::default();

        if let Some(e) = self
            .error
            .clone()
            .or_else(|| self.flash.as_ref().map(|f| f.0.clone()))
        {
            out.push(
                Line::styled(format!(" {e}"), Style::new().fg(self.theme.busy)),
                vec![],
            );
        }
        let mut sel_lines = (0, 0);
        for (i, item) in items.iter().enumerate() {
            let first = out.lines.len();
            let selected = Some(i) == sel && self.key_focus == KeyFocus::List && !self.overlaid();
            let row_y = |n: usize| r.y as usize + n.saturating_sub(self.list_scroll);
            let hovered = hover_row.is_some_and(|y| y as usize == row_y(first));
            self.render_item(&mut out, i, item, selected, hovered, w);
            if Some(i) == sel {
                sel_lines = (first, out.lines.len());
            }
        }

        // Keep a keyboard-moved selection on screen; leave the pointer alone.
        let rows = r.height as usize;
        if self.follow_sel {
            let (a, b) = sel_lines;
            if a < self.list_scroll {
                self.list_scroll = a.saturating_sub(1);
            } else if b > self.list_scroll + rows {
                self.list_scroll = b - rows;
            }
            self.follow_sel = false;
        }
        self.list_scroll = self.list_scroll.min(out.lines.len().saturating_sub(rows));
        let scroll = self.list_scroll;
        let hits: Vec<_> = out.hits.into_iter().skip(scroll).take(rows).collect();
        f.render_widget(Paragraph::new(out.lines).scroll((scroll as u16, 0)), r);
        self.place_hits(r.y, hits);
    }

    fn render_item(
        &self,
        out: &mut Out,
        i: usize,
        item: &Item,
        selected: bool,
        hovered: bool,
        w: usize,
    ) {
        let t = self.theme;
        // Headings take the selection as a background; cards take it as their
        // hover tint (below).
        let base = if selected {
            Style::new().bg(t.card_hover)
        } else {
            Style::new()
        };
        let whole = |w: usize| vec![(0u16, w as u16, Hit::Item(i))];
        let bell = |key: &str| -> (Span<'static>, Option<(u16, u16, Hit)>) {
            let muted = self.focus.muted_projects.iter().any(|k| k == key);
            let span = if muted {
                Span::styled("🔕", Style::new().fg(t.busy))
            } else if hovered {
                Span::raw("🔔")
            } else {
                Span::raw("  ")
            };
            (
                span,
                Some((
                    w.saturating_sub(3) as u16,
                    w as u16,
                    Hit::Mute(key.to_string()),
                )),
            )
        };
        let emoji_or = |e: &str| if e.is_empty() { "💻" } else { e }.to_string();
        match item {
            Item::Note(s) => out.push(Line::styled(format!(" {s}"), t.dim()), vec![]),
            Item::Blank => out.push(Line::raw(""), vec![]),
            Item::Asleep(n) => {
                let text = fit_cells(&format!(" {n} asleep"), w.saturating_sub(5));
                out.push(
                    Line::from(vec![
                        Span::styled(text, base.patch(t.dim())),
                        Span::styled("show ", base.fg(if hovered { t.primary } else { t.faint })),
                    ]),
                    whole(w),
                );
            }
            Item::AsleepHere(text) => {
                // Inside an open project it lines up with the rows, else with the headings.
                let gutter = if self.prefs.view == View::Projects {
                    "    "
                } else {
                    " "
                };
                for line in wrap_words(text, w.saturating_sub(gutter.len() + 1)) {
                    out.push(Line::styled(format!("{gutter}{line}"), t.dim()), whole(w));
                }
            }
            Item::Finished {
                n,
                open,
                indent,
                of,
                ..
            } => {
                let caret = if *open { "▾" } else { "▸" };
                let of = of.as_ref().map(|p| format!(" · {p}")).unwrap_or_default();
                // The caret stands where the rows beside it have their title.
                let text = format!(
                    "{}{caret} {n} finished{of}",
                    " ".repeat(*indent as usize + 2)
                );
                let fg = if hovered { t.muted } else { t.faint };
                out.push(Line::styled(fit_cells(&text, w), base.fg(fg)), whole(w));
            }
            Item::When(label) => {
                out.push(Line::styled(format!(" {label}"), t.label()), vec![]);
            }
            Item::Tier { tier, n } => {
                let label = TIERS.get(*tier as usize).copied().unwrap_or("OTHER");
                let color = match tier {
                    0 => t.busy,
                    1 => t.primary,
                    _ => t.muted,
                };
                out.push(
                    Line::from(vec![
                        Span::styled(format!(" {label}"), t.label().fg(color)),
                        Span::styled(format!(" {n}"), t.dim()),
                    ]),
                    vec![],
                );
            }
            Item::Group { emoji, label, key } => {
                let (b, hit) = bell(key);
                let text = format!(" {} {}", emoji_or(emoji), label.to_uppercase());
                out.push(
                    Line::from(vec![
                        Span::styled(fit_cells(&text, w.saturating_sub(3)), t.label()),
                        Span::raw(" "),
                        b,
                    ]),
                    hit.into_iter().collect(),
                );
            }
            Item::Worktree(b) => {
                out.push(
                    Line::styled(
                        fit_cells(&format!("  ⎇ {b}"), w),
                        Style::new().fg(t.faint).add_modifier(Modifier::BOLD),
                    ),
                    vec![],
                );
            }
            Item::Section { sect, n, open } => {
                let label = match sect {
                    Sect::Skipped => "SKIPPED",
                    Sect::Frozen => "FROZEN",
                };
                let caret = if *open { "▾" } else { "▸" };
                out.push(
                    Line::styled(
                        fit_cells(&format!(" {caret} {label} ({n})"), w),
                        base.patch(t.label()),
                    ),
                    whole(w),
                );
            }
            Item::ProjectHead {
                key,
                emoji,
                label,
                archived,
                count,
                asleep,
                open,
            } => {
                let (b, hit) = bell(key);
                let caret = if *open { "▾" } else { "▸" };
                let tail = match (archived, count) {
                    (true, 0) => " ARCH".to_string(),
                    (true, n) => format!(" ARCH {n}"),
                    (false, 0) => String::new(),
                    (false, n) => format!(" {n}"),
                };
                let tail = match (asleep, count) {
                    (0, _) => tail,
                    (z, 0) => format!("{tail} {z} asleep"),
                    (z, _) => format!("{tail} · {z} asleep"),
                };
                let head = format!(" {caret} {} {}", emoji_or(emoji), label.to_uppercase());
                let head_w = w.saturating_sub(3 + width(&tail));
                let style = base.patch(t.label()).fg(if *archived {
                    t.faint
                } else if *open {
                    t.text
                } else {
                    t.muted
                });
                let mut hits = whole(w.saturating_sub(3));
                hits.extend(hit);
                out.push(
                    Line::from(vec![
                        Span::styled(fit_cells(&head, head_w), style),
                        Span::styled(tail, base.fg(t.faint)),
                        Span::styled(" ", base),
                        b,
                    ]),
                    hits,
                );
            }
            Item::Conv {
                idx,
                flat,
                indent,
                branch,
                tree,
            } => {
                let Some(c) = self.convs.get(*idx) else {
                    return;
                };
                let current = self.is_current(c);
                let unseen = c.unseen && !current;
                // The web's card: a tinted row with a coloured left edge for the
                // three states worth a glance — here, blocked, pinged.
                let bg = if current {
                    t.current
                } else if c.blocks() {
                    t.need
                } else if selected || hovered {
                    t.card_hover
                } else {
                    t.card
                };
                let card = Style::new().bg(bg);
                let edge = if current || unseen {
                    Some(t.primary)
                } else if c.blocks() {
                    Some(t.attention)
                } else {
                    None
                };
                let bar = match edge {
                    Some(col) => Span::styled("▌", card.fg(col)),
                    None => Span::styled(" ", card),
                };
                let gutter = " ".repeat((*indent as usize).max(1));
                let title_fg = if current {
                    t.on_current
                } else if c.skipped {
                    t.faint
                } else {
                    t.text
                };
                let title_style = if current {
                    card.fg(title_fg).add_modifier(Modifier::BOLD)
                } else {
                    card.fg(title_fg)
                };
                // One mark per fact: the state is the dot on the right (no word
                // repeating its colour), a ping is the left edge alone.
                // gutter · bar · space · [↳ ][mode ]title · space · mark · age · space · dot · space
                let marks = c.marks.as_ref();
                let lead = lead_marks(*tree, marks, card, &t);
                let lead_w: usize = lead.iter().map(|sp| width(&sp.content)).sum();
                let title_w = w.saturating_sub(gutter.len() + 1 + 1 + 1 + 2 + 4 + 2 + lead_w);
                // A coupled worktree row is named by its branch alone: it is the
                // worktree's only conversation, so the branch already says which. A
                // spawned child too, without the `⎇`: the arrow implies the worktree.
                // One asked into another project's checkout has no branch of its own and
                // sits away from its project: it says which project it works in.
                let asked = marks.and_then(|m| m.mode) == Some(crate::common::modes::Mode::Task);
                let label = match (branch, &c.place.branch) {
                    _ if *tree > 0 && asked => format!("{} · {}", c.place.line(), c.title),
                    (_, Some(b)) if *tree > 0 => b.clone(),
                    (Some(b), _) if !*flat => format!("⎇ {b}"),
                    _ => c.title.clone(),
                };
                let age = if self.prefs.view == View::Recent {
                    &c.used
                } else {
                    &c.age
                };
                let age_fg = t.age(c.cache.filter(|_| !c.busy), chrono::Utc::now());
                // `❯`, the sign of the input box: a message was typed there and not sent.
                // Messages go first; on the screen the draft is there to see.
                let drafted = !current && c.kept.as_ref().is_some_and(|k| k.draft);
                let mark = match marks.and_then(|m| m.mark) {
                    None if drafted => Span::styled("❯ ", card.fg(t.attention)),
                    _ => msg_mark(marks, card, &t),
                };
                let place_fg = if current { t.on_current } else { t.faint };
                let mut spans = vec![
                    Span::raw(gutter.clone()),
                    bar.clone(),
                    Span::styled(" ", card),
                ];
                spans.extend(lead);
                spans.extend([
                    Span::styled(fit_cells(&label, title_w), title_style),
                    Span::styled(" ", card),
                    mark,
                    Span::styled(format!("{age:>3} "), card.fg(age_fg)),
                    Span::styled(dot(c), card.fg(t.state(&c.status))),
                ]);
                out.push(Line::from(spans), whole(w));
                // The attention view is ungrouped, so each row says where it lives.
                if *flat {
                    let mut place = c.place.line();
                    if let Some(p) = marks.and_then(|m| m.reports_to.as_deref()) {
                        let who = self
                            .convs
                            .iter()
                            .find(|x| x.session_id.as_deref() == Some(p))
                            .map(|x| x.title.clone())
                            .unwrap_or_else(|| p.chars().take(8).collect());
                        place.push_str(&format!(" · ↰ {who}"));
                    }
                    let room = w.saturating_sub(gutter.len() + 3);
                    let why = c.why.first().filter(|_| self.prefs.view == View::Recent);
                    let place = place_and_why(&place, why.map(String::as_str), room);
                    out.push(
                        Line::from(vec![
                            Span::raw(gutter.clone()),
                            bar,
                            Span::styled(" ", card),
                            Span::styled(fit_cells(&place, room), card.fg(place_fg)),
                            Span::styled(" ", card),
                        ]),
                        whole(w),
                    );
                }
            }
            Item::Frozen {
                idx,
                indent,
                branch,
                tree,
            } => {
                let Some(fz) = self.frozen.get(*idx) else {
                    return;
                };
                // The note is why you parked it — that's the headline.
                let title = [&fz.note, &fz.window_label, &fz.session_name]
                    .into_iter()
                    .find(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_default();
                let age = fz.relative.trim_end_matches(" ago").to_string();
                let gutter = " ".repeat((*indent as usize).max(1));
                let card = Style::new().bg(if selected || hovered {
                    t.card_hover
                } else {
                    t.card
                });
                let marks = fz.marks.as_ref();
                // Frozen by its own `hive wait`: asleep, not parked. It sits where
                // its live row was, so it is named like one (dimmed, `⧗` for the
                // 💤) and says what it waits for on a second line. A child nested
                // under its spawner and waiting for a REPLY stays one line: the
                // question is the headline there. A nested manager keeps its name.
                let waiting = fz.waiting();
                let reply =
                    marks.and_then(|m| m.waiting) == Some(crate::common::reports::WaitMode::Reply);
                let own_row = waiting && (*tree == 0 || !reply);
                let question = marks.and_then(|m| m.waiting_for.clone());
                // The second line: never the name again when there is no reason.
                let reason = question.clone().unwrap_or_else(|| fz.note.clone());
                let title = if own_row {
                    [&fz.window_label, &fz.session_name]
                        .into_iter()
                        .find(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_default()
                } else {
                    question.unwrap_or(title)
                };
                let lead = lead_marks(*tree, marks, card, &t);
                let lead_w: usize = lead.iter().map(|sp| width(&sp.content)).sum();
                let icon = if waiting { "⧗ " } else { "💤 " };
                let title_w = w.saturating_sub(
                    gutter.len() + 1 + width(icon) + 1 + width(&age) + 3 + 2 + lead_w,
                );
                // A coupled waiting row is named by its branch alone, like a live one.
                let (tag, title) = match branch {
                    Some(b) if own_row => (String::new(), format!("⎇ {b}")),
                    _ => (branch_tag(branch.as_deref(), title_w), title),
                };
                let title_w = title_w.saturating_sub(width(&tag));
                // The `⧗` is already at the head of the row: not twice.
                let mark = match marks.and_then(|m| m.mark) {
                    Some(crate::common::reports::MsgMark::Waiting) if waiting => {
                        Span::styled("  ", card)
                    }
                    _ => msg_mark(marks, card, &t),
                };
                let mut spans = vec![Span::raw(gutter.clone()), Span::styled(" ", card)];
                spans.extend(lead);
                spans.extend([
                    Span::styled(icon, card.fg(t.faint)),
                    Span::styled(tag, card.fg(t.faint)),
                    Span::styled(
                        fit_cells(&title, title_w),
                        card.fg(if waiting { t.faint } else { t.text }),
                    ),
                    Span::styled(" ", card),
                    mark,
                    Span::styled(
                        format!("{age} "),
                        card.fg(t.age(fz.cache, chrono::Utc::now())),
                    ),
                    Span::styled(" ", card),
                ]);
                out.push(Line::from(spans), whole(w));
                if own_row && !reason.is_empty() {
                    out.push(
                        Line::from(vec![
                            Span::raw(gutter.clone()),
                            Span::styled("   ", card),
                            Span::styled(
                                fit_cells(&reason, w.saturating_sub(gutter.len() + 4)),
                                card.fg(t.faint),
                            ),
                            Span::styled(" ", card),
                        ]),
                        whole(w),
                    );
                }
            }
        }
    }

    fn draw_pane_head(&mut self, f: &mut Frame, pane: Pane, r: Rect) {
        let w = r.width as usize;
        let has_conv = self.focused_conv().is_some();
        let collapsed = self.prefs.collapsed(pane) || (pane == Pane::Details && !has_conv);
        let focused = matches!(
            (pane, self.key_focus),
            (Pane::Notes, KeyFocus::Notes) | (Pane::Todos, KeyFocus::Todos)
        );
        let (name, extra) = match pane {
            Pane::Details => (
                "Details".to_string(),
                if has_conv {
                    String::new()
                } else {
                    "no conversation here".into()
                },
            ),
            Pane::Project => {
                let label = self
                    .focused_conv()
                    .map(|c| c.place.label.clone())
                    .unwrap_or_default();
                let n: usize = self.project_groups().iter().map(|(_, col)| col.len()).sum();
                (
                    format!("Project · {label}"),
                    if n > 0 { n.to_string() } else { String::new() },
                )
            }
            Pane::Notes => ("Notes".to_string(), self.notes_state.clone()),
            Pane::Todos => {
                let place = self
                    .todos_session
                    .as_deref()
                    .map(|s| {
                        let p = model::place_of(s, &self.projects);
                        match p.branch {
                            Some(b) => format!("{} · {b}", p.label),
                            None => p.label,
                        }
                    })
                    .unwrap_or_default();
                let n = self.todos.as_ref().map_or(0, |t| t.todos.len());
                (
                    format!("Todos · {place}"),
                    if n > 0 { n.to_string() } else { String::new() },
                )
            }
        };
        let caret = if collapsed { "▸" } else { "▾" };
        let t = self.theme;
        let bg = Style::new().bg(t.band);
        let name_style = if focused {
            bg.fg(t.primary).add_modifier(Modifier::BOLD)
        } else {
            bg.fg(t.muted).add_modifier(Modifier::BOLD)
        };
        let extra_w = width(&extra);
        let name_w = w.saturating_sub(3 + extra_w + 1);
        let line = Line::from(vec![
            Span::styled(format!(" {caret} "), bg.fg(t.faint)),
            Span::styled(fit_cells(&name, name_w), name_style),
            Span::styled(format!("{extra} "), bg.fg(t.faint)),
        ]);
        f.render_widget(Paragraph::new(line).style(bg), r);
        self.place_hits(r.y, vec![vec![(0, r.width, Hit::PaneHead(pane))]]);
    }

    /// The cards of the focused conversation's project, by board column.
    fn project_groups(&self) -> Vec<(Stage, Vec<&BoardCard>)> {
        match (&self.board, self.focused_conv()) {
            (
                Some(cards),
                Some(Conv {
                    session_id: Some(id),
                    ..
                }),
            ) => model::project_board(cards, id),
            _ => Vec::new(),
        }
    }

    /// The conversation's board column, how long it has sat there, and what it is
    /// waiting on. Nothing until the board has loaded: a default of Now would claim
    /// a column the card may not be in.
    fn column_lines(&self, id: Option<&str>, w: usize) -> Vec<Line<'static>> {
        let Some(card) = self
            .board
            .iter()
            .flatten()
            .find(|c| Some(c.id.as_str()) == id)
        else {
            return Vec::new();
        };
        let dim = self.theme.dim();
        let mut column = vec![
            Span::styled(" Column ", dim),
            Span::styled(
                card.stage.name(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ];
        let held = card
            .stage_at
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds());
        // `dur` reads "now" under a minute, which beside the column Now says nothing.
        if let Some(secs) = held.filter(|s| *s >= 60) {
            column.push(Span::styled(format!(" · {}", model::dur(secs as u64)), dim));
        }
        let mut lines = vec![Line::from(column)];
        if let Some(note) = &card.stage_note {
            lines.push(Line::styled(fit_cells(&format!(" ⏳ {note}"), w), dim));
        }
        lines
    }

    /// `Cache  warm, 23m left` / `Cache  cold · 190k tokens to rewrite`; nothing when
    /// unknown.
    fn cache_line(&self, conv: &Conv) -> Option<Line<'static>> {
        let now = chrono::Utc::now();
        let c = conv.cache?;
        let w = c.warmth(now);
        let text = match w {
            Warmth::Cold => format!("cold · {} tokens to rewrite", model::fmt_tokens(c.tokens)),
            _ => format!("warm, {}m left", c.secs_left(now).div_ceil(60)),
        };
        let style = match w {
            Warmth::Warm => Style::default(),
            _ => Style::default().fg(self.theme.age(Some(c), now)),
        };
        Some(Line::from(vec![
            Span::styled(" Cache  ", self.theme.dim()),
            Span::styled(text, style),
        ]))
    }

    /// `Awake  unsent draft · seen 12m ago`: what automatic sleep found in its way. With the
    /// time, since it is not looked at again while it is on a screen.
    fn awake_lines(&self, conv: &Conv, w: usize) -> Vec<Line<'static>> {
        let Some(k) = &conv.kept else {
            return Vec::new();
        };
        let ago = (chrono::Utc::now().timestamp_millis() - k.seen_ms).max(0) / 1000;
        let seen = match model::dur(ago as u64) {
            d if d == "now" => "seen just now".to_string(),
            d => format!("seen {d} ago"),
        };
        self.detail_lines(" Awake  ", &format!("{} · {seen}", k.why), w)
    }

    /// `text` after an 8-cell label, wrapped under itself.
    fn detail_lines(&self, label: &str, text: &str, w: usize) -> Vec<Line<'static>> {
        wrap_words(text, w.saturating_sub(9))
            .into_iter()
            .enumerate()
            .map(|(i, line)| {
                let head = if i == 0 { label } else { "        " };
                Line::styled(format!("{head}{line}"), self.theme.dim())
            })
            .collect()
    }

    /// `Mode ◆ orchestrator [change]` (`◆ orchestrator · not told yet` until Claude is
    /// told, `◆ orchestrator off · not told yet` after turning it off), then what it owes, what is unread, who it
    /// waits on, and its children — each line only when there is something to say.
    fn mode_lines(&self, conv: &Conv, w: usize) -> Vec<Line<'static>> {
        let dim = self.theme.dim();
        let m = conv.marks.clone().unwrap_or_default();
        let (icon, name) = match (m.mode, m.mode_untold) {
            (Some(mode), _) => (mode.icon(), mode.name().to_string()),
            (None, Some(was)) => (was.icon(), format!("{} off", was.name())),
            (None, None) => (" ", "none".to_string()),
        };
        let mut icon_style = Style::default().fg(self.theme.primary);
        let mut spans = vec![Span::styled(" Mode ", dim)];
        if m.mode_untold.is_some() {
            icon_style = icon_style.add_modifier(Modifier::DIM);
        }
        spans.push(Span::styled(format!("{icon} "), icon_style));
        spans.push(Span::styled(
            name,
            Style::default().add_modifier(Modifier::BOLD),
        ));
        if m.mode_untold.is_some() {
            let untold = crate::common::modes::UNTOLD;
            spans.push(Span::styled(format!(" · {untold}"), dim));
        }
        // The whole line is the button, so its label gives way in a narrow panel.
        let used: usize = spans.iter().map(|s| width(&s.content)).sum();
        if used + " [change]".len() <= w || m.mode_untold.is_none() {
            spans.push(Span::styled(" [change]", dim));
        }
        let mut lines = vec![Line::from(spans)];
        if let Some(parent) = &m.reports_to {
            let who = self
                .convs
                .iter()
                .find(|c| c.session_id.as_deref() == Some(parent.as_str()))
                .map(|c| c.title.clone())
                .unwrap_or_else(|| parent.chars().take(8).collect());
            lines.push(Line::styled(fit_cells(&format!(" ↰ {who}"), w), dim));
        }
        if m.owed > 0 {
            let q = m.owed_question.clone().unwrap_or_default();
            lines.push(Line::styled(
                fit_cells(&format!(" ? owes {} reply: \"{q}\"", m.owed), w),
                Style::default().fg(self.theme.attention),
            ));
        }
        if m.unread > 0 {
            lines.push(Line::styled(
                format!(" ✉ {} unread — hive inbox", m.unread),
                Style::default(),
            ));
        }
        if let Some(q) = &m.waiting_for {
            lines.push(Line::styled(
                fit_cells(&format!(" ⧗ waits for: {q}"), w),
                dim,
            ));
        }
        if m.children > 0 {
            let waiting = if m.children_waiting > 0 {
                format!(", {} waiting on a reply", m.children_waiting)
            } else {
                String::new()
            };
            lines.push(Line::styled(
                format!(
                    " ↳ {} child{}{waiting}",
                    m.children,
                    if m.children == 1 { "" } else { "ren" }
                ),
                dim,
            ));
        }
        lines
    }

    fn draw_project(&mut self, f: &mut Frame, r: Rect) {
        let w = r.width as usize;
        let t = self.theme;
        let id = self.focused_conv().and_then(|c| c.session_id.clone());
        let mut lines: Vec<Line<'static>> = Vec::new();
        for (stage, col) in self.project_groups() {
            let head = format!(" {} {}", stage.name().to_uppercase(), col.len());
            lines.push(Line::styled(head, t.label()));
            for c in col {
                let (word, status) = model::card_state(c);
                let colour = Style::new().fg(t.state(&status));
                let title = c.title.as_deref().unwrap_or(&c.short_id);
                let title_style = if Some(&c.id) == id.as_ref() {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                lines.push(Line::from(vec![
                    Span::styled(" ● ", colour),
                    Span::styled(fit_cells(title, w.saturating_sub(3 + 7)), title_style),
                    Span::styled(format!("{word:>6} "), colour),
                ]));
            }
        }
        if lines.is_empty() {
            let text = if self.board.is_some() {
                " Not on the board yet."
            } else {
                " Reading the board…"
            };
            lines.push(Line::styled(text, t.dim()));
        }
        let rows = r.height as usize;
        self.project_scroll = self.project_scroll.min(lines.len().saturating_sub(rows));
        f.render_widget(
            Paragraph::new(lines).scroll((self.project_scroll as u16, 0)),
            r,
        );
    }

    fn draw_details(&mut self, f: &mut Frame, r: Rect) {
        let w = r.width as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();
        let Some(conv) = self.focused_conv().cloned() else {
            return;
        };
        lines.push(Line::styled(
            fit_cells(&format!(" {}", conv.title), w),
            Style::default().add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            fit_cells(&format!(" {}", conv.place.line()), w),
            self.theme.dim(),
        ));
        lines.extend(self.column_lines(conv.session_id.as_deref(), w));
        lines.extend(self.cache_line(&conv));
        if !conv.why.is_empty() {
            lines.extend(self.detail_lines(" Waits  ", &conv.why.join(" · "), w));
        }
        lines.extend(self.awake_lines(&conv, w));
        // Mode, messages and children. The mode line is clickable: it opens the selector.
        let mode_row = lines.len();
        lines.extend(self.mode_lines(&conv, w));
        if let Some(id) = conv.session_id.clone() {
            if let Some(row) = (mode_row as u16)
                .checked_sub(self.details_scroll as u16)
                .filter(|row| *row < r.height)
            {
                self.place_hits(r.y + row, vec![vec![(0, r.width, Hit::Mode(id))]]);
            }
        }
        match &self.stats {
            None => lines.push(Line::styled(" Reading transcript…", self.theme.dim())),
            Some(s) if s.error.is_some() => lines.push(Line::styled(
                format!(" {}", s.error.clone().unwrap_or_default()),
                self.theme.dim(),
            )),
            Some(s) => {
                // Model | tokens | cost columns. Every row carries a cost cell,
                // blank when unpriced, so the token column scans straight down.
                let row = |name: String, tok: u64, cost: Option<f64>, style: Style| {
                    let cost = cost.map(model::fmt_cost).unwrap_or_default();
                    let name_w = w.saturating_sub(1 + 7 + 8);
                    Line::styled(
                        format!(
                            " {}{:>7}{:>8}",
                            fit_cells(&name, name_w),
                            model::fmt_tokens(tok),
                            cost
                        ),
                        style,
                    )
                };
                for (m, t) in &s.usage.main {
                    lines.push(row(
                        model::short_model(m).to_string(),
                        t.sum(),
                        s.cost_main.get(m).copied(),
                        Style::default(),
                    ));
                }
                for (m, t) in &s.usage.sidechain {
                    lines.push(row(
                        format!("↳ {}", model::short_model(m)),
                        t.sum(),
                        s.cost_sidechain.get(m).copied(),
                        Style::default().fg(self.theme.faint),
                    ));
                }
                if s.usage.main.is_empty() && s.usage.sidechain.is_empty() {
                    lines.push(Line::styled(" No usage recorded yet.", self.theme.dim()));
                } else {
                    lines.push(row(
                        "total".into(),
                        s.totals.sum(),
                        s.cost_usd,
                        Style::default().add_modifier(Modifier::BOLD),
                    ));
                }
                // An unpriced model is named, never silently treated as free.
                if !s.unpriced_models.is_empty() {
                    let names: Vec<&str> = s
                        .unpriced_models
                        .iter()
                        .map(|m| model::short_model(m))
                        .collect();
                    let text = format!(
                        "No rate for {} — add [pricing] to ~/.hive/config.toml for cost.",
                        names.join(", ")
                    );
                    for chunk in wrap_words(&text, w.saturating_sub(2)) {
                        lines.push(Line::styled(format!(" {chunk}"), self.theme.dim()));
                    }
                }
                if let Some(g) = &s.worktree {
                    lines.push(Line::raw(""));
                    let branch = if g.detached {
                        "detached HEAD"
                    } else {
                        &g.branch
                    };
                    lines.push(Line::from(vec![
                        Span::styled(" ⑂ ", self.theme.dim()),
                        Span::styled(
                            branch.to_string(),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                    ]));
                    // Only non-zero counts render, so a clean landed tree is a
                    // branch and a `merged` chip, not a row of zeros.
                    let work = Style::default().fg(self.theme.attention);
                    let mut chips: Vec<Span<'static>> = vec![Span::raw(" ")];
                    let mut chip = |text: String, style: Style| {
                        chips.push(Span::styled(text, style));
                        chips.push(Span::raw(" "));
                    };
                    if g.dirty > 0 {
                        chip(format!("{} dirty", g.dirty), work);
                    }
                    if g.untracked > 0 {
                        chip(format!("{} new", g.untracked), work);
                    }
                    if g.ahead > 0 {
                        chip(format!("{} ahead", g.ahead), work);
                    }
                    if g.behind > 0 {
                        chip(format!("{} behind", g.behind), self.theme.dim());
                    }
                    if g.dirty == 0 && g.untracked == 0 && g.ahead == 0 {
                        if g.merged {
                            chip("merged".into(), Style::default().fg(self.theme.idle));
                        } else {
                            chip("clean".into(), self.theme.dim());
                        }
                    }
                    lines.push(Line::from(chips));
                    let age = g
                        .last_commit_unix
                        .map(|t| model::dur((chrono::Utc::now().timestamp() - t).max(0) as u64));
                    let base: Vec<String> = [
                        g.base.as_ref().map(|b| format!("base {b}")),
                        age.map(|a| format!("last commit {a}")),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    if !base.is_empty() {
                        lines.push(Line::styled(
                            fit_cells(&format!(" {}", base.join(" · ")), w),
                            self.theme.dim(),
                        ));
                    }
                }
            }
        }
        let rows = r.height as usize;
        self.details_scroll = self.details_scroll.min(lines.len().saturating_sub(rows));
        f.render_widget(
            Paragraph::new(lines).scroll((self.details_scroll as u16, 0)),
            r,
        );
    }

    fn draw_notes(&mut self, f: &mut Frame, r: Rect) {
        let tw = (r.width as usize).saturating_sub(2).max(1);
        self.notes_width = tw;
        let rows = r.height as usize;
        let focused = self.key_focus == KeyFocus::Notes && self.dialog.is_none();
        if self.notes_loading {
            f.render_widget(
                Paragraph::new(Line::styled(" loading…", self.theme.dim())),
                r,
            );
            return;
        }
        let wrapped = self.notes.wrap(tw);
        let (crow, ccol) = self.notes.cursor_pos(tw);
        if focused {
            if crow < self.notes_scroll {
                self.notes_scroll = crow;
            } else if crow >= self.notes_scroll + rows {
                self.notes_scroll = crow + 1 - rows;
            }
        }
        self.notes_scroll = self.notes_scroll.min(wrapped.len().saturating_sub(rows));
        let lines: Vec<Line<'static>> = if self.notes.is_empty() && !focused {
            vec![Line::styled(" Click to add notes…", self.theme.dim())]
        } else {
            wrapped
                .iter()
                .skip(self.notes_scroll)
                .take(rows)
                .map(|&l| Line::raw(format!(" {}", self.notes.line_text(l))))
                .collect()
        };
        f.render_widget(Paragraph::new(lines), r);
        let hits = (0..rows)
            .map(|i| vec![(0, r.width, Hit::Notes(self.notes_scroll + i, 0))])
            .collect();
        self.place_hits(r.y, hits);
        if focused && crow >= self.notes_scroll {
            f.set_cursor_position((
                r.x + 1 + ccol as u16,
                r.y + (crow - self.notes_scroll) as u16,
            ));
        }
    }

    fn draw_todos(&mut self, f: &mut Frame, r: Rect) {
        let w = r.width as usize;
        let focused = self.key_focus == KeyFocus::Todos && self.dialog.is_none();
        let mut out = Out::default();
        // Which visual line each logical (selectable) line is on.
        let mut logical_at: Vec<usize> = Vec::new();
        let mut cursor: Option<(u16, usize)> = None;
        let todos = self.todos.clone().unwrap_or_default();

        for i in 0..self.todo_lines() {
            let selected = focused && i == self.todo_sel;
            let base = if selected {
                Style::default().bg(self.theme.card_hover)
            } else {
                Style::default()
            };
            logical_at.push(out.lines.len());
            match self.todo_line(i) {
                TodoLine::Add => {
                    let text = self.todo_input.text();
                    let (shown, style) = if text.is_empty() && !selected {
                        ("Add a todo…".to_string(), base.fg(self.theme.faint))
                    } else {
                        (text, base)
                    };
                    if selected {
                        cursor = Some((out.lines.len() as u16, 3 + width(&self.todo_input.text())));
                    }
                    out.push(
                        Line::from(vec![
                            Span::styled(" + ", base.fg(self.theme.primary)),
                            Span::styled(fit_cells(&shown, w.saturating_sub(3)), style),
                        ]),
                        vec![(0, w as u16, Hit::TodoAdd)],
                    );
                    if todos.todos.is_empty() && self.todos.is_some() {
                        out.push(Line::styled("   Nothing to do", self.theme.dim()), vec![]);
                    }
                }
                TodoLine::Item(n) => {
                    let text = todos.todos.get(n).cloned().unwrap_or_default();
                    let tw = w.saturating_sub(3 + 5);
                    out.push(
                        Line::from(vec![
                            Span::styled(" ○ ", base.fg(self.theme.muted)),
                            Span::styled(fit_cells(&text, tw), base),
                            Span::styled(" × ", base.fg(self.theme.faint)),
                            Span::styled("▶ ", base.fg(self.theme.primary)),
                        ]),
                        vec![
                            (0, 3, Hit::Todo(n, TodoBtn::Check)),
                            (
                                w.saturating_sub(5) as u16,
                                w.saturating_sub(2) as u16,
                                Hit::Todo(n, TodoBtn::Delete),
                            ),
                            (
                                w.saturating_sub(2) as u16,
                                w as u16,
                                Hit::Todo(n, TodoBtn::Go),
                            ),
                            (3, w.saturating_sub(5) as u16, Hit::Todo(n, TodoBtn::Text)),
                        ],
                    );
                }
                TodoLine::DoneToggle => {
                    let caret = if self.prefs.done_open { "▾" } else { "▸" };
                    out.push(
                        Line::styled(
                            format!(" {caret} Done ({})", todos.done.len()),
                            base.fg(self.theme.muted),
                        ),
                        vec![(0, w as u16, Hit::DoneToggle)],
                    );
                }
                TodoLine::Done(n) => {
                    let text = todos.done.get(n).cloned().unwrap_or_default();
                    out.push(
                        Line::from(vec![
                            Span::styled(" ● ", base.fg(self.theme.idle)),
                            Span::styled(
                                fit_cells(&text, w.saturating_sub(3)),
                                base.fg(self.theme.faint)
                                    .add_modifier(Modifier::CROSSED_OUT),
                            ),
                        ]),
                        vec![(0, w as u16, Hit::Done(n))],
                    );
                }
            }
        }

        let rows = r.height as usize;
        if focused {
            let at = logical_at.get(self.todo_sel).copied().unwrap_or(0);
            if at < self.todos_scroll {
                self.todos_scroll = at;
            } else if at >= self.todos_scroll + rows {
                self.todos_scroll = at + 1 - rows;
            }
        }
        self.todos_scroll = self.todos_scroll.min(out.lines.len().saturating_sub(rows));
        let scroll = self.todos_scroll;
        let hits: Vec<_> = out.hits.into_iter().skip(scroll).take(rows).collect();
        f.render_widget(Paragraph::new(out.lines).scroll((scroll as u16, 0)), r);
        self.place_hits(r.y, hits);
        if let Some((line, col)) = cursor {
            let line = line as usize;
            if line >= scroll && line < scroll + rows {
                f.set_cursor_position((
                    r.x + col.min(w.saturating_sub(1)) as u16,
                    r.y + (line - scroll) as u16,
                ));
            }
        }
    }

    fn draw_mode_picker(&mut self, f: &mut Frame, area: Rect) {
        let Some(p) = self.mode_picker.as_mut() else {
            return;
        };
        // Follow a change made elsewhere; a conversation that left the list keeps the
        // mode it was last seen with.
        if let Some(t) = super::mode_target(&self.convs, &self.frozen, &p.picker.id) {
            p.picker.set_current(t.mode, t.untold);
        }
        let drawn = p.picker.draw(f, area, self.theme.primary, self.theme.dim());
        // Inside the box nothing falls through to what's drawn underneath.
        let b = drawn.area;
        for y in b.y..b.y + b.height {
            if let Some(row) = self.hits.get_mut(y as usize) {
                *row = vec![(b.x, b.x + b.width, Hit::ModeBox)];
            }
        }
        for (r, i) in drawn.rows {
            if let Some(row) = self.hits.get_mut(r.y as usize) {
                row.insert(0, (r.x, r.x + r.width, Hit::ModeOption(i)));
            }
        }
    }

    fn draw_dialog(&mut self, f: &mut Frame, area: Rect, w: usize) {
        let Some(d) = self.dialog.as_ref() else {
            return;
        };
        let inner_w = w.saturating_sub(4).max(10);
        let mut out = Out::default();
        let running = d.job.is_some();
        for chunk in wrap_words(&d.text, inner_w).into_iter().take(3) {
            out.push(
                Line::styled(chunk, Style::default().add_modifier(Modifier::BOLD)),
                vec![],
            );
        }
        out.push(Line::raw(""), vec![]);

        let place = model::place_of(&d.session, &self.projects);
        let where_ = match place.branch {
            Some(b) => format!("{} · {b}", place.label),
            None => place.label,
        };
        let send_why = match &d.conv {
            None => "No conversation in this window".to_string(),
            Some((_, _, true)) => "Waiting on a decision — answer it first".to_string(),
            Some((_, title, false)) => title.clone(),
        };
        let wt_why = match &d.project {
            None => "Checking…".to_string(),
            Some(None) => "This session isn't a registered project".to_string(),
            Some(Some(p)) => format!("Project {p}"),
        };
        let opts = [
            (
                "1",
                "Send to this conversation",
                send_why,
                !matches!(d.conv, Some((_, _, false))),
                DlgHit::Send,
            ),
            ("2", "New conversation here", where_, false, DlgHit::New),
            (
                "3",
                "New worktree",
                wt_why,
                !matches!(d.project, Some(Some(_))),
                DlgHit::Worktree,
            ),
        ];
        for (n, title, sub, disabled, hit) in opts {
            let style = if disabled || running {
                self.theme.dim()
            } else {
                Style::default()
            };
            let mark = if hit == DlgHit::Worktree && d.wt_open {
                "▾"
            } else {
                n
            };
            out.push(
                Line::from(vec![
                    Span::styled(format!("{mark} "), Style::default().fg(self.theme.primary)),
                    Span::styled(
                        fit_cells(title, inner_w.saturating_sub(2)),
                        style.add_modifier(Modifier::BOLD),
                    ),
                ]),
                vec![(0, inner_w as u16, Hit::Dlg(hit))],
            );
            out.push(
                Line::styled(
                    format!("  {}", fit_cells(&sub, inner_w.saturating_sub(2))),
                    self.theme.dim(),
                ),
                vec![(0, inner_w as u16, Hit::Dlg(hit))],
            );
        }

        let mut cursor = None;
        if d.wt_open {
            out.push(Line::raw(""), vec![]);
            let label = "branch: ";
            let text = d.branch.text();
            if !running && !d.suggesting {
                cursor = Some((out.lines.len(), label.len() + width(&text)));
            }
            out.push(
                Line::from(vec![
                    Span::styled(label, self.theme.dim()),
                    Span::styled(
                        fit_cells(&text, inner_w.saturating_sub(label.len())),
                        Style::default().fg(self.theme.attention),
                    ),
                ]),
                vec![(0, inner_w as u16, Hit::Dlg(DlgHit::Branch))],
            );
            let create_style = if running || d.suggesting {
                self.theme.dim()
            } else {
                Style::default().add_modifier(Modifier::REVERSED)
            };
            out.push(
                Line::from(vec![
                    Span::styled(" Create ", create_style),
                    Span::styled("  Enter", self.theme.dim()),
                ]),
                vec![(0, 8, Hit::Dlg(DlgHit::Create))],
            );
            let src = if d.suggesting {
                "Suggesting a name…"
            } else {
                match d.source.as_deref() {
                    Some("ticket") => "From the ticket key in the todo",
                    Some("model") => "Suggested by Haiku from your existing branches — edit freely",
                    Some(_) => "From the todo's words (the model didn't answer)",
                    None => "",
                }
            };
            for chunk in wrap_words(src, inner_w) {
                out.push(Line::styled(chunk, self.theme.dim()), vec![]);
            }
        }
        if let Some((msg, err)) = &d.msg {
            out.push(Line::raw(""), vec![]);
            let style = if *err {
                Style::default().fg(self.theme.busy)
            } else {
                Style::default()
            };
            for chunk in wrap_words(msg, inner_w) {
                out.push(Line::styled(chunk, style), vec![]);
            }
        }
        if d.landed.is_some() {
            out.push(
                Line::from(vec![
                    Span::styled(" Go ", Style::default().add_modifier(Modifier::REVERSED)),
                    Span::styled("  Enter", self.theme.dim()),
                ]),
                vec![(0, 4, Hit::Dlg(DlgHit::Go))],
            );
        }
        out.push(
            Line::styled("Esc close · 1 2 3 pick", self.theme.dim()),
            vec![],
        );

        let bh = (out.lines.len() as u16 + 2).min(area.height);
        let bw = (inner_w as u16 + 2).min(area.width);
        let bx = area.x + (area.width - bw) / 2;
        let by = area.y + (area.height - bh) / 2;
        let rect = Rect::new(bx, by, bw, bh);
        f.render_widget(Clear, rect);
        let block = Block::bordered()
            .title(" Start todo ")
            .border_style(Style::default().fg(self.theme.primary));
        let inner = block.inner(rect);
        f.render_widget(block, rect);
        f.render_widget(Paragraph::new(out.lines), inner);

        // Inside the box nothing falls through to what's drawn underneath.
        for y in rect.y..rect.y + rect.height {
            if let Some(row) = self.hits.get_mut(y as usize) {
                row.clear();
            }
        }
        for (i, row) in out.hits.into_iter().enumerate() {
            let y = inner.y as usize + i;
            if y >= (inner.y + inner.height) as usize {
                break;
            }
            if let Some(slot) = self.hits.get_mut(y) {
                slot.extend(
                    row.into_iter()
                        .map(|(a, b, h)| (inner.x + a, inner.x + b, h)),
                );
            }
        }
        // The close mark sits on the top border, right end.
        if let Some(row) = self.hits.get_mut(rect.y as usize) {
            row.push((
                rect.x + rect.width.saturating_sub(4),
                rect.x + rect.width,
                Hit::Dlg(DlgHit::Close),
            ));
        }
        for y in rect.y..rect.y + rect.height {
            if let Some(row) = self.hits.get_mut(y as usize) {
                row.push((rect.x, rect.x + rect.width, Hit::Dlg(DlgHit::Inside)));
            }
        }
        let close = Rect::new(rect.x + rect.width.saturating_sub(4), rect.y, 3, 1);
        f.render_widget(
            Paragraph::new(Span::styled(" × ", Style::default().fg(self.theme.primary))),
            close,
        );
        if let Some((line, col)) = cursor {
            if line < inner.height as usize {
                f.set_cursor_position((inner.x + col as u16, inner.y + line as u16));
            }
        }
    }
}

/// Greedy word wrap by display width; a word longer than the width is cut.
pub(crate) fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let need = if cur.is_empty() {
            width_of(word)
        } else {
            width_of(&cur) + 1 + width_of(word)
        };
        if need > width && !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push(' ');
        }
        cur.push_str(word);
        if width_of(&cur) > width {
            lines.push(fit_cells(&cur, width).trim_end().to_string());
            cur.clear();
        }
    }
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

fn width_of(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_gives_panes_their_height_when_it_fits() {
        // 40 rows: header 1, three heads, bodies 9+5+7, list gets the rest.
        let (list, bodies) = layout(40, &[(false, 9), (false, 5), (false, 7)]);
        assert_eq!(bodies, [9, 5, 7]);
        assert_eq!(list, 40 - 1 - 3 - 21);
    }

    #[test]
    fn collapsed_panes_take_only_their_header() {
        let (list, bodies) = layout(30, &[(true, 9), (false, 5), (true, 7)]);
        assert_eq!(bodies, [0, 5, 0]);
        assert_eq!(list, 30 - 1 - 3 - 5);
    }

    // The list keeps its minimum; the tallest pane gives way first.
    #[test]
    fn panes_shrink_tallest_first_to_keep_the_list() {
        let (list, bodies) = layout(20, &[(false, 9), (false, 5), (false, 7)]);
        assert_eq!(list, LIST_MIN);
        assert_eq!(bodies.iter().sum::<u16>(), 20 - 1 - 3 - LIST_MIN);
        assert!(bodies.iter().all(|&b| b >= 1));
        assert!(bodies[0] <= 5 && bodies[2] <= 5, "{bodies:?}");
    }

    #[test]
    fn tiny_terminal_never_underflows() {
        let (list, bodies) = layout(3, &[(false, 9), (false, 5), (false, 7)]);
        assert_eq!(list, 0);
        assert_eq!(bodies, [1, 1, 1]);
    }

    #[test]
    fn branch_tag_leaves_the_title_at_least_half() {
        assert_eq!(branch_tag(None, 30), "");
        assert_eq!(branch_tag(Some("pr-534"), 30), "⎇ pr-534 ");
        let long = branch_tag(Some("feat/automate-the-release-notes"), 30);
        assert!(width(&long) <= 15, "{long}");
        assert!(long.starts_with("⎇ feat/"), "{long}");
        // No room worth a tag: the title keeps the line.
        assert_eq!(branch_tag(Some("x"), 5), "");
    }

    #[test]
    fn the_reason_of_a_row_stays_whole_while_its_place_is_cut() {
        let place = "🐝 Hive · recent-groups · ↰ orchestrate";
        let line = |why: &str, room| {
            let text = place_and_why(place, Some(why), room);
            fit_cells(&text, room).trim_end().to_string()
        };
        let why = "waiting for a report";
        assert_eq!(line(why, 90), format!("{place} · {why}"));
        assert_eq!(line(why, 40), format!("🐝 Hive · recent… · {why}"));
        assert_eq!(line(why, 30), format!("🐝 Hiv… · {why}"));
        assert_eq!(line(why, 26), why, "nothing readable of the place is left");
        assert_eq!(line(why, 20), why);
        for room in 0..90 {
            let text = line(why, room);
            assert!(width(&text) <= room && (room < 20 || text.contains(why)));
        }
        let long = "Monitor on: the deploy of the staging server";
        assert_eq!(line(long, 36), "🐝 Hive · r… · Monitor on: the depl…");
        assert_eq!(place_and_why(place, None, 10), place);
    }

    #[test]
    fn wrap_words_breaks_on_width() {
        assert_eq!(
            wrap_words("one two three four", 9),
            ["one two", "three", "four"]
        );
        assert_eq!(wrap_words("", 5), Vec::<String>::new());
        assert_eq!(
            wrap_words("abcdefghij", 4).len(),
            1,
            "long word is cut, not looped"
        );
    }
}
