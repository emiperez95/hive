//! Links to conversations: `http://localhost:<port>/c/<id>`, the address that Claude writes
//! and a click goes to (docs/links.md).
//!
//! **An address is untrusted.** Any page, file or email that Claude quotes can hold one, with
//! any text on it. [`parse`] takes the one exact form and gives back a full, plain id. Nothing
//! else of an address is used, and what the link says is never read.

use crate::common::process::is_uuidish;

/// The longest text of a link, in characters.
const LONGEST: usize = 80;

/// The address of conversation `id`: the dashboard's own page for it, so that it also works
/// in a browser. `port` is `[web] port`.
pub fn address(id: &str, port: u16) -> String {
    format!("http://localhost:{port}/c/{id}")
}

/// The conversation that `address` names, when it is exactly what [`address`] makes.
pub fn parse(address: &str, port: u16) -> Option<&str> {
    let id = address.strip_prefix(&format!("http://localhost:{port}/c/"))?;
    is_uuidish(id).then_some(id)
}

/// What tmux asks of the address under the mouse: the form that [`parse`] takes, and no more. A
/// click that matches is hive's alone, so the program in the pane must lose no other link by it;
/// and nothing that a shell or tmux reads as more than text gets into the command. Spelled
/// out: a `}` of a `{8}` would end tmux's format.
pub fn tmux_pattern(port: u16) -> String {
    let hex = |n: usize| "[0-9a-fA-F]".repeat(n);
    let id = [8, 4, 4, 4, 12].map(hex).join("-");
    format!("^http://localhost:{port}/c/{id}$")
}

/// A Markdown link with the title as its text.
pub fn markdown(title: &str, id: &str, port: u16) -> String {
    // No escapes: the phone page's renderer knows none, so what would end the text, or be
    // read as formatting or as a table's border, is replaced.
    let words: Vec<&str> = title.split_whitespace().collect();
    let text: String = words
        .join(" ")
        // An address in a title would be a link inside the link.
        .replace("https://", "")
        .replace("http://", "")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\\' | '*' | '~'))
        .take(LONGEST)
        .map(|c| match c {
            '[' | '<' => '(',
            ']' | '>' => ')',
            '`' => '\'',
            '|' => '/',
            '_' => '-',
            c => c,
        })
        .collect();
    let text = match text.trim() {
        "" => crate::common::reports::short(id),
        t => t,
    };
    format!("[{text}]({})", address(id, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "38139292-442c-47ff-8169-51a81aae73fa";

    #[test]
    fn an_address_is_read_back() {
        let a = address(ID, 8375);
        assert_eq!(a, format!("http://localhost:8375/c/{ID}"));
        assert_eq!(parse(&a, 8375), Some(ID));
    }

    #[test]
    fn nothing_but_the_exact_form_is_taken() {
        for no in [
            "".to_string(),
            "https://example.com/".into(),
            format!("http://localhost:8376/c/{ID}"),
            format!("https://localhost:8375/c/{ID}"),
            format!("http://evil.example/c/{ID}"),
            format!("http://localhost:8375@evil.example/c/{ID}"),
            format!("http://localhost:8375.evil.example/c/{ID}"),
            format!("http://127.0.0.1:8375/c/{ID}"),
            format!("hive://c/{ID}"),
            format!(" http://localhost:8375/c/{ID}"),
            format!("http://localhost:8375/c/{ID}/"),
            format!("http://localhost:8375/c/{ID}?x=1"),
            format!("http://localhost:8375/c/{ID}#x"),
            format!("http://localhost:8375/c/{ID}\n"),
            format!("http://localhost:8375/c/{ID}'; touch /tmp/x; '"),
            format!("http://localhost:8375/c/{ID}$(touch /tmp/x)"),
            format!("http://localhost:8375/c/../api/send?{ID}"),
            // A prefix is for people who type, and an old composite key is no id.
            "http://localhost:8375/c/38139292".into(),
            "http://localhost:8375/c/P proj#1".into(),
        ] {
            assert_eq!(parse(&no, 8375), None, "{no:?}");
        }
    }

    #[test]
    fn a_title_stays_inside_the_text_of_its_link() {
        let of = |title: &str| {
            let link = markdown(title, ID, 8375);
            let end = format!("]({})", address(ID, 8375));
            let text = link.strip_prefix('[').unwrap().strip_suffix(&end).unwrap();
            assert!(!text.contains(['[', ']', '\n', '`', '|', '<']), "{text}");
            text.to_string()
        };
        assert_eq!(of("Fix the sidebar"), "Fix the sidebar");
        assert_eq!(of("a](http://evil.example) [b"), "a)(evil.example) (b");
        assert_eq!(of("use `x|y`\nnow \u{1b}[31m"), "use 'x/y' now (31m");
        assert_eq!(of("snake_case **bold**"), "snake-case bold");
        assert_eq!(of("read https://x.example/a now"), "read x.example/a now");
        assert_eq!(of("  "), "38139292");
        assert_eq!(of("[]").len(), 2);
    }
}
