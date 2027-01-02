//! Is this machine awake for a person, has it a network, and keeping it awake for a while.
//!
//! - **A Mac that sleeps wakes by itself**, many times a night and for about 45 s: a dark wake.
//!   Programs run in it, and then stop in the middle. Its screen stays off, and the system says
//!   so: `pmset -g systemstate` lists what it can do now, and `Graphics` is missing. In
//!   `pmset -g log` every dark wake is without video and audio (`[CDNP]`), every full one has
//!   both (`[CDNVA]`).
//! - Through Apple's commands and not IOKit: the call that `pmset` makes is not a public one, and
//!   a test can put a program of its own in their place. Without them, as on Linux, the machine
//!   counts as awake, and is not kept so.
//! - For a step that is rare and due. Nothing here belongs on a refresh loop.

use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Child, Stdio};
use std::time::Duration;

use anyhow::{anyhow, Result};

use crate::common::process::{command, find_on_path};

/// Is this a dark wake: does it run with its screen off, to sleep again in a moment? An error:
/// that can't be told. Never one on a system that has no such wakes.
pub fn is_dark_wake() -> Result<bool> {
    if find_on_path("pmset").is_none() && !cfg!(target_os = "macos") {
        return Ok(false);
    }
    let out = command("pmset").args(["-g", "systemstate"]).output()?;
    let said = String::from_utf8_lossy(&out.stdout);
    says_dark(&said).ok_or_else(|| anyhow!("`pmset -g systemstate` said: {}", said.trim()))
}

fn says_dark(said: &str) -> Option<bool> {
    let (_, can) = said
        .lines()
        .find_map(|l| l.split_once("Capabilities are:"))?;
    let can: Vec<&str> = can.split_whitespace().collect();
    // A list without even the processor is not the one that is meant here.
    can.contains(&"CPU").then(|| !can.contains(&"Graphics"))
}

/// Can Claude be reached? One connection, without a word sent. Takes some seconds without a
/// network.
pub fn is_online() -> bool {
    // For the tests, which use no network.
    let to = std::env::var("HIVE_ONLINE_PROBE").unwrap_or("api.anthropic.com:443".into());
    let reached = |a| TcpStream::connect_timeout(&a, Duration::from_secs(3)).is_ok();
    to.to_socket_addrs().is_ok_and(|mut all| all.any(reached))
}

/// Keeps this Mac from going to sleep because nobody uses it, until it is dropped. A lid that
/// closes still puts it to sleep.
pub struct KeepAwake(Child);

impl KeepAwake {
    /// For `max` at the most, and not longer than this process lives. `None`: it can't be done.
    pub fn start(max: Duration) -> Option<Self> {
        let child = command("caffeinate")
            .args(["-i", "-t", &max.as_secs().max(1).to_string()])
            .args(["-w", &std::process::id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        child.ok().map(KeepAwake)
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wake_without_graphics_is_a_dark_one() {
        let says = |can: &str| {
            says_dark(&format!(
                "Current System Capabilities are: {can}\nCurrent Power State: 4\n"
            ))
        };
        assert_eq!(says("CPU Graphics Audio Network "), Some(false));
        assert_eq!(
            (says("CPU Network "), says("CPU ")),
            (Some(true), Some(true))
        );
        assert_eq!((says(""), says_dark("pmset: no such option")), (None, None));
    }
}
