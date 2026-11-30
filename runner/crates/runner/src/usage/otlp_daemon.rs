//! The daemon side of the local OTLP receiver (crate::usage::otlp): data
//! points become tokens and cost per pane or chat (by the agent's session
//! id), credited to the workflow run step the pane belongs to, and a local
//! `usage_metered` event (`events.subscribe` with `usage.metered`).

use super::otlp::{self, Meter, Point};
use crate::daemon::Daemon;
use crate::events::Event;
use crate::plugin::Host;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Panes and chats whose totals are kept (the oldest go first).
const KEPT_MAX: usize = 256;

/// What one pane's or chat's agent used since the runner started.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Spent {
    pub plugin: String,
    pub tokens: u64,
    pub cost_usd: f64,
    /// An API-key login (pay per use).
    pub metered: bool,
    pub last_ms: u64,
}

#[derive(Default)]
pub struct Metered {
    meter: Meter,
    /// `pane:<id>` or `chat:<id>` → its totals.
    by: BTreeMap<String, Spent>,
}

impl Metered {
    fn add(&mut self, key: &str, plugin: &str, tokens: u64, cost: f64, metered: bool, now_ms: u64) -> Spent {
        if !self.by.contains_key(key) && self.by.len() >= KEPT_MAX {
            if let Some(old) = self.by.iter().min_by_key(|(_, s)| s.last_ms).map(|(k, _)| k.clone()) {
                self.by.remove(&old);
            }
        }
        let s = self.by.entry(key.to_string()).or_default();
        if s.plugin != plugin {
            *s = Spent {
                plugin: plugin.to_string(),
                ..Default::default()
            };
        }
        s.tokens = s.tokens.saturating_add(tokens);
        s.cost_usd += cost;
        s.metered = metered;
        s.last_ms = now_ms;
        s.clone()
    }
}

/// Plugins whose person has telemetry of their own for the agent: their
/// environment, the terminal's (`shell_env`) or the agent's own settings.
pub fn theirs(plugins: &Host, shell_env: &BTreeMap<String, String>, home: &str) -> BTreeSet<String> {
    let lookup = |k: &str| std::env::var(k).ok().or_else(|| shell_env.get(k).cloned());
    plugins
        .ids()
        .into_iter()
        .filter(|id| {
            plugins
                .get(id)
                .and_then(|p| p.manifest().usage.as_ref()?.source("otlp")?.otlp.clone())
                .is_some_and(|o| otlp::user_owns(&o, &lookup, Path::new(home)))
        })
        .map(str::to_string)
        .collect()
}

impl Daemon {
    fn otlp_env(&self, k: &str) -> Option<String> {
        std::env::var(k)
            .ok()
            .or_else(|| self.launch.effective_shell().env.get(k).cloned())
    }

    /// One export from the receiver: each plugin with AI usage on reads its
    /// own counters; a session no pane or chat of that plugin has is dropped.
    pub(crate) async fn otlp_intake(&mut self, points: Vec<Point>) {
        let now_ms = crate::util::now_ms();
        let ids: Vec<String> = self.plugins.ids().into_iter().map(str::to_string).collect();
        for id in ids {
            if !self.plugins.usage_enabled(&id) || self.plugins.otlp_theirs.contains(&id) {
                continue;
            }
            let Some(o) = self
                .plugins
                .get(&id)
                .and_then(|p| p.manifest().usage.as_ref()?.source("otlp")?.otlp.clone())
            else {
                continue;
            };
            let metered = otlp::metered(&o, &|k| self.otlp_env(k));
            for a in otlp::tally(&o, &points, &mut self.otlp.meter) {
                let pane = self
                    .state
                    .panes
                    .iter()
                    .find(|p| p.meta.session_id.as_deref() == Some(a.session.as_str()))
                    .map(|p| p.pane.id.clone())
                    .filter(|p| self.panes.get(p).is_some_and(|rt| !rt.closing));
                let chat = pane.is_none().then(|| {
                    self.chats
                        .sessions
                        .iter()
                        .find(|(_, s)| {
                            s.meta.vendor_session == a.session && (s.meta.plugin == id || s.meta.plugin.is_empty())
                        })
                        .map(|(k, _)| k.clone())
                });
                let (key, mut data) = match (&pane, chat.flatten()) {
                    (Some(p), _) => (format!("pane:{p}"), json!({ "paneId": p })),
                    (None, Some(c)) => (format!("chat:{c}"), json!({ "chatId": c })),
                    _ => continue,
                };
                let total = self.otlp.add(&key, &id, a.tokens, a.cost_usd, metered, now_ms);
                // An API-key login: today's total on the plan gauge (`metered` on the usage record).
                if metered {
                    self.usage.note_metered(&id, a.tokens, a.cost_usd, now_ms);
                }
                if let Some(p) = &pane {
                    if let Some((run, step, i)) = self.workflow_usage(p, a.tokens, a.cost_usd, metered) {
                        data["runId"] = json!(run);
                        data["stepId"] = json!(step);
                        data["index"] = json!(i);
                    }
                }
                data["plugin"] = json!(id);
                data["tokens"] = json!(total.tokens);
                data["costUsd"] = json!(round_cents(total.cost_usd));
                data["addedTokens"] = json!(a.tokens);
                data["addedCostUsd"] = json!(round_cents(a.cost_usd));
                data["metered"] = json!(metered);
                self.emit(Event::new("usage_metered", data));
            }
        }
    }

    /// Tokens and cost per pane and chat, for `usage.list`.
    pub(crate) fn otlp_list(&self) -> Vec<Value> {
        self.otlp
            .by
            .iter()
            .map(|(k, s)| {
                let (kind, id) = k.split_once(':').unwrap_or(("pane", k));
                let mut v = json!({
                    "plugin": s.plugin, "tokens": s.tokens, "costUsd": round_cents(s.cost_usd),
                    "metered": s.metered, "estimate": true,
                });
                v[if kind == "chat" { "chatId" } else { "paneId" }] = json!(id);
                v
            })
            .collect()
    }
}

/// Dollars to a hundredth of a cent: what is shown, never more exact than the estimate.
pub fn round_cents(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}
