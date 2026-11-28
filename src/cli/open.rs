//! `hive open <url>` — open a page in the Chrome tab that already has it.

use crate::common::chrome::{self, Opened};
use anyhow::{bail, Result};
use std::time::Duration;

/// How long `--dedupe` waits for the duplicate tab to show up.
const DEDUPE_WAIT: Duration = Duration::from_secs(8);

/// The Chrome profile for this process: `CHROME_PROFILE`, else the one that
/// matches `CLAUDE_CONFIG_DIR`.
pub fn env_profile() -> String {
    chrome::chrome_profile(
        std::env::var("CLAUDE_CONFIG_DIR").ok().as_deref(),
        std::env::var("CHROME_PROFILE").ok().as_deref(),
    )
}

pub fn run_open(urls: &[String], dry_run: bool, dedupe: bool) -> Result<()> {
    let profile = env_profile();
    let mut failed = false;
    for url in urls {
        if dedupe {
            let closed = chrome::collapse_duplicates(url, DEDUPE_WAIT);
            crate::common::debug::debug_log(&format!("open --dedupe {url}: closed {closed}"));
            continue;
        }
        if dry_run {
            let hits = chrome::tabs_matching(&chrome::all_tabs(), url);
            match hits.first() {
                Some(t) => println!(
                    "focus tab {} in window {} ({})",
                    t.tab_id, t.window_id, t.url
                ),
                None => println!("{:?}", chrome::new_tab_command(url, &profile)),
            }
            continue;
        }
        match chrome::open_or_focus(url, &profile) {
            Opened::Focused { reloaded: true } => println!("focused and reloaded the open tab"),
            Opened::Focused { reloaded: false } => println!("focused the open tab"),
            Opened::New { profile } if cfg!(target_os = "macos") => {
                println!("opened in Chrome profile {profile}")
            }
            // Elsewhere the launcher is the default browser; no profile was chosen.
            Opened::New { .. } => println!("opened in the default browser"),
            Opened::Failed => {
                eprintln!("could not open {url}");
                failed = true;
            }
        }
    }
    if failed {
        bail!("some URLs could not be opened");
    }
    Ok(())
}
