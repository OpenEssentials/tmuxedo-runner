//! Agent status events in the machine event log (plan agent-events, item event-log).
//!
//! `agent.ready`, `agent.limits`, `agent.context` and `tool.progress` go to the chat
//! stream (attached clients, the chat's own log) and, through [`Mirror::pick`], ALSO
//! to the durable machine event log (`queue_event`, web `GET /machines/{id}/events`,
//! `type=agent.limits` …), so a client can follow them without holding a chat open.
//! The machine event's `type` is the chat event's kind; its `data` is the chat
//! event as already masked and fitted, without the chat's own `seq`/`at`/`type`,
//! plus `agent` (the chat's plugin); `paneId` is `""` (as `chat_needs`).
//!
//! The machine log is durable and every row is stored by web, so the chatty two are
//! thinned here, on top of whatever the chat stream already throttles:
//! `tool.progress` at most once per call per [`EVERY`], `agent.context` at most once
//! per chat per [`EVERY`]. `agent.ready` (once per start) and `agent.limits` (emitted
//! only when they change) always go.

use serde_json::Value;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The chat event kinds that are also machine events.
pub const MIRRORED: &[&str] = &["agent.ready", "agent.limits", "agent.context", "tool.progress"];

/// Least time between two mirrored `tool.progress` (per call) or `agent.context` (per chat).
pub const EVERY: Duration = Duration::from_secs(60);

/// At most this many throttle keys per chat (a chat with thousands of tool calls stays small).
const MAX_KEYS: usize = 256;

/// Per chat: when each thinned event last went to the machine log.
#[derive(Default)]
pub struct Mirror {
    last: HashMap<String, Instant>,
}

impl Mirror {
    /// The machine event for chat event `v` (kind `kind`), or None when it is not one of
    /// [`MIRRORED`] or is thinned out. `v` is the chat event as it went to the log.
    pub fn pick(&mut self, kind: &str, v: &Value, agent: &str, now: Instant) -> Option<Value> {
        if !MIRRORED.contains(&kind) {
            return None;
        }
        let key = match kind {
            "tool.progress" => Some(format!("p:{}", v["toolId"].as_str().unwrap_or(""))),
            "agent.context" => Some("c".to_string()),
            _ => None,
        };
        if let Some(key) = key {
            if self
                .last
                .get(&key)
                .is_some_and(|t| now.saturating_duration_since(*t) < EVERY)
            {
                return None;
            }
            if self.last.len() >= MAX_KEYS && !self.last.contains_key(&key) {
                // Forget the calls that finished long ago; the chat-wide key stays.
                self.last
                    .retain(|k, t| k == "c" || now.saturating_duration_since(*t) < EVERY);
                if self.last.len() >= MAX_KEYS {
                    return None;
                }
            }
            self.last.insert(key, now);
        }
        let mut data = v.clone();
        if let Some(o) = data.as_object_mut() {
            o.remove("seq");
            o.remove("at");
            o.remove("type");
            o.insert("agent".into(), Value::String(agent.into()));
        }
        Some(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(kind: &str, extra: Value) -> Value {
        let mut v = json!({"seq": 7, "at": "2026-11-27T12:00:00Z", "sessionId": "s1", "turnId": "t1", "type": kind});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    }

    #[test]
    fn agent_status_events_go_to_the_machine_log_proof_agent_events_event_log() {
        // proof:agent-events/event-log
        let mut m = Mirror::default();
        let t0 = Instant::now();
        let limits = ev(
            "agent.limits",
            json!({"windows": {"five_hour": {"used_pct": 42, "resets_at": "2026-11-27T15:00:00Z", "status": "allowed"}}, "source": "agent"}),
        );
        let d = m.pick("agent.limits", &limits, "claude", t0).expect("limits mirrored");
        assert_eq!(d["sessionId"], "s1");
        assert_eq!(d["turnId"], "t1");
        assert_eq!(d["agent"], "claude");
        assert_eq!(d["windows"]["five_hour"]["used_pct"], 42);
        assert!(d.get("seq").is_none() && d.get("at").is_none() && d.get("type").is_none());
        // Limits and ready are never thinned (they only come on change / once per start).
        assert!(m.pick("agent.limits", &limits, "claude", t0).is_some());
        let ready = ev(
            "agent.ready",
            json!({"model": "claude-opus-5-5", "mcp": [{"name": "x", "status": "failed"}]}),
        );
        assert!(m.pick("agent.ready", &ready, "claude", t0).is_some());
        assert!(m.pick("agent.ready", &ready, "claude", t0).is_some());
        // Everything else in the chat stream stays out of the machine log.
        for k in [
            "message.done",
            "tool.started",
            "turn.done",
            "notice",
            "message.delta",
            "usage",
        ] {
            assert!(m.pick(k, &ev(k, json!({})), "claude", t0).is_none(), "{k}");
        }
    }

    #[test]
    fn progress_is_thinned_per_call_and_context_per_chat() {
        let mut m = Mirror::default();
        let t0 = Instant::now();
        let a = ev(
            "tool.progress",
            json!({"toolId": "a", "tool": "Bash", "elapsedMs": 30000}),
        );
        let b = ev(
            "tool.progress",
            json!({"toolId": "b", "tool": "Bash", "elapsedMs": 30000}),
        );
        assert!(m.pick("tool.progress", &a, "claude", t0).is_some());
        assert!(
            m.pick("tool.progress", &b, "claude", t0).is_some(),
            "another call is not held back"
        );
        assert!(m
            .pick("tool.progress", &a, "claude", t0 + Duration::from_secs(30))
            .is_none());
        assert!(m.pick("tool.progress", &a, "claude", t0 + EVERY).is_some());
        let c = ev("agent.context", json!({"input_tokens": 1000}));
        assert!(m.pick("agent.context", &c, "claude", t0).is_some());
        assert!(m
            .pick("agent.context", &c, "claude", t0 + Duration::from_secs(59))
            .is_none());
        assert!(m.pick("agent.context", &c, "claude", t0 + EVERY).is_some());
    }

    #[test]
    fn many_calls_keep_the_throttle_bounded() {
        let mut m = Mirror::default();
        let t0 = Instant::now();
        for i in 0..MAX_KEYS * 3 {
            let p = ev("tool.progress", json!({"toolId": format!("c{i}")}));
            // Each call a minute apart: the old keys are forgotten, the new call still goes.
            assert!(m.pick("tool.progress", &p, "claude", t0 + EVERY * i as u32).is_some());
        }
        assert!(m.last.len() <= MAX_KEYS);
    }
}
