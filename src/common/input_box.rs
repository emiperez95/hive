//! Is Claude's input box empty? Read off the screen, for a step that would lose a draft.
//!
//! Nothing outside Claude records a draft, so the pane is captured with its styles
//! (`capture-pane -e`) and the box is looked for (measured with 2.1.358):
//!
//! ```text
//!                                          draft stashed      ← only with a stashed draft
//! ────────────────────────────────────────── Title ─          ← a rule, the title in it
//! ❯ first line of the draft
//!   more lines of it
//! ─────────────────────────────────────────────────           ← a rule
//!   ⏵⏵ auto mode on (shift+tab to cycle)
//! ```
//!
//! A suggestion stands where a draft would, in dim text (SGR 2). It is not one.
//!
//! **Everything that is not certainly an empty box is an error**, with the reason: no box (a
//! dialog is open), another prompt sign (`!`, shell mode), a layout of a later Claude.

/// One character of the screen, with the two styles that matter here.
#[derive(Debug, Clone, Copy)]
struct Cell {
    c: char,
    dim: bool,
    inverse: bool,
}

/// A rule is at least this many `─`: the box is as wide as the pane.
const RULE_MIN: usize = 8;

/// The two errors that say a message is waiting to be sent. Never with its text.
pub const DRAFT: &str = "its input box holds a draft";
pub const STASHED: &str = "it holds a stashed draft (Ctrl+S)";

/// `Ok` when `screen` (from `capture-pane -e -p`) shows an empty input box.
pub fn check_empty(screen: &str) -> Result<(), String> {
    let lines = cells(screen);
    let rules: Vec<usize> = (0..lines.len()).filter(|&i| is_rule(&lines[i])).collect();
    let [.., top, bottom] = rules[..] else {
        return Err("its input box is not on the screen".into());
    };
    let inside = &lines[top + 1..bottom];
    let Some((first, more)) = inside.split_first() else {
        return Err("its input box is not on the screen".into());
    };
    let mut first = first.iter();
    match first.next().map(|x| x.c) {
        Some('❯') => {}
        Some('!') => return Err("its input box is in shell mode".into()),
        _ => return Err("its input box is not on the screen".into()),
    }
    let rest: Vec<Cell> = first.copied().collect();
    if !only_a_suggestion(&rest) || !more.iter().all(|l| only_dim(l)) {
        return Err(DRAFT.into());
    }
    // The hint stands right above the box, whose own text is then empty.
    let above = lines[..top].iter().rev().take(2);
    if above.map(|l| text(l)).any(|t| t.contains("stashed")) {
        return Err(STASHED.into());
    }
    Ok(())
}

fn text(line: &[Cell]) -> String {
    line.iter().map(|x| x.c).collect()
}

fn is_rule(line: &[Cell]) -> bool {
    line.len() >= RULE_MIN && line[..RULE_MIN].iter().all(|x| x.c == '─')
}

fn only_dim(line: &[Cell]) -> bool {
    line.iter().all(|x| x.c.is_whitespace() || x.dim)
}

/// Dim text, or none. Claude may draw its own cursor, one inverse cell: over a space it
/// says nothing, and on a letter that letter is the suggestion's first only when dim text
/// follows. A draft of one letter with the cursor on it has none.
fn only_a_suggestion(rest: &[Cell]) -> bool {
    let from = rest
        .iter()
        .position(|x| !x.c.is_whitespace())
        .unwrap_or(rest.len());
    match &rest[from..] {
        [cursor, tail @ ..] if cursor.inverse && !cursor.dim => {
            only_dim(tail) && tail.iter().any(|x| !x.c.is_whitespace())
        }
        all => only_dim(all),
    }
}

/// The screen as styled characters. The styles run on from one line to the next, as in what
/// tmux prints.
fn cells(screen: &str) -> Vec<Vec<Cell>> {
    let (mut dim, mut inverse) = (false, false);
    screen
        .lines()
        .map(|line| {
            let mut out = Vec::new();
            let mut chars = line.chars();
            while let Some(c) = chars.next() {
                if c != '\u{1b}' {
                    out.push(Cell { c, dim, inverse });
                    continue;
                }
                // tmux writes `ESC [ … m`, `ESC ( 0` for its line drawing, and a link as
                // `ESC ] … ESC \`.
                match chars.next() {
                    Some('[') => {}
                    Some(']') => {
                        chars.by_ref().find(|c| matches!(c, '\u{1b}' | '\u{7}'));
                        if chars.as_str().starts_with('\\') {
                            chars.next();
                        }
                        continue;
                    }
                    _ => {
                        chars.next();
                        continue;
                    }
                }
                let mut args = String::new();
                let end = chars.by_ref().find(|c| {
                    let last = ('\u{40}'..='\u{7e}').contains(c);
                    if !last {
                        args.push(*c);
                    }
                    last
                });
                if end == Some('m') {
                    apply(&args, &mut dim, &mut inverse);
                }
            }
            out
        })
        .collect()
}

/// One `ESC [ <args> m`. The numbers of a colour (`38;5;2`) are not styles.
fn apply(args: &str, dim: &mut bool, inverse: &mut bool) {
    let mut n = args.split(';').map(|a| a.split(':').next().unwrap_or(""));
    while let Some(a) = n.next() {
        match a {
            "" | "0" => (*dim, *inverse) = (false, false),
            "2" => *dim = true,
            "22" => *dim = false,
            "7" => *inverse = true,
            "27" => *inverse = false,
            // `38:5:2` has its numbers in the same argument, and nothing follows it.
            "38" | "48" | "58" if !args.contains(':') => {
                let skip = match n.next() {
                    Some("5") => 1,
                    Some("2") => 3,
                    _ => 0,
                };
                n.by_ref().take(skip).for_each(drop);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "\x1b[38;5;244m────────────────────────────────";

    /// A screen as `capture-pane -e -p` gave it, with `inside` in the box.
    fn screen(above: &str, inside: &str) -> String {
        format!(
            "\x1b[38;5;231m⏺ \x1b[39mDone.\n{above}\n{RULE} Sleep probe ─\n\x1b[39m{inside}\n\
             {RULE}\n  \x1b[38;5;220m⏵⏵ auto mode on \x1b[38;5;248m(shift+tab to cycle)\x1b[39m\n"
        )
    }

    #[test]
    fn an_empty_box_and_a_suggestion_are_empty() {
        assert_eq!(check_empty(&screen("", "❯\u{a0}")), Ok(()));
        let hint = "❯\u{a0}\x1b[2mTry \"how does <filepath> work?\"\x1b[0m";
        assert_eq!(check_empty(&screen("", hint)), Ok(()));
        // A suggestion of two lines.
        let two = "❯\u{a0}\x1b[2mrun the tests and\n  fix them\x1b[0m";
        assert_eq!(check_empty(&screen("", two)), Ok(()));
        // Claude's own cursor, on its first letter, and on nothing.
        let cursor = "❯\u{a0}\x1b[7mT\x1b[0;2mry it\x1b[0m";
        assert_eq!(check_empty(&screen("", cursor)), Ok(()));
        assert_eq!(check_empty(&screen("", "❯\u{a0}\x1b[7m \x1b[0m")), Ok(()));
        // A link, as tmux writes it, says nothing by itself.
        let link = "\x1b]8;;https://x.y/\x1b\\PR #45\x1b]8;;\x1b\\";
        assert_eq!(check_empty(&screen(link, "\x1b]8;;\x07❯\u{a0}")), Ok(()));
        let paste = "\x1b[38;5;248mctrl+y to paste deleted text\x1b[39m";
        assert_eq!(check_empty(&screen(paste, "❯\u{a0}")), Ok(()));
    }

    #[test]
    fn a_draft_is_found_in_every_form() {
        for draft in [
            "❯\u{a0}hello",
            "❯\u{a0}\n  second line only",
            "❯\u{a0}line one\n  line two",
            "❯\u{a0}[Image #1]",
            // The cursor at its start, and a draft of one letter under the cursor.
            "❯\u{a0}\x1b[7mh\x1b[0mello",
            "❯\u{a0}\x1b[7mh\x1b[0m",
            // Text in a colour whose number is 2 is not dim.
            "❯\u{a0}\x1b[38;5;2mhello\x1b[39m",
            "❯\u{a0}\x1b[38;2;2;2;2mhello\x1b[39m",
            // Dim, then not.
            "❯\u{a0}\x1b[2mTry\x1b[22m this",
        ] {
            let got = check_empty(&screen("", draft));
            assert_eq!(got, Err("its input box holds a draft".into()), "{draft:?}");
        }
        let hint = "              \x1b[38;5;248mdraft stashed\x1b[39m";
        let got = check_empty(&screen(hint, "❯\u{a0}")).unwrap_err();
        assert!(got.contains("stashed"), "{got}");
    }

    #[test]
    fn what_is_not_an_input_box_is_not_an_empty_one() {
        assert!(check_empty("").is_err());
        assert!(check_empty("$ ls\nCargo.toml\n$ ").is_err());
        assert!(check_empty(&screen("", "! \x1b[2mTry it\x1b[0m")).is_err());
        assert!(check_empty(&screen("", "> ")).is_err());
        // A dialog, which has a rule above it and none below.
        let dialog = format!("{RULE}\n Trust this folder?\n ❯ No, exit\n   Yes, I trust it\n");
        assert!(check_empty(&dialog).is_err());
        // The same under text that looks like a box: Claude quoted one.
        assert!(check_empty(&format!("{RULE}\n❯ \n{RULE}\nsome text\n{dialog}")).is_err());
        assert!(check_empty(&format!("{RULE}\n{RULE}\n")).is_err());
    }
}
