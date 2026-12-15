//! Whether a conversation's prompt cache is still warm, estimated from its transcript.
//!
//! Every reply records what it did to the cache (`message.usage`), so nothing here is a
//! per-model table. The rules are the prompt-caching docs' (checked 2026-12-15):
//!
//! - An entry lives 5 minutes or 1 hour, by the class it was written with, and using it
//!   restarts that full lifetime ("refreshed each time the cached content is used").
//! - The lifetime runs from the START of the request, not the end of its response. The
//!   transcript stamps replies as they arrive, so the clock starts at the entry that
//!   triggered the request: the prompt or tool result just before the reply.
//!
//! It is an estimate of the server's state, not a reading of it. A `/model` switch
//! invalidates the cache and leaves no trace until the next reply: it reads warm until then.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const HOUR: u32 = 3600;
const FIVE_MIN: u32 = 300;

/// What goes on the wire: the expiry INSTANT, never a state, so a cached scan doesn't go
/// stale and a client colours it against its own clock between polls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheInfo {
    /// When the cache expires (epoch ms).
    pub expires_ms: i64,
    /// The entry's lifetime: 3600 or 300. Decides how early "expiring" starts.
    pub ttl_secs: u32,
    /// The context the next message rewrites once it is cold.
    #[serde(default)]
    pub tokens: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Warmth {
    Warm,
    Expiring,
    Cold,
}

impl CacheInfo {
    /// `cacheState` in `board.html` and `web.html` is the same rule.
    pub fn warmth(&self, now: DateTime<Utc>) -> Warmth {
        let margin_secs = if self.ttl_secs >= HOUR { 600 } else { 60 };
        match self.expires_ms - now.timestamp_millis() {
            left if left <= 0 => Warmth::Cold,
            left if left <= margin_secs * 1000 => Warmth::Expiring,
            _ => Warmth::Warm,
        }
    }

    pub fn secs_left(&self, now: DateTime<Utc>) -> u64 {
        ((self.expires_ms - now.timestamp_millis()).max(0) as u64).div_ceil(1000)
    }
}

/// For a `cache` field read off the wire: a value this build can't read is unknown, and
/// must not cost the row it sits on.
pub fn lenient<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<CacheInfo>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(d)?).ok())
}

/// Reads the cache clock off transcript lines, fed oldest first (see [`CacheScan::see`]).
#[derive(Debug, Default)]
pub struct CacheScan {
    /// The last main-thread `user` entry no reply has answered yet.
    asked: Option<DateTime<Utc>>,
    /// The reply being read. One reply is several lines sharing an id and its usage.
    reply: Option<String>,
    start: Option<DateTime<Utc>>,
    ttl_secs: Option<u32>,
    tokens: u64,
    /// `start` is certainly the request's: its prompt AND an earlier reply were seen. In a
    /// tail cut mid-reply, a first `user` line may be a tool result that landed between
    /// two lines of that reply, so a prompt with nothing before it proves nothing.
    anchored: bool,
    compacted: bool,
}

impl CacheScan {
    pub fn see(&mut self, v: &Value) {
        let str_at = |p: &str| v.pointer(p).and_then(Value::as_str);
        // Subagents have caches of their own.
        if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let kind = str_at("/type");
        if kind == Some("system") && str_at("/subtype") == Some("compact_boundary") {
            // The context that was cached is gone; what replaces it isn't cached yet.
            *self = CacheScan {
                compacted: true,
                ..Default::default()
            };
            return;
        }
        let Some(at) = str_at("/timestamp")
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.with_timezone(&Utc))
        else {
            return;
        };
        match kind {
            Some("user") => self.asked = Some(at),
            Some("assistant") => self.see_reply(v, at),
            _ => {}
        }
    }

    fn see_reply(&mut self, v: &Value, at: DateTime<Utc>) {
        let n = |p: &str| {
            v.pointer("/message/usage")
                .and_then(|u| u.pointer(p))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        let read = n("/cache_read_input_tokens");
        let wrote = n("/cache_creation_input_tokens");
        // Touched no cache, so moved no clock: `<synthetic>` (all zeros), or uncached.
        if read + wrote == 0 {
            return;
        }
        let id = v.pointer("/message/id").and_then(Value::as_str);
        if id.is_none() || id != self.reply.as_deref() {
            // A tool result can land between two lines of one reply; it belongs to the
            // next request, hence "once per id" and not "the last user line".
            let asked = self.asked.take();
            self.anchored = asked.is_some() && self.reply.is_some();
            self.start = Some(asked.unwrap_or(at));
            self.reply = id.map(str::to_string);
        }
        self.tokens = read + wrote + n("/input_tokens");
        // A mixed write reads as 1h: the longer class always covers the front of the
        // prompt. A pure read keeps the class of the entry that was read; a write whose
        // class isn't given is unknown, not the previous one's.
        if n("/cache_creation/ephemeral_1h_input_tokens") > 0 {
            self.ttl_secs = Some(HOUR);
        } else if n("/cache_creation/ephemeral_5m_input_tokens") > 0 {
            self.ttl_secs = Some(FIVE_MIN);
        } else if wrote > 0 {
            self.ttl_secs = None;
        }
    }

    /// Nothing further back in the transcript could change the answer.
    pub fn settled(&self) -> bool {
        self.compacted || (self.anchored && self.ttl_secs.is_some())
    }

    /// `None` = unknown (no usable reply): never drawn as anything.
    pub fn finish(&self) -> Option<CacheInfo> {
        let ttl_secs = self.ttl_secs?;
        Some(CacheInfo {
            expires_ms: self.start?.timestamp_millis() + i64::from(ttl_secs) * 1000,
            ttl_secs,
            tokens: self.tokens,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn t(s: &str) -> DateTime<Utc> {
        format!("2026-12-15T{s}Z").parse().unwrap()
    }

    fn user(at: &str) -> Value {
        json!({"type": "user", "timestamp": format!("2026-12-15T{at}Z")})
    }

    fn reply(id: &str, at: &str, read: u64, w1h: u64, w5m: u64) -> Value {
        json!({"type": "assistant", "timestamp": format!("2026-12-15T{at}Z"),
        "message": {"id": id, "usage": {
            "input_tokens": 2, "cache_read_input_tokens": read,
            "cache_creation_input_tokens": w1h + w5m,
            "cache_creation": {"ephemeral_1h_input_tokens": w1h, "ephemeral_5m_input_tokens": w5m}}}})
    }

    fn scan(lines: &[Value]) -> CacheScan {
        let mut s = CacheScan::default();
        lines.iter().for_each(|l| s.see(l));
        s
    }

    fn expires(lines: &[Value]) -> i64 {
        scan(lines).finish().unwrap().expires_ms
    }

    #[test]
    fn the_clock_starts_at_the_request_and_runs_for_the_class_of_the_last_reply() {
        let lines = [
            user("10:00:00"),
            reply("a", "10:00:30", 0, 100, 0),
            user("11:00:00"),
            reply("b", "11:04:00", 100, 0, 50),
        ];
        let c = scan(&lines).finish().unwrap();
        assert_eq!(c.ttl_secs, 300);
        assert_eq!(c.tokens, 152);
        assert_eq!(c.expires_ms, t("11:05:00").timestamp_millis());
        assert_eq!(
            expires(&lines[..2]),
            t("11:00:00").timestamp_millis(),
            "1h class"
        );
    }

    #[test]
    fn a_tool_result_between_the_lines_of_one_reply_does_not_move_its_start() {
        let lines = [
            user("10:00:00"),
            reply("a", "10:00:30", 0, 100, 0),
            user("10:00:40"),
            reply("a", "10:00:41", 0, 100, 0),
        ];
        assert_eq!(expires(&lines), t("11:00:00").timestamp_millis());
    }

    #[test]
    fn a_reply_that_only_read_refreshes_the_class_it_read() {
        let lines = [
            user("10:00:00"),
            reply("a", "10:00:30", 0, 100, 0),
            user("10:30:00"),
            reply("b", "10:30:05", 100, 0, 0),
        ];
        assert_eq!(expires(&lines), t("11:30:00").timestamp_millis());
    }

    #[test]
    fn sidechain_synthetic_and_uncached_replies_move_nothing() {
        let mut side = reply("s", "10:40:00", 0, 0, 9);
        side["isSidechain"] = json!(true);
        let mut side_user = user("10:39:00");
        side_user["isSidechain"] = json!(true);
        let lines = [
            user("10:00:00"),
            reply("a", "10:00:30", 0, 100, 0),
            side_user,
            side,
            user("10:50:00"),
            reply("synthetic", "10:50:01", 0, 0, 0),
        ];
        let c = scan(&lines).finish().unwrap();
        assert_eq!(
            (c.expires_ms, c.ttl_secs, c.tokens),
            (t("11:00:00").timestamp_millis(), 3600, 102)
        );
    }

    #[test]
    fn unknown_without_a_usable_reply_or_after_a_compact() {
        assert_eq!(scan(&[user("10:00:00")]).finish(), None);
        let read_only = scan(&[user("10:00:00"), reply("a", "10:00:01", 5, 0, 0)]);
        assert_eq!(read_only.finish(), None, "class never seen");
        assert!(!read_only.settled(), "worth looking further back");
        let compacted = scan(&[
            user("10:00:00"),
            reply("a", "10:00:01", 0, 5, 0),
            json!({"type": "system", "subtype": "compact_boundary",
                   "timestamp": "2026-12-15T10:10:00Z"}),
            user("10:10:01"),
        ]);
        assert_eq!(compacted.finish(), None);
        assert!(
            compacted.settled(),
            "the answer is unknown, not further back"
        );
    }

    #[test]
    fn the_clock_starts_again_after_a_compact() {
        let mut lines = vec![
            user("10:00:00"),
            reply("a", "10:00:01", 0, 900, 0),
            json!({"type": "system", "subtype": "compact_boundary"}),
            user("10:10:00"),
            reply("b", "10:10:05", 7, 0, 0),
        ];
        assert_eq!(scan(&lines).finish(), None, "the old class is gone");
        lines.push(user("10:20:00"));
        lines.push(reply("c", "10:20:05", 7, 0, 30));
        let c = scan(&lines).finish().unwrap();
        assert_eq!(
            (c.expires_ms, c.tokens),
            (t("10:25:00").timestamp_millis(), 39)
        );
    }

    #[test]
    fn a_start_a_cut_tail_cannot_vouch_for_is_worth_a_wider_read() {
        let full = [
            user("10:00:00"),
            reply("a", "10:00:30", 0, 100, 0),
            user("10:00:40"),
            reply("a", "10:00:41", 0, 100, 0),
            reply("b", "10:00:50", 100, 5, 0),
        ];
        // Cut between the lines of `a`: before the tool result, then after it.
        for cut in 2..4 {
            let s = scan(&full[cut..]);
            assert!(!s.settled(), "cut at {cut}");
            assert!(s.finish().is_some(), "still an answer if nothing is wider");
        }
        // With a line of `a` ahead of it, the tool result is certainly what asked for `b`.
        assert!(scan(&full[1..]).settled());
        assert_eq!(scan(&full[1..]).finish(), scan(&full).finish());
    }

    #[test]
    fn a_write_of_both_classes_is_1h_and_one_of_neither_is_unknown() {
        let both = [user("10:00:00"), reply("a", "10:00:01", 0, 100, 50)];
        assert_eq!(scan(&both).finish().unwrap().ttl_secs, 3600);
        let mut untold = reply("b", "10:10:01", 100, 9, 0);
        untold["message"]["usage"]["cache_creation"] = Value::Null;
        let lines = [both[0].clone(), both[1].clone(), user("10:10:00"), untold];
        assert_eq!(scan(&lines).finish(), None);
    }

    #[test]
    fn the_last_second_is_not_zero() {
        let now = t("12:00:00");
        let c = CacheInfo {
            expires_ms: now.timestamp_millis() + 500,
            ttl_secs: 3600,
            tokens: 0,
        };
        assert_eq!((c.warmth(now), c.secs_left(now)), (Warmth::Expiring, 1));
    }

    #[test]
    fn both_pages_carry_the_same_rule_as_warmth() {
        let body = "  const left = expiresMs - Date.now();\n  if (left <= 0) return 'cold';\n  \
                    return left <= (ttlSecs >= 3600 ? 600 : 60) * 1000 ? 'expiring' : '';\n";
        for page in [
            include_str!("../serve/web.html"),
            include_str!("../serve/board.html"),
        ] {
            assert!(page.contains(body), "cacheState differs from `warmth`");
        }
    }

    #[test]
    fn warmth_at_the_boundaries_of_both_classes() {
        for (ttl_secs, margin) in [(3600, 600), (300, 60)] {
            let end = t("12:00:00");
            let c = CacheInfo {
                expires_ms: end.timestamp_millis(),
                ttl_secs,
                tokens: 0,
            };
            let before = |s: i64| c.warmth(end - chrono::Duration::seconds(s));
            assert_eq!(before(margin + 1), Warmth::Warm);
            assert_eq!(before(margin), Warmth::Expiring);
            assert_eq!(before(1), Warmth::Expiring);
            assert_eq!(before(0), Warmth::Cold);
            assert_eq!(before(-9999), Warmth::Cold);
        }
    }
}
