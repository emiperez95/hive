//! Refuses what another website sends to `hive web` through the browser of someone who can
//! reach it. The dashboard has no login, and a page of any site can make the browser send a
//! `POST` here without asking. It can't read the answer, but `/api/send` has typed by then.
//!
//! Asked once in the request loop, before every handler and for every path:
//!
//! 1. **`Host` is this machine** ([`Guard::refusal`]): an address, `localhost`, or this
//!    machine's own `.local` name. With DNS rebinding a site points its own name here, and
//!    to the browser the two are then one site: only the name gives it away.
//! 2. **`Origin` is the address the request was sent to.** A browser puts it on every `POST`,
//!    and a page can't change it. `null` (a sandboxed frame, a file) is another site.
//!    Without one it is no browser's `POST`: `curl`, the iPhone app's own calls, another
//!    machine's hive.
//! 3. **`Sec-Fetch-Site` doesn't say another site.** It covers the `GET`s that carry no
//!    `Origin`, such as an image's. Browsers send it only to `localhost`, a loopback address
//!    and https, so over a `.local` name or a LAN address such a `GET` is not recognised, nor
//!    is one that a typed address was redirected to. So what does something is a `POST`.
//!    A link followed to a page is let through; into a frame, or to `/api/`, it is not.
//!
//! The port is not compared with the one listened on: an ssh forward has another.
//!
//! `Content-Type` is not checked. It would stop only what 2 stops already, and the pages
//! send `/api/web-event` as `text/plain`.

use crate::common::process;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request};

/// How soon this machine's name is asked for again when another `.local` name comes in.
const ASK_AGAIN: Duration = Duration::from_secs(10);

/// The host as Docker's containers name it. Only for the metrics, which Prometheus scrapes
/// from one: whoever runs the DNS of a network can answer for this name.
const DOCKER_HOST: &str = "host.docker.internal";

pub struct Guard {
    /// `wyemac.local`. macOS changes it when the name is taken on the network, and this
    /// process runs for weeks.
    own_name: Option<String>,
    asked: Instant,
}

impl Guard {
    pub fn new() -> Self {
        Guard {
            own_name: local_name(),
            asked: Instant::now(),
        }
    }

    /// Why `request` is not answered; `None` when it may go on.
    pub fn refusal(&mut self, request: &Request) -> Option<&'static str> {
        let path = request.url().split('?').next().unwrap_or("/");
        refusal(request.method(), path, request.headers(), &mut |name| {
            self.is_own(name)
        })
    }

    fn is_own(&mut self, name: &str) -> bool {
        if self.own_name.as_deref() != Some(name) && self.asked.elapsed() >= ASK_AGAIN {
            self.own_name = local_name();
            self.asked = Instant::now();
        }
        self.own_name.as_deref() == Some(name)
    }
}

fn refusal(
    method: &Method,
    path: &str,
    headers: &[Header],
    is_own: &mut dyn FnMut(&str) -> bool,
) -> Option<&'static str> {
    let all = |name: &'static str| {
        headers
            .iter()
            .filter(move |h| h.field.equiv(name))
            .map(|h| h.value.as_str().trim())
    };
    let is = |name, value: &str| all(name).eq([value]);

    let mut hosts = all("Host");
    let (Some(host), None) = (hosts.next(), hosts.next()) else {
        return Some("a request names one Host");
    };
    let named_well = match host_name(host).as_deref() {
        None => false,
        Some("localhost") => true,
        Some(DOCKER_HOST) => path == "/metrics",
        Some(name) => is_address(name) || (name.ends_with(".local") && is_own(name)),
    };
    if !named_well {
        return Some(
            "this name is not hive's: use an address, localhost or this machine's own .local name",
        );
    }

    let own_origin = format!("http://{host}");
    if all("Origin").any(|o| !o.eq_ignore_ascii_case(&own_origin)) {
        return Some("another website can't use hive");
    }

    let from_here = all("Sec-Fetch-Site").all(|s| s == "same-origin" || s == "none");
    let opens_a_page = *method == Method::Get
        && !path.starts_with("/api/")
        && !path.starts_with("/hls/")
        && is("Sec-Fetch-Mode", "navigate")
        && is("Sec-Fetch-Dest", "document");
    (!from_here && !opens_a_page).then_some("another website can't use hive")
}

/// A `Host` header without its port, in lower case. `None` when it is not `name[:port]`.
fn host_name(host: &str) -> Option<String> {
    let name = match host.rsplit_once(':') {
        // The last colon of a bare `[::1]` is inside the brackets.
        Some((name, port)) if !port.ends_with(']') => {
            port.parse::<u16>().ok()?;
            name
        }
        _ => host,
    };
    let name = name.strip_suffix('.').unwrap_or(name);
    Some(name.to_ascii_lowercase())
}

/// `0.0.0.0` and `[::ffff:127.0.0.1]` lead here too, but nobody uses them, and browsers send
/// no `Sec-Fetch-Site` to them.
fn is_address(name: &str) -> bool {
    let v6 = |n: &str| n.strip_prefix('[')?.strip_suffix(']')?.parse().ok();
    match (name.parse::<Ipv4Addr>(), v6(name)) {
        (Ok(a), _) => !a.is_unspecified(),
        (_, Some(a)) => {
            let a: Ipv6Addr = a;
            !a.is_unspecified() && a.to_ipv4_mapped().is_none()
        }
        _ => false,
    }
}

/// This machine's name on the local network, `wyemac.local`. On macOS that is the Bonjour
/// name: `hostname` can be another one, given by the network.
pub fn local_name() -> Option<String> {
    let said = |program: &str, args: &[&str]| {
        let out = process::command(program).args(args).output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && !text.is_empty()).then_some(text)
    };
    let bonjour = cfg!(target_os = "macos")
        .then(|| said("scutil", &["--get", "LocalHostName"]))
        .flatten();
    let name = bonjour.or_else(|| said("hostname", &[]))?;
    let first = name.split('.').next().filter(|n| !n.is_empty())?;
    Some(format!("{}.local", first.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether a request with these headers is let through on a machine named `mac.local`.
    fn passes(method: Method, path: &str, headers: &[(&str, &str)]) -> bool {
        let headers: Vec<Header> = headers
            .iter()
            .map(|(n, v)| Header::from_bytes(*n, *v).unwrap())
            .collect();
        refusal(&method, path, &headers, &mut |n| n == "mac.local").is_none()
    }

    fn host(h: &str) -> bool {
        passes(Method::Post, "/api/send", &[("Host", h)])
    }

    #[test]
    fn the_host_is_this_machine() {
        for ok in [
            "localhost",
            "localhost:8375",
            "LOCALHOST:8375",
            "127.0.0.1:8375",
            "10.18.1.1",
            "10.19.0.2:8375",
            "[::1]",
            "[fd00::1]:8375",
            "mac.local:8375",
            "Mac.local.:8375",
        ] {
            assert!(host(ok), "{ok}");
        }
        for no in [
            "",
            ":8375",
            "evil.example",
            "evil.example:8375",
            "other.local:8375",
            "evil.mac.local",
            "mac.local.evil.example",
            "localhost.evil.example",
            "127.0.0.1.evil.example:8375",
            "127.0.0.1:8375@evil.example",
            "evil.example:127.0.0.1",
            "[evil.example]",
            "::1",
            "mac",
            "0.0.0.0:8375",
            "[::]:8375",
            "[::ffff:127.0.0.1]:8375",
            "host.docker.internal:8375",
        ] {
            assert!(!host(no), "{no}");
        }
        assert!(!passes(Method::Get, "/", &[]), "no Host");
        let two = [("Host", "localhost"), ("Host", "evil.example")];
        assert!(!passes(Method::Get, "/", &two));
    }

    #[test]
    fn docker_reads_the_metrics_and_nothing_else() {
        let docker = [("Host", "host.docker.internal:8375")];
        assert!(passes(Method::Get, "/metrics", &docker));
        for path in ["/", "/api/active", "/metrics/", "/api/send"] {
            assert!(!passes(Method::Get, path, &docker), "{path}");
        }
    }

    #[test]
    fn the_origin_is_the_address_asked() {
        let from = |origin| {
            let h = [("Host", "mac.local:8375"), ("Origin", origin)];
            passes(Method::Post, "/api/send", &h)
        };
        assert!(from("http://mac.local:8375"));
        for no in [
            "https://evil.example",
            "null",
            "",
            "http://mac.local",
            "http://mac.local:3001",
            "https://mac.local:8375",
            "http://localhost:8375",
            "http://mac.local:8375.evil.example",
        ] {
            assert!(!from(no), "{no}");
        }
    }

    #[test]
    fn a_link_opens_a_page_and_nothing_else() {
        let from = |method: Method, path, site, mode, dest| {
            let h = [
                ("Host", "localhost:8375"),
                ("Sec-Fetch-Site", site),
                ("Sec-Fetch-Mode", mode),
                ("Sec-Fetch-Dest", dest),
            ];
            passes(method, path, &h)
        };
        // The page's own requests, and an address typed by hand.
        assert!(from(
            Method::Post,
            "/api/send",
            "same-origin",
            "cors",
            "empty"
        ));
        assert!(from(
            Method::Get,
            "/api/active",
            "none",
            "navigate",
            "document"
        ));
        // `same-site` is another port of this machine: another program's page.
        for site in ["cross-site", "same-site"] {
            for page in ["/", "/board", "/tasks/hive", "/metrics"] {
                assert!(from(Method::Get, page, site, "navigate", "document"));
                assert!(!from(Method::Get, page, site, "navigate", "iframe"));
                assert!(!from(Method::Get, page, site, "no-cors", "image"));
                assert!(!from(Method::Post, page, site, "navigate", "document"));
            }
            for api in ["/api/active", "/hls/x"] {
                assert!(!from(Method::Get, api, site, "navigate", "document"));
                assert!(!from(Method::Get, api, site, "no-cors", "image"));
            }
        }
    }

    #[test]
    fn a_new_name_of_this_machine_is_found_later() {
        let Some(name) = local_name() else {
            return; // no `hostname` here
        };
        let mut g = Guard {
            own_name: Some("before.local".into()),
            asked: Instant::now(),
        };
        assert!(!g.is_own(&name), "just asked");
        if let Some(then) = Instant::now().checked_sub(ASK_AGAIN) {
            g.asked = then;
            assert!(g.is_own(&name));
            assert!(!g.is_own("before.local"));
        }
    }
}
