//! `hive sleep` and `hive wake`: end an idle Claude and keep its window, and load it again.
//! What they do is in `common/asleep.rs`.

use anyhow::Result;

use crate::cli::stage::{defer, subject};
use crate::common::asleep::{self, Woken};
use crate::common::reports::short;

/// What going to sleep loses that hive can't see, so can't refuse for.
pub const LOST: &str = "\"Allow for this session\" answers end with it: Claude asks again.";

/// `reported`: the step that `hive report` leaves for the end of its turn.
pub fn run_sleep(id: Option<String>, now: bool, reported: bool) -> Result<()> {
    let s = subject(id)?;
    let id = s.conv.id.as_str();
    if reported {
        crate::common::finished::sleep_after_report(id)?;
        println!("{} sleeps: it reported", short(id));
        return Ok(());
    }
    if s.mid_turn && !now {
        defer(&["sleep", "--now", id])?;
        println!("Will put this conversation to sleep when this turn ends.");
        println!("  Its window then shows a quick view of it; Enter there loads Claude again.");
        println!("  {LOST}");
        println!("  If something stops it (work in the background, a draft), it stays awake; the");
        println!("  reason goes to ~/.hive/cache/after-turn.log.");
        println!("  End your reply now; anything after it is cut off.");
        return Ok(());
    }
    asleep::put_to_sleep(id)?;
    println!(
        "{} sleeps — Enter in its window loads Claude again (or `hive wake {}`)",
        short(id),
        short(id)
    );
    println!("  {LOST}");
    Ok(())
}

/// `hive sleep --dry-run`: what automatic sleep would do now, whatever the config says.
pub fn run_dry_run() -> Result<()> {
    use crate::common::config::{AutoSleep, HiveConfig};
    let HiveConfig { sleep, web, .. } = HiveConfig::load();
    let shown = shown_lately(web.port);
    let all = crate::common::auto_sleep::dry_run(sleep.min_idle(), shown.as_ref());
    let sleepers = all.iter().filter(|(_, why)| why.is_none()).count();
    println!(
        "{sleepers} of {} would sleep: their cache has expired and they were not used for {}m.",
        all.len(),
        sleep.after_minutes
    );
    for (line, _) in all.iter().filter(|(_, why)| why.is_none()) {
        println!("  {line}");
    }
    if sleepers < all.len() {
        println!("The others stay awake:");
    }
    for (line, why) in &all {
        if let Some(why) = why {
            println!("  {line}\n            {why}");
        }
    }
    if shown.is_none() {
        println!(
            "Not known: who was on your screen in the last 10 minutes. Automatic sleep leaves those\n\
             awake, and only `hive web` knows; none of this version answers on port {}.",
            web.port
        );
    }
    if let Some(problem) = &sleep.problem {
        println!("In ~/.hive/config.toml, `[sleep]`: {problem}.");
    }
    println!(
        "{}",
        match sleep.auto {
            AutoSleep::Off => "Automatic sleep is off (`[sleep]` in ~/.hive/config.toml).",
            AutoSleep::Log =>
                "Automatic sleep only writes what it would do, to ~/.hive/cache/auto-sleep.log.",
            AutoSleep::On => "Automatic sleep is on, while `hive web` runs.",
        }
    );
    Ok(())
}

/// Who was on a screen a moment ago, and how many seconds ago, from the running `hive web`.
/// `None`: none answers, or an older one that can't say.
pub(crate) fn shown_lately(port: u16) -> Option<std::collections::HashMap<String, u64>> {
    serde_json::from_value(ask_web(port)?.get("shown")?.clone()).ok()
}

/// What the running `hive web` says of what it does by itself.
pub(crate) fn ask_web(port: u16) -> Option<serde_json::Value> {
    let api = format!("127.0.0.1:{port}");
    let answer = crate::common::federation::http_get_quick(&api, "/api/auto-sleep").ok()?;
    serde_json::from_str(&answer).ok()
}

pub fn run_wake(id: &str) -> Result<()> {
    // The view gives the whole id: nothing to look up, and it waits for this.
    let id = if crate::common::process::is_uuidish(id) {
        id.to_string()
    } else {
        subject(Some(id.to_string()))?.conv.id.as_str().to_string()
    };
    let id = id.as_str();
    let woken = asleep::wake(id).inspect_err(|e| {
        // The view that runs this may be gone by now, and nobody reads the pipe.
        use std::io::Write;
        let log = crate::common::persistence::cache_dir().map(|d| d.join("after-turn.log"));
        let file = log.and_then(|p| {
            let mut o = std::fs::OpenOptions::new();
            o.append(true).create(true).open(p).ok()
        });
        if let Some(mut f) = file {
            let now = chrono::Local::now().format("%F %T");
            let _ = f.write_all(format!("{now} wake {}: {e}\n", short(id)).as_bytes());
        }
    })?;
    // Not `println!`: the view that runs this ends in the middle of it, and its end of the
    // pipe with it.
    use std::io::Write;
    let _ = match woken {
        Woken::Started { session } => {
            writeln!(std::io::stdout(), "Woke {} in '{session}'", short(id))
        }
        Woken::WasAwake { session, window } => writeln!(
            std::io::stdout(),
            "{} is awake already: it runs in window {window} of '{session}'",
            short(id)
        ),
    };
    Ok(())
}
