//! `hive remote` — the other machines whose conversations are listed here.
//!
//! Step 1 of the remote view ("See"): a remote is registered, polled and listed. Nothing
//! is opened on it or sent to it yet. See `common::federation`.

use anyhow::{bail, Result};

use crate::common::config::{HiveConfig, RemoteConfig};
use crate::common::federation;

/// `hive remote add <name> --ssh user@host --api http://host:8375 [--hive-path p]`
pub fn run_remote_add(
    name: &str,
    ssh: Option<String>,
    api: Option<String>,
    hive_path: Option<String>,
) -> Result<()> {
    let api = api.map(|a| a.trim().trim_end_matches('/').to_string());
    if let Some(a) = &api {
        if a.starts_with("https://") {
            bail!("'{a}': the dashboard speaks plain http — use http://host:port");
        }
        if federation::split_api(a).is_none() {
            bail!("'{a}' is not a dashboard address — expected http://host:port");
        }
    }
    let remote = RemoteConfig {
        name: name.to_string(),
        ssh: ssh.unwrap_or_default(),
        // Stored with its scheme, as the earlier build wrote it.
        api: api.map(|a| {
            if a.starts_with("http://") {
                a
            } else {
                format!("http://{a}")
            }
        }),
        hive_path,
    };
    HiveConfig::add_remote(&remote)?;
    println!("Added remote '{}'", remote.name);
    match &remote.api {
        Some(api) => match federation::fetch_registry(api) {
            Ok(rows) => println!("  {api} answers: {}", counts(&rows)),
            Err(e) => {
                println!("  {api} does not answer yet ({e}).");
                println!("  It needs `hive web` running there; its rows appear when it does.");
            }
        },
        None => println!("  No --api given: it lists nothing until it has one."),
    }
    println!("  A hive that is already running picks it up within a few seconds.");
    Ok(())
}

/// `hive remote remove <name>` — the config block and the snapshot on disk.
pub fn run_remote_remove(name: &str) -> Result<()> {
    HiveConfig::remove_remote(name)?;
    federation::forget(name);
    println!("Removed remote '{name}' — its rows leave every list within a few seconds");
    Ok(())
}

/// `hive remote list` — each remote, whether it answers right now, and what it reports.
/// Asks each one once (bounded: 300 ms to connect, 800 ms to read), all at the same time.
pub fn run_remote_list() -> Result<()> {
    let remotes = HiveConfig::load().remotes;
    if remotes.is_empty() {
        println!(
            "No remotes. Add one: hive remote add <name> --ssh user@host --api http://host:8375"
        );
        return Ok(());
    }
    let answers: Vec<_> = remotes
        .iter()
        .map(|r| {
            let api = r.api.clone();
            std::thread::spawn(move || api.map(|a| federation::fetch_registry(&a)))
        })
        .collect();
    for (r, h) in remotes.iter().zip(answers) {
        let state = match h.join().ok().flatten() {
            None => "no api — lists nothing".to_string(),
            Some(Ok(rows)) => format!("✓ {}", counts(&rows)),
            Some(Err(_)) => "✗ not answering".to_string(),
        };
        println!(
            "@{:<12} {:<28} {}",
            r.name,
            r.api.as_deref().unwrap_or("-"),
            state
        );
        if !r.ssh.is_empty() {
            println!("  ssh {}", r.ssh);
        }
    }
    Ok(())
}

/// `"2 running · 1 frozen · 4 closed"` for a remote's answer.
fn counts(rows: &[crate::common::registry::Conversation]) -> String {
    let running = rows
        .iter()
        .filter(|c| c.lifecycle.is_actionable_here())
        .count();
    let frozen = rows.iter().filter(|c| c.is_frozen()).count();
    let closed = rows.len() - running - frozen;
    format!("{running} running · {frozen} frozen · {closed} closed")
}
