//! Chrome tab detection via AppleScript — fetches tabs and matches to listening ports.
//!
//! Only functional on macOS. On other platforms, functions return empty results.

use crate::common::ports::ListeningPort;

/// A Chrome browser tab.
#[derive(Debug, Clone)]
pub struct ChromeTab {
    pub title: String,
    pub url: String,
    pub window_index: usize,
    pub tab_index: usize,
}

/// Get all Chrome tabs via AppleScript.
///
/// Returns empty vec if Chrome is not running, AppleScript fails, or not on macOS.
#[cfg(target_os = "macos")]
pub fn get_chrome_tabs() -> Vec<ChromeTab> {
    use std::process::Command;

    // Use JXA (JavaScript for Automation) instead of AppleScript because
    // Chrome's AppleScript dictionary only exposes windows from the main profile,
    // while JXA sees all windows across all profiles and incognito.
    let script = r#"
var app = Application('System Events');
if (!app.processes.whose({name: 'Google Chrome'}).length) { ''; }
else {
    var chrome = Application('Google Chrome');
    var wins = chrome.windows();
    var lines = [];
    for (var w = 0; w < wins.length; w++) {
        var tabs = wins[w].tabs();
        for (var t = 0; t < tabs.length; t++) {
            var url = tabs[t].url();
            if (url.indexOf('localhost') !== -1 || url.indexOf('127.0.0.1') !== -1 || url.indexOf('[::1]') !== -1) {
                lines.push((w+1) + '\t' + (t+1) + '\t' + tabs[t].title() + '\t' + url);
            }
        }
    }
    lines.join('\n');
}
"#;

    let output = match Command::new("osascript")
        .arg("-l")
        .arg("JavaScript")
        .arg("-e")
        .arg(script)
        .output()
    {
        Ok(out) => out,
        Err(_) => return Vec::new(),
    };

    if !output.status.success() {
        return Vec::new();
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_chrome_tabs(&stdout)
}

#[cfg(not(target_os = "macos"))]
pub fn get_chrome_tabs() -> Vec<ChromeTab> {
    Vec::new()
}

/// Parse AppleScript output into ChromeTab structs.
fn parse_chrome_tabs(output: &str) -> Vec<ChromeTab> {
    let mut tabs = Vec::new();

    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let parts: Vec<&str> = line.splitn(4, '\t').collect();
        if parts.len() < 4 {
            continue;
        }

        let window_index = match parts[0].parse::<usize>() {
            Ok(w) => w,
            Err(_) => continue,
        };
        let tab_index = match parts[1].parse::<usize>() {
            Ok(t) => t,
            Err(_) => continue,
        };

        tabs.push(ChromeTab {
            title: parts[2].to_string(),
            url: parts[3].to_string(),
            window_index,
            tab_index,
        });
    }

    tabs
}

/// Match Chrome tabs to a set of listening ports.
///
/// A tab matches if its URL contains `localhost:PORT` or `127.0.0.1:PORT`.
pub fn match_tabs_to_ports(tabs: &[ChromeTab], ports: &[ListeningPort]) -> Vec<(ChromeTab, u16)> {
    let mut matched = Vec::new();

    for tab in tabs {
        for port in ports {
            let port_str = port.port.to_string();
            // Check common localhost patterns in URL
            if tab.url.contains(&format!("localhost:{}", port_str))
                || tab.url.contains(&format!("127.0.0.1:{}", port_str))
                || tab.url.contains(&format!("[::1]:{}", port_str))
            {
                matched.push((tab.clone(), port.port));
                break; // One match per tab is enough
            }
        }
    }

    matched
}

/// Open a URL in Chrome (new tab).
/// Focus all Chrome tabs matching a session's ports.
///
/// If any port has at least one matching tab, activates every matched tab across all windows
/// (including duplicates — two windows with the same port both get focused).
/// Does nothing if no ports have matching tabs.
#[cfg(target_os = "macos")]
pub fn focus_all_matched_tabs(matched: &[(ChromeTab, u16)]) -> bool {
    use std::collections::HashMap;
    use std::process::Command;

    if matched.is_empty() {
        return false;
    }

    // Group tabs by window — we need to pick one tab per window to set as active.
    // If a window has multiple matching tabs, pick the first one.
    let mut best_per_window: HashMap<usize, &ChromeTab> = HashMap::new();
    for (tab, _) in matched {
        best_per_window.entry(tab.window_index).or_insert(tab);
    }

    // Set active tabs via Chrome JXA, then raise only matched windows via System Events.
    // Using AXRaise + frontmost instead of chrome.activate() avoids bringing ALL windows forward.
    let mut script = String::from(
        "var chrome = Application('Google Chrome');\n\
         var se = Application('System Events');\n\
         var proc = se.processes.byName('Google Chrome');\n",
    );
    for (win_idx, tab) in &best_per_window {
        // JXA uses 0-based window index, 1-based activeTabIndex
        script.push_str(&format!(
            "chrome.windows[{}].activeTabIndex = {};\n\
             proc.windows[{}].actions.byName('AXRaise').perform();\n",
            win_idx - 1,
            tab.tab_index,
            win_idx - 1
        ));
    }
    // Make Chrome the frontmost app (matched windows are already raised to top)
    script.push_str("proc.frontmost = true;\n");

    Command::new("osascript")
        .arg("-l")
        .arg("JavaScript")
        .arg("-e")
        .arg(&script)
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

#[cfg(not(target_os = "macos"))]
pub fn focus_all_matched_tabs(_matched: &[(ChromeTab, u16)]) -> bool {
    false
}

// ── Tab reuse: open a URL in the tab that already has it ────────────────────
//
// Chrome is the only record of what is open. Nothing here is stored: a list kept
// by hive goes stale the moment a tab is closed by hand.

/// One open tab, addressed by Chrome's own ids. Window and tab INDICES change with
/// z-order and with every tab opened to the left, so they cannot name a tab across
/// two calls; the ids can.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenTab {
    pub window_id: u64,
    pub tab_id: u64,
    pub url: String,
}

/// The id of a claude.ai Artifact, from any form of its link
/// (`claude.ai/artifact/<id>`, `claude.ai/code/artifact/<uuid>`).
pub fn artifact_id(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let path = rest.strip_prefix("claude.ai/")?;
    let path = path.strip_prefix("code/").unwrap_or(path);
    let id = path.strip_prefix("artifact/")?;
    let id = &id[..id.find(['/', '?', '#']).unwrap_or(id.len())];
    (!id.is_empty()).then_some(id)
}

/// What two URLs must share to be "the same page".
///
/// An Artifact is its id: an open tab carries `?sk=<key>` and `#<view>` that the
/// published link never has (measured: 4 of 6 open artifact tabs). Anything else
/// keeps its query, which usually selects the page, and loses only the fragment
/// and a trailing slash.
pub fn match_key(url: &str) -> String {
    if let Some(id) = artifact_id(url) {
        return format!("artifact:{id}");
    }
    let url = url.trim();
    let no_frag = &url[..url.find('#').unwrap_or(url.len())];
    let (path, query) = match no_frag.find('?') {
        Some(i) => (&no_frag[..i], &no_frag[i..]),
        None => (no_frag, ""),
    };
    let query = if query == "?" { "" } else { query };
    format!("{}{}", path.trim_end_matches('/'), query)
}

/// The tabs showing `url`, oldest first (Chrome's tab ids only grow).
pub fn tabs_matching(tabs: &[OpenTab], url: &str) -> Vec<OpenTab> {
    let key = match_key(url);
    let mut hits: Vec<OpenTab> = tabs
        .iter()
        .filter(|t| match_key(&t.url) == key)
        .cloned()
        .collect();
    hits.sort_by_key(|t| t.tab_id);
    hits
}

/// The Chrome profile directory for a Claude config dir: the work identity has
/// its own profile, everything else is the personal one. `CHROME_PROFILE` wins.
pub fn chrome_profile(config_dir: Option<&str>, override_profile: Option<&str>) -> String {
    if let Some(p) = override_profile.filter(|p| !p.is_empty()) {
        return p.to_string();
    }
    match config_dir.map(|d| d.trim_end_matches('/')) {
        Some(d) if d.ends_with("/.claude-work") => "Profile 2".to_string(),
        _ => "Default".to_string(),
    }
}

fn parse_open_tabs(output: &str) -> Vec<OpenTab> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            Some(OpenTab {
                window_id: parts.next()?.trim().parse().ok()?,
                tab_id: parts.next()?.trim().parse().ok()?,
                url: parts.next()?.to_string(),
            })
        })
        .collect()
}

/// Longest one JXA call may take. A Chrome that is not answering, or macOS
/// asking whether this terminal may control it, would otherwise hold the caller
/// (the TUI's opener, the hook's detached worker) for as long as it liked.
#[cfg(target_os = "macos")]
const JXA_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Run a JXA script; `None` on failure, a script error or the time limit.
#[cfg(target_os = "macos")]
fn jxa(script: &str) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let mut child = Command::new("osascript")
        .args(["-l", "JavaScript", "-e", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Drained on its own thread: a tab listing can outgrow the pipe buffer, and a
    // child blocked on a full pipe would look exactly like one that hung.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        stdout.read_to_string(&mut out).ok().map(|_| out)
    });
    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait().ok()? {
            Some(status) => break status,
            None if start.elapsed() >= JXA_LIMIT => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(std::time::Duration::from_millis(15)),
        }
    };
    let out = reader.join().ok()??;
    status.success().then(|| out.trim_end().to_string())
}

/// Every tab in every window of every Chrome profile. Empty when Chrome is not
/// running — asking `Application('Google Chrome')` directly would launch it.
#[cfg(target_os = "macos")]
pub fn all_tabs() -> Vec<OpenTab> {
    // One Apple event per window (`tabs.url()`), not one per tab: 87 tabs in 0.17s.
    let script = r#"
var se = Application('System Events');
if (!se.processes.whose({name: 'Google Chrome'}).length) { ''; }
else {
    var chrome = Application('Google Chrome');
    var wins = chrome.windows();
    var lines = [];
    for (var w = 0; w < wins.length; w++) {
        var wid = wins[w].id();
        var ids = wins[w].tabs.id();
        var urls = wins[w].tabs.url();
        for (var t = 0; t < ids.length; t++) { lines.push(wid + '\t' + ids[t] + '\t' + urls[t]); }
    }
    lines.join('\n');
}
"#;
    jxa(script).map(|s| parse_open_tabs(&s)).unwrap_or_default()
}

#[cfg(not(target_os = "macos"))]
pub fn all_tabs() -> Vec<OpenTab> {
    Vec::new()
}

/// Select a tab, raise ITS window only (see `focus_all_matched_tabs`) and
/// optionally reload it. The tab is looked up by id at call time, so one that
/// moved or closed since it was listed is a clean `false`.
#[cfg(target_os = "macos")]
pub fn focus_tab(tab: &OpenTab, reload: bool) -> bool {
    let script = format!(
        r#"
var chrome = Application('Google Chrome');
var wins = chrome.windows();
var r = 'miss';
for (var w = 0; w < wins.length; w++) {{
    var i = wins[w].tabs.id().map(String).indexOf('{tab}');
    if (i < 0) continue;
    wins[w].activeTabIndex = i + 1;
    if ({reload}) wins[w].tabs[i].reload();
    // The tab is selected: that is the success. Raising the window is best
    // effort — System Events lists only the windows of the current Space, so
    // Chrome's index can point past its list, and a throw here would report a
    // miss for a tab that was found (and the caller would open a duplicate).
    r = 'ok';
    try {{
        var proc = Application('System Events').processes.byName('Google Chrome');
        try {{ proc.windows[w].actions.byName('AXRaise').perform(); }} catch (e) {{}}
        proc.frontmost = true;
    }} catch (e) {{}}
    break;
}}
r;
"#,
        tab = tab.tab_id,
        reload = reload,
    );
    jxa(&script).as_deref() == Some("ok")
}

#[cfg(not(target_os = "macos"))]
pub fn focus_tab(_tab: &OpenTab, _reload: bool) -> bool {
    false
}

/// The `[id, url]` pairs of `tabs` as a JavaScript array literal.
fn js_tab_list(tabs: &[OpenTab]) -> String {
    let pairs: Vec<String> = tabs
        .iter()
        .map(|t| {
            // A JSON string is a valid JS string literal, whatever the URL holds.
            let url = serde_json::to_string(&t.url).unwrap_or_else(|_| "\"\"".into());
            format!("['{}',{}]", t.tab_id, url)
        })
        .collect();
    format!("[{}]", pairs.join(","))
}

/// Close duplicate tabs, keeping `keep`. Returns how many were closed.
///
/// The listing the caller decided from is already old, so everything is checked
/// again inside the one script that closes: `keep` must still be open on the URL
/// it was listed with, or nothing is closed (it would be the last tab on the
/// page); and a duplicate that has since navigated is somebody's other page now.
#[cfg(target_os = "macos")]
pub fn close_duplicates(keep: &OpenTab, close: &[OpenTab]) -> usize {
    if close.is_empty() {
        return 0;
    }
    let script = format!(
        r#"
var chrome = Application('Google Chrome');
var keep = {keep}[0];
var want = {close};
var wins = chrome.windows();
var now = {{}};
var at = {{}};
for (var w = 0; w < wins.length; w++) {{
    var ids = wins[w].tabs.id().map(String);
    var urls = wins[w].tabs.url();
    for (var i = 0; i < ids.length; i++) {{ now[ids[i]] = urls[i]; at[ids[i]] = wins[w]; }}
}}
var n = 0;
if (now[keep[0]] === keep[1]) {{
    for (var k = 0; k < want.length; k++) {{
        var id = want[k][0];
        if (now[id] !== want[k][1]) continue;
        // By id, looked up again: closing one tab shifts the indices of the rest.
        var win = at[id];
        var i = win.tabs.id().map(String).indexOf(id);
        if (i >= 0) {{ win.tabs[i].close(); n++; }}
    }}
}}
n;
"#,
        keep = js_tab_list(std::slice::from_ref(keep)),
        close = js_tab_list(close),
    );
    jxa(&script).and_then(|s| s.parse().ok()).unwrap_or(0)
}

#[cfg(not(target_os = "macos"))]
pub fn close_duplicates(_keep: &OpenTab, _close: &[OpenTab]) -> usize {
    0
}

/// Open `url` in a new tab of the given Chrome profile.
pub fn open_new_tab(url: &str, profile: &str) -> bool {
    let mut cmd = new_tab_command(url, profile);
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

/// The command `open_new_tab` runs (also what `hive open --dry-run` prints).
pub fn new_tab_command(url: &str, profile: &str) -> std::process::Command {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        cmd.args(["-na", "Google Chrome", "--args"])
            .arg(format!("--profile-directory={profile}"))
            .arg(url);
        cmd
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = profile;
        let mut cmd = std::process::Command::new("xdg-open");
        cmd.arg(url);
        cmd
    }
}

/// What `open_or_focus` did.
#[derive(Debug, Clone, PartialEq)]
pub enum Opened {
    /// An existing tab was focused (and reloaded, for an Artifact).
    Focused {
        reloaded: bool,
    },
    /// No tab had it: a new one was opened in this profile.
    New {
        profile: String,
    },
    Failed,
}

/// Focus the tab that already shows `url`, else open it in `profile`.
/// An Artifact tab is reloaded: its link is stable across republishes, so the
/// tab found may be showing an older version.
pub fn open_or_focus(url: &str, profile: &str) -> Opened {
    let reload = artifact_id(url).is_some();
    // Oldest first: the tab the user has had longest is the one they placed.
    for tab in tabs_matching(&all_tabs(), url) {
        if focus_tab(&tab, reload) {
            return Opened::Focused { reloaded: reload };
        }
    }
    if open_new_tab(url, profile) {
        Opened::New {
            profile: profile.to_string(),
        }
    } else {
        Opened::Failed
    }
}

/// After something else opened `url`: when more than one tab now shows it, keep
/// the oldest, close the rest, and focus + reload the one kept. Returns how many
/// were closed. Never closes the only tab showing a page.
///
/// `wait` polls for the duplicate: the hook that calls this fires around the
/// moment Claude opens its tab, and the tab may not exist yet.
pub fn collapse_duplicates(url: &str, wait: std::time::Duration) -> usize {
    let deadline = std::time::Instant::now() + wait;
    loop {
        let hits = tabs_matching(&all_tabs(), url);
        if hits.len() > 1 {
            let closed = close_duplicates(&hits[0], &hits[1..]);
            focus_tab(&hits[0], artifact_id(url).is_some());
            return closed;
        }
        if std::time::Instant::now() >= deadline {
            return 0;
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_chrome_tabs_empty() {
        assert!(parse_chrome_tabs("").is_empty());
    }

    #[test]
    fn test_parse_chrome_tabs_single() {
        let input = "1\t1\tMy App\thttp://localhost:3000/\n";
        let tabs = parse_chrome_tabs(input);
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].window_index, 1);
        assert_eq!(tabs[0].tab_index, 1);
        assert_eq!(tabs[0].title, "My App");
        assert_eq!(tabs[0].url, "http://localhost:3000/");
    }

    #[test]
    fn test_parse_chrome_tabs_multiple() {
        let input = "1\t1\tTab One\thttp://localhost:3000/\n\
                      1\t2\tTab Two\thttp://example.com\n\
                      2\t1\tTab Three\thttp://127.0.0.1:8080/api\n";
        let tabs = parse_chrome_tabs(input);
        assert_eq!(tabs.len(), 3);
        assert_eq!(tabs[2].window_index, 2);
        assert_eq!(tabs[2].url, "http://127.0.0.1:8080/api");
    }

    #[test]
    fn test_match_tabs_to_ports_localhost() {
        let tabs = vec![
            ChromeTab {
                title: "My App".into(),
                url: "http://localhost:3000/".into(),
                window_index: 1,
                tab_index: 1,
            },
            ChromeTab {
                title: "Google".into(),
                url: "https://google.com".into(),
                window_index: 1,
                tab_index: 2,
            },
        ];
        let ports = vec![ListeningPort {
            port: 3000,
            pid: 123,
            process_name: "node".into(),
        }];
        let matched = match_tabs_to_ports(&tabs, &ports);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].0.title, "My App");
        assert_eq!(matched[0].1, 3000);
    }

    #[test]
    fn test_match_tabs_to_ports_127() {
        let tabs = vec![ChromeTab {
            title: "API".into(),
            url: "http://127.0.0.1:8080/api".into(),
            window_index: 1,
            tab_index: 1,
        }];
        let ports = vec![ListeningPort {
            port: 8080,
            pid: 456,
            process_name: "java".into(),
        }];
        let matched = match_tabs_to_ports(&tabs, &ports);
        assert_eq!(matched.len(), 1);
    }

    #[test]
    fn test_match_tabs_no_match() {
        let tabs = vec![ChromeTab {
            title: "Google".into(),
            url: "https://google.com".into(),
            window_index: 1,
            tab_index: 1,
        }];
        let ports = vec![ListeningPort {
            port: 3000,
            pid: 123,
            process_name: "node".into(),
        }];
        let matched = match_tabs_to_ports(&tabs, &ports);
        assert!(matched.is_empty());
    }
    #[test]
    fn artifact_id_from_every_link_form() {
        let id = Some("BDj8uw3U1akfzgF8RnwjQa");
        assert_eq!(
            artifact_id("https://claude.ai/artifact/BDj8uw3U1akfzgF8RnwjQa"),
            id
        );
        assert_eq!(
            artifact_id("https://claude.ai/artifact/BDj8uw3U1akfzgF8RnwjQa?sk=PqW34#play-15dd"),
            id
        );
        assert_eq!(
            artifact_id("https://claude.ai/artifact/BDj8uw3U1akfzgF8RnwjQa/"),
            id
        );
        assert_eq!(
            artifact_id("https://claude.ai/code/artifact/0a1b2c3d-0000-4000-8000-000000000000"),
            Some("0a1b2c3d-0000-4000-8000-000000000000")
        );
        assert_eq!(artifact_id("https://claude.ai/artifact/"), None);
        assert_eq!(artifact_id("https://claude.ai/chat/abc"), None);
        // Another site with the same path is not an Artifact.
        assert_eq!(
            artifact_id("https://example.com/claude.ai/artifact/x"),
            None
        );
        assert_eq!(artifact_id("https://notclaude.ai/artifact/x"), None);
    }

    #[test]
    fn an_artifact_matches_whatever_its_query_and_fragment() {
        let bare = match_key("https://claude.ai/artifact/abc");
        assert_eq!(
            bare,
            match_key("https://claude.ai/artifact/abc?sk=key#play-1")
        );
        assert_eq!(bare, match_key("https://claude.ai/artifact/abc/"));
        assert_ne!(bare, match_key("https://claude.ai/artifact/abd"));
    }

    #[test]
    fn other_urls_keep_their_query_and_lose_fragment_and_slash() {
        assert_eq!(
            match_key("https://github.com/a/b/pull/6/#discussion"),
            match_key("https://github.com/a/b/pull/6")
        );
        assert_eq!(match_key("http://localhost:3000/"), "http://localhost:3000");
        // The query usually IS the page.
        assert_ne!(
            match_key("https://example.com/search?q=a"),
            match_key("https://example.com/search?q=b")
        );
        assert_eq!(
            match_key("https://example.com/search/?q=a#top"),
            match_key("https://example.com/search?q=a")
        );
        assert_eq!(match_key("https://example.com/x?"), "https://example.com/x");
    }

    #[test]
    fn matching_tabs_come_oldest_first() {
        let tab = |tab_id, url: &str| OpenTab {
            window_id: 1,
            tab_id,
            url: url.to_string(),
        };
        let tabs = vec![
            tab(30, "https://claude.ai/artifact/abc?sk=k"),
            tab(10, "https://claude.ai/artifact/abc"),
            tab(20, "https://claude.ai/artifact/other"),
        ];
        let hits = tabs_matching(&tabs, "https://claude.ai/artifact/abc");
        assert_eq!(hits.iter().map(|t| t.tab_id).collect::<Vec<_>>(), [10, 30]);
        assert!(tabs_matching(&tabs, "https://claude.ai/artifact/none").is_empty());
    }

    #[test]
    fn a_url_cannot_break_out_of_the_close_script() {
        let tab = OpenTab {
            window_id: 1,
            tab_id: 7,
            url: "https://x.test/a'];\"\\</script>\nevil()".to_string(),
        };
        let js = js_tab_list(&[tab.clone(), tab]);
        // One line, and the quote and backslash arrive escaped inside the string.
        assert!(!js.contains('\n'));
        assert!(js.starts_with("[['7',\"https://x.test/a'];\\\"\\\\"));
        assert_eq!(js.matches("['7',").count(), 2);
    }

    #[test]
    fn open_tabs_parse_and_skip_malformed_lines() {
        let tabs =
            parse_open_tabs("93991393\t93994925\thttps://a.b/c\tx\nbad line\n\n7\t8\tabout:blank");
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].window_id, 93991393);
        assert_eq!(tabs[0].tab_id, 93994925);
        // A tab in the URL itself stays part of the URL.
        assert_eq!(tabs[0].url, "https://a.b/c\tx");
    }

    #[test]
    fn profile_follows_the_claude_config_dir() {
        assert_eq!(chrome_profile(None, None), "Default");
        assert_eq!(chrome_profile(Some("/Users/x/.claude"), None), "Default");
        assert_eq!(
            chrome_profile(Some("/Users/x/.claude-local"), None),
            "Default"
        );
        assert_eq!(
            chrome_profile(Some("/Users/x/.claude-work"), None),
            "Profile 2"
        );
        assert_eq!(
            chrome_profile(Some("/Users/x/.claude-work/"), None),
            "Profile 2"
        );
        assert_eq!(
            chrome_profile(Some("/Users/x/.claude-work"), Some("Profile 3")),
            "Profile 3"
        );
        assert_eq!(
            chrome_profile(Some("/Users/x/.claude-work"), Some("")),
            "Profile 2"
        );
    }
}
