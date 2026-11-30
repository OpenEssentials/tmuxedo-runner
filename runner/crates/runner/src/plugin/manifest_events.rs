//! Plugins subscribing to agent status events (plan `agent-events`, item
//! `plugin-sub`; docs/design/plugins.md §9.3 `events.receive`, the
//! vocabulary in docs/protocol.md "Agent status events").
//!
//! A plugin lists the events it wants at the top of its manifest
//! (`events = ["agent.limits", "tool.progress"]`) and declares the
//! capability `events.receive`. The host is the one that checks: whatever
//! delivers events to plugins (an add-on's event command, a helper, a
//! client surface) asks [`EventRouter::route`] which plugins get one event,
//! and the router hands it only to an enabled plugin that holds the
//! capability **and** listed that event, at a bounded rate:
//!
//! - `tool.progress`: at most once per 30 s per tool call (the key);
//! - `agent.context`: at most once per 5 s per chat (the key);
//! - `agent.limits`: only when the reading changed for that key;
//! - `agent.ready`, `turn.done`: each one (they are once per start / turn);
//! - and never more than [`EVENTS_PER_SECOND`] events a second to one plugin.
//!
//! The vocabulary is closed here ([`SUBSCRIBABLE_EVENTS`]) so a manifest
//! that names an event the host does not send is refused by the linter
//! instead of waiting for nothing. Names only: nothing here knows which
//! plugin consumes what (tmuxedo names no consumer).

use super::manifest::Manifest;
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

/// Capability a manifest with `events` must declare.
pub const EVENTS_CAPABILITY: &str = "events.receive";

/// The agent status events a plugin may subscribe to.
pub const SUBSCRIBABLE_EVENTS: &[&str] = &[
    "agent.limits",
    "agent.ready",
    "agent.context",
    "tool.progress",
    "turn.done",
];

/// Most events one plugin is handed in one second, whatever their type.
pub const EVENTS_PER_SECOND: u32 = 10;

/// Most keys the router remembers before it forgets the oldest.
const MAX_KEYS: usize = 4096;

/// The shortest gap between two deliveries of `event` with the same key to
/// the same plugin.
pub fn min_gap(event: &str) -> Duration {
    match event {
        "tool.progress" => Duration::from_secs(30),
        "agent.context" => Duration::from_secs(5),
        _ => Duration::ZERO,
    }
}

/// Events delivered only when their payload changed since the last one.
fn on_change_only(event: &str) -> bool {
    event == "agent.limits"
}

impl Manifest {
    /// Whether the host may hand this plugin `event`: it declared
    /// `events.receive`, listed the event, and the host sends that event.
    pub fn receives(&self, event: &str) -> bool {
        self.has(EVENTS_CAPABILITY) && SUBSCRIBABLE_EVENTS.contains(&event) && self.events.iter().any(|e| e == event)
    }

    pub(super) fn lint_events(&self, e: &mut Vec<String>) {
        if self.events.is_empty() {
            if self.has(EVENTS_CAPABILITY) {
                e.push(format!("capability {EVENTS_CAPABILITY} lists no events"));
            }
            return;
        }
        if !self.has(EVENTS_CAPABILITY) {
            e.push(format!("events needs capability {EVENTS_CAPABILITY}"));
        }
        let mut seen = BTreeSet::new();
        for ev in &self.events {
            if !SUBSCRIBABLE_EVENTS.contains(&ev.as_str()) {
                e.push(format!("events {ev:?} is not one of {SUBSCRIBABLE_EVENTS:?}"));
            } else if !seen.insert(ev.as_str()) {
                e.push(format!("events lists {ev:?} twice"));
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Last {
    at: Instant,
    hash: u64,
}

#[derive(Debug, Clone, Copy)]
struct Second {
    start: Instant,
    count: u32,
}

/// Decides, event by event, which subscribed plugins get it (the
/// capability check and the rate limits above). One per runner.
#[derive(Debug, Default)]
pub struct EventRouter {
    last: HashMap<(String, String, String), Last>,
    second: HashMap<String, Second>,
}

fn payload_hash(v: &Value) -> u64 {
    let mut h = DefaultHasher::new();
    v.to_string().hash(&mut h);
    h.finish()
}

impl EventRouter {
    pub fn new() -> Self {
        Self::default()
    }

    /// The ids of the plugins in `enabled` that get `event` now. `key` says
    /// what the event is about (a tool call for `tool.progress`, a chat or
    /// account otherwise), so one busy tool does not hold back another.
    /// A plugin that is handed the event is counted against its limits; one
    /// that is not is not.
    pub fn route<'a>(
        &mut self,
        enabled: impl IntoIterator<Item = &'a Manifest>,
        event: &str,
        key: &str,
        payload: &Value,
        now: Instant,
    ) -> Vec<String> {
        let hash = payload_hash(payload);
        let gap = min_gap(event);
        let mut out = vec![];
        for m in enabled {
            if !m.receives(event) || out.contains(&m.id) {
                continue;
            }
            let k = (m.id.clone(), event.to_string(), key.to_string());
            if let Some(l) = self.last.get(&k) {
                if on_change_only(event) && l.hash == hash {
                    continue;
                }
                if now.saturating_duration_since(l.at) < gap {
                    continue;
                }
            }
            let s = self
                .second
                .entry(m.id.clone())
                .or_insert(Second { start: now, count: 0 });
            if now.saturating_duration_since(s.start) >= Duration::from_secs(1) {
                *s = Second { start: now, count: 0 };
            }
            if s.count >= EVENTS_PER_SECOND {
                continue;
            }
            s.count += 1;
            self.last.insert(k, Last { at: now, hash });
            out.push(m.id.clone());
        }
        if self.last.len() > MAX_KEYS {
            self.forget_oldest();
        }
        out
    }

    /// Drops the older half of the remembered keys (a key forgotten only
    /// means its next event is delivered at once).
    fn forget_oldest(&mut self) {
        let mut ats: Vec<Instant> = self.last.values().map(|l| l.at).collect();
        ats.sort();
        let cut = ats[ats.len() / 2];
        self.last.retain(|_, l| l.at > cut);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn manifest(id: &str, top: &str) -> Manifest {
        Manifest::parse(&format!(
            "schema = 1\nid = \"{id}\"\nname = \"Demo\"\nversion = \"0.1.0\"\ncontract = \"1\"\n{top}\n[agent]\nlabels = [\"codex\"]\n"
        ))
        .unwrap()
    }

    fn sub(id: &str, events: &str) -> Manifest {
        manifest(id, &format!("capabilities = [\"events.receive\"]\nevents = [{events}]"))
    }

    #[test]
    fn a_subscribed_manifest_lints_clean_proof_agent_events_plugin_sub() {
        // proof:agent-events/plugin-sub
        let m = sub("demo", "\"agent.limits\", \"tool.progress\"");
        assert_eq!(m.lint(), Vec::<String>::new());
        assert!(m.receives("agent.limits"));
        assert!(m.receives("tool.progress"));
        assert!(!m.receives("agent.ready"), "not listed");
    }

    #[test]
    fn the_linter_refuses_a_bad_subscription() {
        let no_cap = manifest("demo", "events = [\"agent.limits\"]");
        assert!(
            no_cap
                .lint()
                .iter()
                .any(|l| l == "events needs capability events.receive"),
            "{:?}",
            no_cap.lint()
        );

        let unknown = sub("demo", "\"agent.limits\", \"agent.secrets\"");
        assert!(unknown
            .lint()
            .iter()
            .any(|l| l.starts_with("events \"agent.secrets\" is not one of")));

        let twice = sub("demo", "\"turn.done\", \"turn.done\"");
        assert!(twice.lint().iter().any(|l| l == "events lists \"turn.done\" twice"));

        let empty = sub("demo", "");
        assert!(empty
            .lint()
            .iter()
            .any(|l| l == "capability events.receive lists no events"));

        // A live source cannot ask for it (it is for agent plugins).
        let live = Manifest::parse(
            "schema = 1\nid = \"cam\"\nname = \"Cam\"\nversion = \"0.1.0\"\ncontract = \"1\"\nkind = \"live-source\"\ncapabilities = [\"live.capture\", \"events.receive\"]\nevents = [\"agent.limits\"]\n[live]\nkinds = [\"test\"]\n",
        )
        .unwrap();
        assert!(
            live.lint()
                .iter()
                .any(|l| l.contains("events.receive") && l.contains("not a live source")),
            "{:?}",
            live.lint()
        );
        assert!(
            live.lint().iter().any(|l| l.contains("a live source has no events")),
            "{:?}",
            live.lint()
        );
    }

    #[test]
    fn the_host_checks_the_capability_not_the_list_alone() {
        // A manifest that lists events without the capability (lint never
        // run, or ignored) still gets nothing.
        let sneaky = manifest("sneaky", "events = [\"agent.limits\"]");
        let honest = sub("honest", "\"agent.limits\"");
        let deaf = manifest("deaf", "");
        let mut r = EventRouter::new();
        let got = r.route(
            [&sneaky, &honest, &deaf],
            "agent.limits",
            "acct",
            &json!({"windows": {}}),
            Instant::now(),
        );
        assert_eq!(got, vec!["honest".to_string()]);
        // An event the host does not send is never routed, even if listed.
        let odd = Manifest {
            events: vec!["chat.secret".into()],
            ..sub("odd", "\"turn.done\"")
        };
        assert!(r
            .route([&odd], "chat.secret", "k", &json!({}), Instant::now())
            .is_empty());
    }

    #[test]
    fn limits_go_only_when_they_change() {
        let m = sub("demo", "\"agent.limits\"");
        let mut r = EventRouter::new();
        let t = Instant::now();
        let a = json!({"windows": {"five_hour": {"usedPct": 40}}});
        let b = json!({"windows": {"five_hour": {"usedPct": 41}}});
        assert_eq!(r.route([&m], "agent.limits", "acct", &a, t).len(), 1);
        assert!(r
            .route([&m], "agent.limits", "acct", &a, t + Duration::from_secs(5))
            .is_empty());
        assert_eq!(
            r.route([&m], "agent.limits", "acct", &b, t + Duration::from_secs(6))
                .len(),
            1
        );
        // Another key (another account) is its own reading.
        assert_eq!(
            r.route([&m], "agent.limits", "other", &b, t + Duration::from_secs(7))
                .len(),
            1
        );
    }

    #[test]
    fn progress_is_throttled_per_tool_call() {
        let m = sub("demo", "\"tool.progress\"");
        let mut r = EventRouter::new();
        let t = Instant::now();
        let p = |ms: u64| json!({"toolId": "t1", "elapsedMs": ms});
        assert_eq!(r.route([&m], "tool.progress", "t1", &p(1000), t).len(), 1);
        assert!(r
            .route([&m], "tool.progress", "t1", &p(11000), t + Duration::from_secs(10))
            .is_empty());
        // A second tool call is not held back by the first.
        assert_eq!(
            r.route([&m], "tool.progress", "t2", &p(1000), t + Duration::from_secs(10))
                .len(),
            1
        );
        assert_eq!(
            r.route([&m], "tool.progress", "t1", &p(31000), t + Duration::from_secs(30))
                .len(),
            1
        );
    }

    #[test]
    fn one_plugin_gets_at_most_ten_a_second() {
        let m = sub("demo", "\"turn.done\"");
        let mut r = EventRouter::new();
        let t = Instant::now();
        let n = (0..25)
            .filter(|i| {
                !r.route([&m], "turn.done", &format!("chat{i}"), &json!({}), t)
                    .is_empty()
            })
            .count();
        assert_eq!(n, EVENTS_PER_SECOND as usize);
        // The next second starts afresh.
        assert_eq!(
            r.route([&m], "turn.done", "late", &json!({}), t + Duration::from_secs(1))
                .len(),
            1
        );
    }

    #[test]
    fn a_dropped_event_does_not_count_against_the_gap() {
        // Over the per-second cap, a tool's first progress is dropped; the
        // next one is not then held back 30 s by a delivery that never was.
        let m = sub("demo", "\"tool.progress\", \"turn.done\"");
        let mut r = EventRouter::new();
        let t = Instant::now();
        for i in 0..EVENTS_PER_SECOND {
            r.route([&m], "turn.done", &format!("c{i}"), &json!({}), t);
        }
        assert!(r.route([&m], "tool.progress", "t1", &json!({}), t).is_empty());
        assert_eq!(
            r.route([&m], "tool.progress", "t1", &json!({}), t + Duration::from_secs(1))
                .len(),
            1
        );
    }

    #[test]
    fn the_router_forgets_old_keys_without_losing_new_ones() {
        let m = sub("demo", "\"agent.limits\"");
        let mut r = EventRouter::new();
        let t = Instant::now();
        for i in 0..(MAX_KEYS + 1) {
            // A new second each time so the per-second cap stays out of it.
            r.route(
                [&m],
                "agent.limits",
                &format!("k{i}"),
                &json!(1),
                t + Duration::from_secs(i as u64),
            );
        }
        assert!(r.last.len() <= MAX_KEYS / 2 + 1, "{}", r.last.len());
        let newest = format!("k{MAX_KEYS}");
        assert!(r
            .route(
                [&m],
                "agent.limits",
                &newest,
                &json!(1),
                t + Duration::from_secs(MAX_KEYS as u64 + 1)
            )
            .is_empty());
    }
}
