//! `hive sleep-view <id>`: what the window of a sleeping conversation shows (`common/asleep.rs`).
//!
//! It opens at the start of Claude's last answer. Enter loads Claude in this same window, and
//! works at once, wherever the text is scrolled to. Nothing else can be typed here.
//!
//! - **It only reads the transcript**, and only its end, going further back when someone
//!   scrolls there: a transcript is tens of MB and there can be 30 of these views.
//! - **It never starts Claude itself.** It runs `hive wake`, which ends this process with its
//!   window's; when it is still here after that, the wake did not happen, and it says why.
//! - **With `--peek` it is a popup** over the window of someone who followed a link to a
//!   conversation that has none (`cli/link.rs`). Enter runs `hive link-open`, and the popup
//!   closes by itself once that is done. Esc closes it too.
//! - What a transcript holds was written by a model, or by whatever it read: no control or
//!   escape sequence of it reaches the terminal ([`clean`]).

use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthChar;

use crate::cli::read::{local_time, one_line, starts_exchange};
use crate::common::asleep::hive_program;
use crate::common::frozen::relative_time;
use crate::common::jsonl::{self, ConversationMessage};
use crate::common::registry::ConversationSidecar;
use crate::common::reports::{short, Inbox, WaitMode};

/// What is read of a transcript first, and at most. The first is more than a screen of
/// messages nearly always.
const FIRST_BYTES: u64 = 256 * 1024;
const MOST_BYTES: u64 = 64 * 1024 * 1024;
/// Past this the first screen no longer waits for a question, only for an answer.
const FAR_BACK: u64 = 4 * 1024 * 1024;
/// How many exchanges are wanted before the first screen is drawn.
const EXCHANGES: usize = 2;
/// Tool calls shown of an unbroken run: the last ones.
const TOOL_RUN: usize = 3;
/// How often the clock, the messages and the state are looked at.
const TICK: Duration = Duration::from_secs(2);
/// The longest line read is easy on the eyes; a wide window leaves the rest empty.
const WIDEST: usize = 110;

/// `peek`: the tmux client whose popup this is.
pub fn run_sleep_view(id: &str, ended: bool, peek: Option<String>) -> Result<()> {
    if ended {
        return say_ended(id);
    }
    let mut view = View::load(id);
    view.peek = peek.map(|client| Peek {
        client,
        state: not_open(id),
        done: false,
    });
    let mut terminal = ratatui::init();
    let _ = crossterm::execute!(
        std::io::stdout(),
        event::EnableMouseCapture,
        event::EnableBracketedPaste
    );
    let done = view.run(&mut terminal);
    let _ = crossterm::execute!(
        std::io::stdout(),
        event::DisableBracketedPaste,
        event::DisableMouseCapture
    );
    ratatui::restore();
    done
}

/// The view ended and Claude did not take its place: it crashed or was killed, maybe with the
/// terminal in its hands. A shell follows, so say what this window was.
fn say_ended(id: &str) -> Result<()> {
    let _ = Command::new("stty").arg("sane").status();
    // The alternate screen, the mouse, pasting, the cursor and the colours.
    print!("\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?25h\x1b[0m\r");
    if !matches!(asleep_since(id), Ok((None, _))) {
        let title = jsonl::latest_transcript(id).and_then(|(_, c)| c.title);
        println!(
            "The view of \"{}\" ended. The conversation still sleeps, nothing is lost:\n\n  \
             hive wake {id}\n\nloads Claude in a window of its own. Opening it from hive's lists \
             shows the view again.\n",
            one_line(&clean(title.as_deref().unwrap_or(short(id))), 80)
        );
    }
    Ok(())
}

/// Since when it sleeps (`None` = it doesn't), and what it waits for with `hive wait`.
fn asleep_since(id: &str) -> Result<(Option<String>, Option<&'static str>)> {
    let mut all = ConversationSidecar::load_strict()?.conversations;
    let Some(o) = all.remove(id) else {
        return Ok((None, None));
    };
    let waits = o.wait.filter(|w| w.armed).map(|w| match w.mode {
        WaitMode::All => "wakes when all it spawned are done",
        WaitMode::Any => "wakes when one it spawned is done",
        WaitMode::Reply => "wakes when its question is answered",
    });
    Ok((o.asleep.map(|a| a.at), waits))
}

/// How a conversation that is in no window stands, for the popup. An asleep one says it itself.
fn not_open(id: &str) -> String {
    let frozen = crate::common::frozen::FrozenState::load();
    if let Some(f) = frozen.get(id) {
        let note = one_line(&clean(&f.note), 100);
        let note = Some(note).filter(|n| !n.is_empty());
        let note = note.map(|n| format!(": {n}")).unwrap_or_default();
        return format!("frozen {}{note}", relative_time(&f.frozen_at));
    }
    let last = jsonl::latest_transcript(id).and_then(|(_, c)| Some(c.last_activity()?.to_string()));
    match last {
        Some(at) => format!("closed · last used {}", relative_time(&at)),
        None => "closed".into(),
    }
}

// ── State ───────────────────────────────────────────────────────────────────

/// The view as a popup.
struct Peek {
    client: String,
    state: String,
    /// It was closed, or the conversation was reopened.
    done: bool,
}

struct View {
    id: String,
    peek: Option<Peek>,
    title: String,
    place: String,
    transcript: Option<PathBuf>,
    /// How much of the transcript's end is read, and whether nothing before it will be: that is
    /// all of it, or the most that is read, or it can't be read.
    bytes: u64,
    whole: bool,
    messages: Vec<ConversationMessage>,
    /// The lines for `width`, and where Claude's last answer begins in them.
    lines: Vec<Line<'static>>,
    answer: usize,
    width: usize,
    height: usize,
    /// The first line on the screen. `None`: not scrolled yet, so where it opens.
    top: Option<usize>,
    since: Option<String>,
    waits: Option<&'static str>,
    waiting: usize,
    notice: Option<String>,
    waking: Option<(Child, Instant)>,
    overlay_seen: Option<SystemTime>,
}

impl View {
    fn load(id: &str) -> View {
        let found = jsonl::latest_transcript(id);
        let conv = found.as_ref().map(|(_, c)| c);
        let title = conv.and_then(|c| c.title.clone());
        let cwd = conv.and_then(|c| c.cwd.clone()).unwrap_or_default();
        let mut view = View {
            id: id.to_string(),
            peek: None,
            title: one_line(&clean(title.as_deref().unwrap_or("(untitled)")), 200),
            place: one_line(&clean(&crate::common::projects::abbrev_home(&cwd)), 200),
            transcript: found.map(|(p, _)| p),
            bytes: FIRST_BYTES,
            whole: false,
            messages: Vec::new(),
            lines: Vec::new(),
            answer: 0,
            width: 0,
            height: 0,
            top: None,
            since: None,
            waits: None,
            waiting: 0,
            notice: None,
            waking: None,
            overlay_seen: None,
        };
        view.read();
        // Until there is an answer with the question before it. A question far back is not
        // waited for: scrolling up reads on.
        while !view.whole
            && !view.enough()
            && (view.bytes < FAR_BACK || view.last_answer().is_none())
        {
            view.bytes *= 2;
            view.read();
        }
        view.look();
        view
    }

    fn enough(&self) -> bool {
        let asked = |m: &&ConversationMessage| m.role == "user" && starts_exchange(&m.text);
        self.messages.iter().filter(asked).count() >= EXCHANGES && self.last_answer().is_some()
    }

    fn read(&mut self) {
        let Some(path) = &self.transcript else {
            self.whole = true;
            self.notice = Some("its transcript was not found".into());
            return;
        };
        match jsonl::read_tail_messages(path, self.bytes) {
            Ok((mut messages, whole)) => {
                messages.retain(|m| !m.injected);
                self.messages = messages;
                self.whole = whole || self.bytes >= MOST_BYTES;
            }
            Err(e) => {
                self.whole = true;
                self.notice = Some(format!("its transcript can't be read: {e}"));
            }
        }
    }

    fn last_answer(&self) -> Option<usize> {
        self.messages
            .iter()
            .rposition(|m| m.role == "assistant" && !m.text.trim().is_empty())
    }

    /// Since when it sleeps and what waits for it. The overlay is parsed when it changed only.
    fn look(&mut self) {
        let file = crate::common::persistence::cache_dir().map(|d| d.join("conversations.json"));
        let changed = file.and_then(|f| std::fs::metadata(f).ok()?.modified().ok());
        if changed.is_none() || changed != self.overlay_seen {
            self.overlay_seen = changed;
            match asleep_since(&self.id) {
                Ok((since, waits)) => (self.since, self.waits) = (since, waits),
                // Not "awake": what was known stays.
                Err(e) => self.notice = Some(one_line(&e.to_string(), 300)),
            }
        }
        self.waiting = Inbox::of(&self.id).map_or(0, |i| i.unannounced());
    }

    /// Lay the messages out for the screen's width.
    fn lay_out(&mut self, width: usize) {
        self.width = width;
        let (lines, answer) = lines_of(&self.messages, self.last_answer(), width);
        self.lines = lines;
        self.answer = answer;
    }

    fn last_top(&self) -> usize {
        self.lines.len().saturating_sub(self.height)
    }

    /// Where it opens: the start of the answer at the top. A short one has room above it for
    /// what was asked, so then the end of the text is at the bottom.
    fn first_top(&self) -> usize {
        self.answer.min(self.last_top())
    }

    fn scroll(&mut self, by: isize) {
        let top = self.top.unwrap_or_else(|| self.first_top());
        let mut to = top.saturating_add_signed(by).min(self.last_top());
        // At the start of what is read: read further back, and stay on the same text.
        if by < 0 && to == 0 && !self.whole {
            let below = self.lines.len() - top.min(self.lines.len());
            self.bytes *= 2;
            self.read();
            self.lay_out(self.width);
            let same = self.lines.len().saturating_sub(below);
            to = same.saturating_add_signed(by).min(self.last_top());
        }
        self.top = Some(to);
    }

    fn wake(&mut self) {
        use std::os::unix::process::CommandExt;
        if self.waking.is_some() {
            return;
        }
        let mut c = Command::new(hive_program());
        match &self.peek {
            Some(p) => c.args(["link-open", "--client", &p.client, &self.id]),
            None => c.args(["wake", &self.id]),
        };
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Out of this terminal: it goes on when the window's processes are ended.
        // SAFETY: `setsid` is async-signal-safe, and nothing else runs between fork and exec.
        unsafe {
            c.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        match c.spawn() {
            Ok(child) => {
                self.notice = None;
                self.waking = Some((child, Instant::now()));
            }
            Err(e) => self.notice = Some(format!("hive can't be run ({e}): {}", self.by_hand())),
        }
    }

    /// What loads Claude without hive.
    fn by_hand(&self) -> String {
        format!("claude --resume {}", self.id)
    }

    /// The wake ended and this process did not: it runs elsewhere, or it failed. In a popup that
    /// is how it always ends, and success closes the popup.
    fn wake_ended(&mut self) {
        let Some((child, _)) = &mut self.waking else {
            return;
        };
        let Ok(Some(status)) = child.try_wait() else {
            return;
        };
        if let Some(p) = self.peek.as_mut().filter(|_| status.success()) {
            p.done = true;
            return;
        }
        let mut said = String::new();
        let from: Option<&mut dyn Read> = match (&mut child.stdout, &mut child.stderr) {
            (Some(out), _) if status.success() => Some(out),
            (_, Some(err)) => Some(err),
            _ => None,
        };
        if let Some(from) = from {
            let _ = from.read_to_string(&mut said);
        }
        let line = said.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("");
        let line = one_line(&clean(line.trim_start_matches("Error: ")), 300);
        self.notice = Some(if line.is_empty() {
            format!("Claude was not loaded: {}", self.by_hand())
        } else {
            line
        });
        self.waking = None;
        self.overlay_seen = None;
        self.look();
    }

    fn run(&mut self, terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
        let mut looked = Instant::now();
        while !self.peek.as_ref().is_some_and(|p| p.done) {
            terminal.draw(|f| self.draw(f))?;
            let wait = if self.waking.is_some() {
                Duration::from_millis(150)
            } else {
                TICK
            };
            if event::poll(wait)? {
                match event::read()? {
                    Event::Key(k) if k.kind != KeyEventKind::Release => {
                        self.key(k.code, k.modifiers)
                    }
                    Event::Mouse(m) => match m.kind {
                        MouseEventKind::ScrollUp => self.scroll(-3),
                        MouseEventKind::ScrollDown => self.scroll(3),
                        _ => {}
                    },
                    // Not taken for keys: a line break in it is no Enter.
                    Event::Paste(_) => self.notice = Some(TYPE_AFTER.into()),
                    _ => {}
                }
            }
            self.wake_ended();
            if looked.elapsed() >= TICK {
                looked = Instant::now();
                self.look();
            }
        }
        Ok(())
    }

    fn key(&mut self, code: KeyCode, with: KeyModifiers) {
        // Its window is about to be Claude's.
        if self.waking.is_some() {
            return;
        }
        let page = self.height.saturating_sub(2).max(1) as isize;
        let ctrl = with.contains(KeyModifiers::CONTROL);
        if let Some(p) = &mut self.peek {
            if matches!(code, KeyCode::Esc | KeyCode::Char('q'))
                || (ctrl && code == KeyCode::Char('c'))
            {
                p.done = true;
                return;
            }
        }
        match code {
            KeyCode::Enter => self.wake(),
            KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
            KeyCode::PageUp | KeyCode::Char('b') => self.scroll(-page),
            KeyCode::Char('u') if ctrl => self.scroll(-page / 2),
            KeyCode::Char('d') if ctrl => self.scroll(page / 2),
            KeyCode::PageDown | KeyCode::Char(' ' | 'f') => self.scroll(page),
            KeyCode::Home | KeyCode::Char('g') => self.top = None,
            KeyCode::End | KeyCode::Char('G') => self.top = Some(self.last_top()),
            KeyCode::Char(_) => self.notice = Some(TYPE_AFTER.into()),
            _ => {}
        }
    }

    // ── Drawing ─────────────────────────────────────────────────────────────

    fn draw(&mut self, frame: &mut ratatui::Frame) {
        let [head, body, foot] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .areas(frame.area());
        self.height = body.height as usize;
        let width = (body.width as usize).saturating_sub(2).clamp(10, WIDEST);
        if width != self.width {
            // Other line breaks: the same share of the text.
            let at = self.top.map(|t| t as f64 / self.lines.len().max(1) as f64);
            self.lay_out(width);
            self.top = at.map(|share| (share * self.lines.len() as f64) as usize);
        }
        let top = self
            .top
            .unwrap_or_else(|| self.first_top())
            .min(self.last_top());

        let dim = Style::default().add_modifier(Modifier::DIM);
        let mut state = match self.since.as_deref().map(relative_time) {
            Some(t) => match t.strip_suffix(" ago") {
                Some(t) => format!("asleep for {t}"),
                None => "asleep".to_string(),
            },
            None => match &self.peek {
                Some(p) => p.state.clone(),
                None => "not asleep any more: it was woken, closed or frozen elsewhere".into(),
            },
        };
        if let Some(waits) = self.waits {
            state.push_str(&format!(" · {waits}"));
        }
        if !self.place.is_empty() {
            state.push_str(&format!(" · {}", self.place));
        }
        let mut second = vec![
            Span::styled("  ● ", Style::default().fg(Color::DarkGray)),
            Span::styled(state, dim),
        ];
        if self.waiting > 0 {
            let (n, s) = (self.waiting, if self.waiting == 1 { "" } else { "s" });
            second.push(Span::styled(
                format!(" · {n} message{s} waiting for it"),
                Style::default().fg(Color::Yellow),
            ));
        }
        let title = Span::styled(
            format!("  {}", self.title),
            Style::default().add_modifier(Modifier::BOLD),
        );
        let head_lines = vec![Line::from(title), Line::from(second)];
        frame.render_widget(Paragraph::new(head_lines), head);

        let shown = self.lines.iter().skip(top).take(self.height).cloned();
        frame.render_widget(Paragraph::new(shown.collect::<Vec<_>>()), body);

        let above = match (top, self.whole) {
            (0, true) => "",
            _ => "  ↑ earlier",
        };
        let below = if top < self.last_top() {
            "  ↓ more"
        } else {
            ""
        };
        let keys = match &self.waking {
            Some((_, since)) => {
                let dots = ".".repeat(1 + since.elapsed().as_millis() as usize / 300 % 3);
                Line::from(Span::styled(
                    format!("  Loading Claude{dots}"),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ))
            }
            None => Line::from(vec![
                Span::styled(
                    "  Enter",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(match self.peek {
                    Some(_) => " reopens it  ·  Esc closes this",
                    None => " loads Claude",
                }),
                Span::styled("  ·  ↑↓ PgUp PgDn scroll  g answer  G end", dim),
                Span::styled(format!("{above}{below}"), dim),
            ]),
        };
        let notice = self.notice.clone().unwrap_or_default();
        let notice = Line::from(Span::styled(
            format!("  {notice}"),
            Style::default().fg(Color::Yellow),
        ));
        frame.render_widget(Paragraph::new(vec![notice, keys]), foot);
    }
}

const TYPE_AFTER: &str = "Nothing can be typed here: Enter loads Claude first.";

// ── Text ────────────────────────────────────────────────────────────────────

/// The messages as lines of at most `width` cells, and the line where message `answer` begins.
fn lines_of(
    messages: &[ConversationMessage],
    answer: Option<usize>,
    width: usize,
) -> (Vec<Line<'static>>, usize) {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut at = 0;
    let mut tools: Vec<String> = Vec::new();
    let flush = |tools: &mut Vec<String>, out: &mut Vec<Line<'static>>| {
        if tools.is_empty() {
            return;
        }
        let hidden = tools.len().saturating_sub(TOOL_RUN);
        if hidden > 0 {
            let s = if hidden == 1 { "" } else { "s" };
            out.push(Line::styled(
                format!("    … {hidden} earlier tool call{s}"),
                dim,
            ));
        }
        for t in tools.drain(..).skip(hidden) {
            out.push(Line::styled(format!("    · {t}"), dim));
        }
        out.push(Line::default());
    };
    for (i, m) in messages.iter().enumerate() {
        let text = clean(m.text.trim());
        if !text.is_empty() {
            flush(&mut tools, &mut out);
            if Some(i) == answer {
                at = out.len();
            }
            let user = m.role == "user";
            let (sign, who, colour) = if user {
                ("❯", "You", Color::Cyan)
            } else {
                ("●", "Claude", Color::Green)
            };
            let when = m.at.as_deref().map(local_time).unwrap_or_default();
            out.push(Line::from(vec![
                Span::styled(
                    format!("  {sign} {who}"),
                    Style::default().fg(colour).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("  {when}"), dim),
            ]));
            let style = if user {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default()
            };
            for line in text.lines() {
                for piece in wrap(line, width.saturating_sub(4)) {
                    out.push(Line::styled(format!("    {piece}"), style));
                }
            }
            out.push(Line::default());
        }
        if let Some(t) = &m.task {
            let what = format!("background task {}: {}", t.status, t.summary);
            tools.push(one_line(&clean(&what), width.saturating_sub(8)));
        }
        for t in &m.tools {
            let what = format!("{} {}", t.name, t.summary);
            tools.push(one_line(&clean(&what), width.saturating_sub(8)));
        }
    }
    flush(&mut tools, &mut out);
    if out.is_empty() {
        out.push(Line::styled("    (no messages)", dim));
    }
    (out, at)
}

/// `text` without anything a terminal acts on: whole escape sequences first, so that no
/// `[31m` is left of one, then every other control character, and the marks that turn the
/// direction of the text around.
fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\u{1b}' => match chars.peek() {
                // CSI: up to its last character. OSC, DCS and the like: up to BEL or ESC \.
                Some('[') => {
                    chars.next();
                    skip_csi(&mut chars);
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    skip_string(&mut chars);
                }
                Some(c) if *c != '\n' => drop(chars.next()),
                _ => {}
            },
            '\u{9b}' => skip_csi(&mut chars),
            '\u{9d}' | '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
            c if c.is_control() => {}
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{200e}' | '\u{200f}' => {}
            c => out.push(c),
        }
    }
    out
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

fn skip_csi(chars: &mut Chars) {
    // Only what a sequence is made of: an unfinished one doesn't eat the text after it.
    while let Some(c) = chars.next_if(|c| ('\u{20}'..='\u{7e}').contains(c)) {
        if ('\u{40}'..='\u{7e}').contains(&c) {
            return;
        }
    }
}

fn skip_string(chars: &mut Chars) {
    // One line at most: an unfinished one doesn't eat the rest of the message.
    while let Some(c) = chars.next_if(|c| *c != '\n') {
        if c == '\u{7}' || c == '\u{9c}' {
            return;
        }
        if c == '\u{1b}' {
            chars.next_if_eq(&'\\');
            return;
        }
    }
}

/// `line` in pieces of at most `width` cells, broken at spaces where there are some. The
/// pieces after the first keep its indent, so that a list item or code stays readable.
fn wrap(line: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let cells = |s: &str| s.chars().map(|c| c.width().unwrap_or(0)).sum::<usize>();
    let line = line.trim_end();
    if cells(line) <= width {
        return vec![line.to_string()];
    }
    let indent: String = line.chars().take_while(|c| *c == ' ').collect();
    let indent = if cells(&indent) * 2 > width {
        String::new()
    } else {
        indent
    };
    let mut out = Vec::new();
    let mut now = String::new();
    let mut used = 0;
    for c in line.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            // The last space that is not in the indent.
            let text = now.trim_start().len();
            let cut = now.rfind(' ').filter(|i| *i > now.len() - text && c != ' ');
            let rest = cut.map(|i| now.split_off(i + 1)).unwrap_or_default();
            out.push(std::mem::take(&mut now).trim_end().to_string());
            now = format!("{indent}{rest}");
            used = cells(&now);
            if c == ' ' {
                continue;
            }
        }
        now.push(c);
        used += w;
    }
    if !now.trim().is_empty() {
        out.push(now.trim_end().to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn message(role: &str, text: &str) -> ConversationMessage {
        ConversationMessage {
            role: role.into(),
            text: text.into(),
            tools: Vec::new(),
            task: None,
            at: None,
            injected: false,
        }
    }

    fn view(messages: Vec<ConversationMessage>) -> View {
        View {
            id: "5288e0bc-4a76-4601-b749-ff96f483417a".into(),
            peek: None,
            title: "Fix the parser".into(),
            place: "~/p".into(),
            transcript: None,
            bytes: 0,
            whole: true,
            messages,
            lines: Vec::new(),
            answer: 0,
            width: 0,
            height: 0,
            top: None,
            since: Some(String::new()),
            waits: None,
            waiting: 0,
            notice: None,
            waking: None,
            overlay_seen: None,
        }
    }

    fn screen(v: &mut View, w: u16, h: u16) -> Vec<String> {
        let mut t = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| v.draw(f)).unwrap();
        let b = t.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| b[(x, y)].symbol()).collect::<String>())
            .map(|l| l.trim_end().to_string())
            .collect()
    }

    fn numbered(what: &str, n: usize) -> String {
        let l: Vec<String> = (1..=n).map(|i| format!("{what} {i}")).collect();
        l.join("\n")
    }

    #[test]
    fn it_opens_at_the_start_of_the_last_answer() {
        let mut v = view(vec![
            message("user", "first question"),
            message("assistant", &numbered("old", 40)),
            message("user", "second question"),
            message("assistant", &numbered("new", 60)),
        ]);
        let s = screen(&mut v, 80, 20);
        assert!(s[0].contains("Fix the parser"));
        assert!(s[1].contains("asleep"));
        assert!(s[3].contains("● Claude"), "{s:#?}");
        assert_eq!(s[4].trim(), "new 1");
        assert!(s[19].contains("Enter loads Claude") && s[19].contains("↓ more"));
        // Up shows what was asked, and `g` goes back.
        v.key(KeyCode::Up, KeyModifiers::NONE);
        v.key(KeyCode::PageUp, KeyModifiers::NONE);
        assert!(screen(&mut v, 80, 20)
            .iter()
            .any(|l| l.contains("second question")));
        v.key(KeyCode::Char('g'), KeyModifiers::NONE);
        assert_eq!(screen(&mut v, 80, 20)[4].trim(), "new 1");
        v.key(KeyCode::Char('G'), KeyModifiers::NONE);
        assert!(screen(&mut v, 80, 20).iter().any(|l| l.contains("new 60")));
    }

    #[test]
    fn a_short_answer_is_shown_with_what_was_asked() {
        let mut v = view(vec![
            message("assistant", &numbered("old", 40)),
            message("user", "a question"),
            message("assistant", "yes"),
        ]);
        let s = screen(&mut v, 80, 20);
        assert!(s.iter().any(|l| l.contains("a question")));
        assert!(s.iter().any(|l| l.trim() == "yes"));
    }

    /// Scrolling up reads further back, and the text on the screen stays where it was.
    #[test]
    fn scrolling_up_reads_on_to_the_first_message() {
        let path = std::env::temp_dir().join(format!("hive-view-{}.jsonl", std::process::id()));
        let line = |role: &str, content: serde_json::Value| {
            serde_json::json!({"type": role, "message": {"content": content}}).to_string()
        };
        let mut all = Vec::new();
        for i in 1..=60 {
            all.push(line("user", format!("question {i}").into()));
            let big = "x".repeat(20_000);
            all.push(line(
                "user",
                serde_json::json!([{"type": "tool_result", "content": big}]),
            ));
            let text = serde_json::json!([{"type": "text", "text": format!("answer {i}")}]);
            all.push(line("assistant", text));
        }
        std::fs::write(&path, all.join("\n")).unwrap();
        let mut v = View {
            transcript: Some(path.clone()),
            whole: false,
            bytes: FIRST_BYTES,
            ..view(Vec::new())
        };
        v.read();
        let s = screen(&mut v, 80, 20);
        assert!(s.iter().any(|l| l.contains("answer 60")), "{s:#?}");
        assert!(!v.whole);
        let mut last = s;
        for _ in 0..600 {
            v.key(KeyCode::Up, KeyModifiers::NONE);
            let s = screen(&mut v, 80, 20);
            // One line down, or it was at the top.
            assert!(s[4..17] == last[3..16] || s == last, "{last:#?}\n{s:#?}");
            last = s;
        }
        assert!(v.whole && last[4].contains("question 1"), "{last:#?}");
        std::fs::remove_file(&path).unwrap();
        v.read();
        assert!(v.notice.unwrap().contains("can't be read"));
    }

    #[test]
    fn typed_and_pasted_text_only_says_what_enter_does() {
        let mut v = view(vec![message("assistant", "yes")]);
        v.key(KeyCode::Char('h'), KeyModifiers::NONE);
        assert!(v.waking.is_none() && v.notice.as_deref() == Some(TYPE_AFTER));
    }

    #[test]
    fn only_the_popup_closes_by_a_key_and_it_says_how_the_conversation_stands() {
        let mut v = view(vec![message("assistant", "done")]);
        v.key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(v.peek.is_none());
        v.since = None; // not one that sleeps
        v.peek = Some(Peek {
            client: "/dev/ttys001".into(),
            state: "frozen 2d ago: after the release".into(),
            done: false,
        });
        let text = screen(&mut v, 90, 12).join("\n");
        assert!(text.contains("frozen 2d ago: after the release"), "{text}");
        assert!(
            text.contains("Enter reopens it") && text.contains("Esc closes this"),
            "{text}"
        );
        v.key(KeyCode::Down, KeyModifiers::NONE);
        assert!(!v.peek.as_ref().unwrap().done);
        v.key(KeyCode::Esc, KeyModifiers::NONE);
        assert!(v.peek.as_ref().unwrap().done && v.waking.is_none());
    }

    #[test]
    fn tiny_windows_and_empty_conversations_do_not_panic() {
        for (w, h) in [(1, 1), (5, 3), (12, 6), (300, 80)] {
            screen(&mut view(Vec::new()), w, h);
            screen(
                &mut view(vec![message("assistant", &numbered("x", 9))]),
                w,
                h,
            );
        }
    }

    #[test]
    fn nothing_a_terminal_acts_on_is_drawn() {
        assert_eq!(clean("a\x1b[31mred\x1b[0m b"), "ared b");
        assert_eq!(clean("\x1b]0;title\x07x\x1b]52;c;aGk=\x1b\\y"), "xy");
        assert_eq!(clean("\u{9b}2Jx\u{9d}0;t\u{9c}y\x08\r\x7f"), "xy");
        assert_eq!(clean("\x1bcx\x1b(0y"), "x0y");
        assert_eq!(clean("a\u{202e}b\u{2066}c"), "abc");
        assert_eq!(clean("a\tb\nc"), "a    b\nc");
        // One that never ends costs its own line.
        assert_eq!(clean("\x1b]0;no end\nnext"), "\nnext");
        assert_eq!(clean("\x1b[12\nnext"), "\nnext");
        assert_eq!(clean("end\x1b"), "end");
        let mut v = view(vec![message("assistant", "\x1b[2J\x1b]0;x\x07hello")]);
        assert!(screen(&mut v, 60, 12).iter().any(|l| l.trim() == "hello"));
    }

    #[test]
    fn long_lines_break_at_spaces_and_keep_their_indent() {
        assert_eq!(wrap("one two three", 8), ["one two", "three"]);
        assert_eq!(
            wrap("  - one two three", 9),
            ["  - one", "  two", "  three"]
        );
        assert_eq!(wrap("abcdefghij", 4), ["abcd", "efgh", "ij"]);
        assert_eq!(wrap("漢字漢字", 4), ["漢字", "漢字"]);
        assert_eq!(wrap("", 4), [""]);
        assert_eq!(wrap("aaaa bbbb", 4), ["aaaa", "bbbb"]);
        for w in 1..12 {
            for piece in wrap("    let x = compute(a, b);  // why", w) {
                assert!(piece.chars().count() <= w, "{w}: {piece:?}");
            }
        }
    }
}
