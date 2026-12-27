//! The mode selector, shared by the sidebar (click the Mode line, or `o`) and the TUI
//! (`o`): which modes are offered, its keys, and how it is drawn. The phone page and
//! the board draw the same list from their `MODES` table (see `common/modes.rs`).

use crossterm::event::KeyCode;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;

use super::conversations::fit_cells;
use crate::common::modes::{self, Mode};

/// Open on ONE conversation: `id` is taken when it opens, so neither a tmux switch nor
/// a refresh of the list behind it changes who gets the mode.
pub struct ModePicker {
    pub id: String,
    title: String,
    /// The mode the conversation has now: the marked option.
    current: Option<Mode>,
    /// Claude has not been told of `current` yet: its row says so.
    untold: bool,
    options: Vec<Option<Mode>>,
    sel: usize,
    scroll: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picked {
    Set(Option<Mode>),
    Cancel,
    /// Still open.
    Open,
}

/// Where the last draw put things: the whole box, and each visible option's row.
pub struct Drawn {
    pub area: Rect,
    pub rows: Vec<(Rect, usize)>,
}

impl ModePicker {
    pub fn new(id: String, title: String, current: Option<Mode>) -> Self {
        let options = modes::choices(current);
        let sel = options.iter().position(|m| *m == current).unwrap_or(0);
        Self {
            id,
            title,
            current,
            untold: false,
            options,
            sel,
            scroll: 0,
        }
    }

    /// Follow a change made elsewhere while it is open (the conversation may set its
    /// own mode): `task` comes and goes with being the current one, always last.
    pub fn set_current(&mut self, current: Option<Mode>, untold: bool) {
        self.untold = untold;
        if current != self.current {
            self.current = current;
            self.options = modes::choices(current);
            self.select(self.sel);
        }
    }

    pub fn select(&mut self, i: usize) {
        self.sel = i.min(self.options.len() - 1);
    }

    /// Choosing the `i`-th option; `Open` when there is none.
    pub fn pick(&self, i: usize) -> Picked {
        self.options
            .get(i)
            .map_or(Picked::Open, |m| Picked::Set(*m))
    }

    pub fn step(&mut self, down: bool) {
        self.select(if down {
            self.sel + 1
        } else {
            self.sel.saturating_sub(1)
        });
    }

    pub fn key(&mut self, code: KeyCode) -> Picked {
        match code {
            KeyCode::Down | KeyCode::Char('j') => self.step(true),
            KeyCode::Up | KeyCode::Char('k') => self.step(false),
            KeyCode::Enter => return self.pick(self.sel),
            KeyCode::Esc | KeyCode::Char('q') => return Picked::Cancel,
            KeyCode::Char(c) => {
                if let Some(i) = c.to_digit(10).and_then(|d| (d as usize).checked_sub(1)) {
                    return self.pick(i);
                }
            }
            _ => {}
        }
        Picked::Open
    }

    /// Centred over `area`. Gives up its key hint, then its border, then scrolls, as
    /// the height runs out; a narrow one cuts the descriptions first.
    pub fn draw(&mut self, f: &mut Frame, area: Rect, accent: Color, dim: Style) -> Drawn {
        let n = self.options.len() as u16;
        let bordered = area.height >= n + 2 && area.width >= 12;
        let hint = area.height >= n + 3;
        let h = (n + if bordered { 2 } else { 0 } + u16::from(hint)).min(area.height);
        let w = 42.min(area.width);
        let rect = Rect::new(
            area.x + (area.width - w) / 2,
            area.y + (area.height - h) / 2,
            w,
            h,
        );
        f.render_widget(Clear, rect);
        let inner = if bordered {
            let title = format!("Mode · {}", self.title);
            let title = fit_cells(&title, w as usize - 4);
            let block = Block::bordered()
                .title(format!(" {} ", title.trim_end()))
                .border_style(Style::default().fg(accent));
            let inner = block.inner(rect);
            f.render_widget(block, rect);
            inner
        } else {
            rect
        };

        let visible = (inner.height - u16::from(hint)) as usize;
        if self.sel < self.scroll {
            self.scroll = self.sel;
        } else if visible > 0 && self.sel >= self.scroll + visible {
            self.scroll = self.sel + 1 - visible;
        }
        self.scroll = self.scroll.min(self.options.len().saturating_sub(visible));

        let width = inner.width as usize;
        let mut rows = Vec::new();
        for (i, m) in self
            .options
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(visible)
        {
            let on = *m == self.current;
            let name = format!("{} {}", m.map_or(" ", Mode::icon), modes::label(*m));
            // `fit_cells` pads as well as cuts. 15 = the icon, the longest name, a gap.
            let name_w = width.saturating_sub(4).min(15);
            let name = fit_cells(&name, name_w);
            let about = width.saturating_sub(4 + name_w);
            let bold = if on {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let mut line = Line::from(vec![
                Span::styled(format!("{} ", i + 1), Style::default().fg(accent)),
                Span::styled(name, bold),
                Span::styled(
                    fit_cells(
                        if on && self.untold {
                            modes::UNTOLD
                        } else {
                            modes::about(*m)
                        },
                        about,
                    ),
                    dim,
                ),
                Span::styled(if on { " ✓" } else { "  " }, Style::default().fg(accent)),
            ]);
            if i == self.sel {
                line = line.patch_style(Style::default().add_modifier(Modifier::REVERSED));
            }
            let row = Rect::new(inner.x, inner.y + rows.len() as u16, inner.width, 1);
            f.render_widget(Paragraph::new(line), row);
            rows.push((row, i));
        }
        if hint {
            let y = inner.y + inner.height - 1;
            f.render_widget(
                Paragraph::new(Line::styled(
                    format!("↑↓ Enter · 1-{n} pick · Esc cancel"),
                    dim,
                )),
                Rect::new(inner.x, y, inner.width, 1),
            );
        }
        Drawn { area: rect, rows }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn draw(p: &mut ModePicker, w: u16, h: u16) -> (String, usize) {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut rows = 0;
        term.draw(|f| {
            rows = p
                .draw(f, f.area(), Color::Blue, Style::default())
                .rows
                .len()
        })
        .unwrap();
        let buf = term.backend().buffer().clone();
        let line = |y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>();
        ((0..h).map(line).collect::<Vec<_>>().join("\n"), rows)
    }

    #[test]
    fn it_opens_on_the_current_mode_and_one_key_picks() {
        let mut p = ModePicker::new("id".into(), "t".into(), Some(Mode::Discuss));
        assert_eq!(p.key(KeyCode::Enter), Picked::Set(Some(Mode::Discuss)));
        assert_eq!(p.key(KeyCode::Down), Picked::Open);
        assert_eq!(p.key(KeyCode::Enter), Picked::Set(Some(Mode::Ship)));
        assert_eq!(p.key(KeyCode::Down), Picked::Open, "stops at the end");
        assert_eq!(p.key(KeyCode::Enter), Picked::Set(Some(Mode::Ship)));
        assert_eq!(p.key(KeyCode::Char('1')), Picked::Set(None));
        assert_eq!(
            p.key(KeyCode::Char('2')),
            Picked::Set(Some(Mode::Orchestrator))
        );
        for c in ['0', '6', '9', 'o', 'x'] {
            assert_eq!(p.key(KeyCode::Char(c)), Picked::Open, "{c}");
        }
        assert_eq!(p.key(KeyCode::Esc), Picked::Cancel);
    }

    #[test]
    fn forty_columns_show_every_mode_whole_and_the_current_one_marked() {
        let mut p = ModePicker::new("id".into(), "fix the bug".into(), Some(Mode::Task));
        let (s, rows) = draw(&mut p, 40, 20);
        assert_eq!(rows, 6);
        assert!(s.contains("Mode · fix the bug"), "{s}");
        for m in modes::choices(Some(Mode::Task)) {
            let line = s.lines().find(|l| l.contains(modes::label(m))).unwrap();
            assert!(line.contains(modes::about(m)), "{s}");
            assert_eq!(line.contains('✓'), m == Some(Mode::Task), "{s}");
        }
    }

    #[test]
    fn task_comes_and_goes_with_the_current_mode_while_open() {
        let mut p = ModePicker::new("id".into(), "t".into(), Some(Mode::Task));
        p.set_current(Some(Mode::Ship), false);
        assert_eq!(p.key(KeyCode::Char('6')), Picked::Open);
        assert_eq!(p.key(KeyCode::Enter), Picked::Set(Some(Mode::Ship)));
        p.set_current(Some(Mode::Task), false);
        assert_eq!(p.key(KeyCode::Char('6')), Picked::Set(Some(Mode::Task)));
        assert!(draw(&mut p, 40, 20).0.contains("⚑ Task"));
    }

    #[test]
    fn the_current_row_says_when_claude_was_not_told() {
        let mut p = ModePicker::new("id".into(), "t".into(), None);
        for current in [Some(Mode::Ship), None] {
            p.set_current(current, true);
            let (s, _) = draw(&mut p, 40, 20);
            let told: Vec<&str> = s.lines().filter(|l| l.contains("not told yet")).collect();
            assert_eq!(told.len(), 1, "{s}");
            assert!(told[0].contains(modes::label(current)) && told[0].contains('✓'));
        }
        p.set_current(None, false);
        assert!(!draw(&mut p, 40, 20).0.contains("not told yet"));
    }

    #[test]
    fn a_short_one_scrolls_to_the_selection_and_nothing_panics() {
        let mut p = ModePicker::new("id".into(), "t".into(), Some(Mode::Ship));
        let (s, rows) = draw(&mut p, 40, 3);
        assert_eq!(rows, 3);
        assert!(s.contains("Ship") && !s.contains("None"), "{s}");
        for _ in 0..4 {
            p.step(false);
        }
        let (s, _) = draw(&mut p, 40, 3);
        assert!(s.contains("None") && !s.contains("Ship"), "{s}");
        for (w, h) in [(1, 1), (4, 3), (12, 8), (11, 9), (40, 7), (200, 60)] {
            draw(&mut p, w, h);
        }
    }
}
