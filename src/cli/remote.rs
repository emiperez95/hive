//! `hive remote` — the other machines whose conversations are listed here.
//!
//! A remote is registered here; `common::federation` polls and lists it, and
//! `common::remote` opens its conversations.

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
    // The hive installed there, over ssh: two machines on different builds is how an ask
    // from one fails on the other (and `hive update` there installs the last release).
    let versions: Vec<_> = remotes
        .iter()
        .map(|r| {
            let r = r.clone();
            std::thread::spawn(move || (!r.ssh.is_empty()).then(|| remote_version(&r)))
        })
        .collect();
    for ((r, h), v) in remotes.iter().zip(answers).zip(versions) {
        // The reason is the point of this command: "refused" (no `hive web` there),
        // "timed out" (a firewall, a VPN that is down) and "answered 404" (an older
        // build) are three different things to fix.
        let state = match h.join() {
            Err(_) => "✗ the check itself failed".to_string(),
            Ok(None) => "no api — lists nothing".to_string(),
            Ok(Some(Ok(rows))) => format!("✓ {}", counts(&rows)),
            Ok(Some(Err(e))) => format!("✗ not answering ({e})"),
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
        match v.join().ok().flatten() {
            Some(Ok(v)) => println!("  {}", version_line(&v, env!("CARGO_PKG_VERSION"))),
            Some(Err(e)) => println!("  hive version: unknown ({e})"),
            None => {}
        }
    }
    Ok(())
}

/// `hive --version` on remote `r`: `"0.1.20"`.
fn remote_version(r: &RemoteConfig) -> Result<String> {
    use crate::common::relay;
    let line = format!("{}; hive --version", crate::common::remote::REMOTE_PATH);
    let (code, out, err) = relay::ssh(r, &line, None, std::time::Duration::from_secs(12))?;
    if code != Some(0) {
        bail!("{}", relay::explain(&r.name, code, &err));
    }
    out.split_whitespace()
        .nth(1)
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("it answered {:?}", out.trim()))
}

/// `hive 0.1.9 — this machine has 0.1.20`, or `— the same as here`.
fn version_line(there: &str, here: &str) -> String {
    if there == here {
        format!("hive {there} — the same as here")
    } else {
        format!("hive {there} — this machine has {here}")
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_line_says_when_the_two_differ() {
        assert_eq!(
            version_line("0.1.9", "0.1.9"),
            "hive 0.1.9 — the same as here"
        );
        assert_eq!(
            version_line("0.1.9", "0.1.20"),
            "hive 0.1.9 — this machine has 0.1.20"
        );
    }
}
