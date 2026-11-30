//! The restart-time lazy resume (docs/design/agent-usage.md, "Resume and
//! limits", D-U7): when the runner is about to resume agent sessions after a
//! holder loss (pod restart), an agent whose plan's session window is at
//! 80 % or more, or whose plan has any window at its limit, is not resumed at
//! once. Its pane comes back empty and the agent resumes when the pane is
//! first opened or typed into, or when "Resume all now" is chosen on the
//! machine-level item. Below that its sessions resume as before.
//!
//! The waiting set is kept in `<state>/usage-lazy.json` (mode 0600), so a
//! runner restart while agents wait keeps them waiting (the readings may have
//! changed or gone since) instead of resuming them all. A waiting agent also
//! resumes by itself a moment ([`RESUME_AFTER_S`]) after the window that held
//! it resets; one whose window reset while the runner was away resumes once
//! as an ordinary restore. Each agent is started at most once: it leaves the
//! set (and the file) before it is started, and an agent already started has a
//! process in the holder, which a restart reattaches instead of restoring.

use super::alerts::{window_label, RESUME_AFTER_S};
use crate::daemon::Daemon;
use crate::log;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use tmuxedo_protocol::needs::{NeedsResponse, NeedsYou};
use tmuxedo_protocol::usage::{UsageRecord, UsageWindow};

/// The session window at this much or more: resume lazily (D-U7), unless
/// the person set another threshold (`settings.usage.lazyPct`, 50..=100).
pub const LAZY_RESUME_PCT: f64 = tmuxedo_protocol::usage::USAGE_LAZY_PCT_DEFAULT as f64;

/// The waiting set, kept across a runner restart.
pub const STATE_FILE: &str = "usage-lazy.json";
/// At most this many waiting panes are read back.
const SAVED_MAX: usize = 512;

/// Why a plugin's agents wait: the window and how full it was.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Why {
    pub window: String,
    #[serde(rename = "windowMins", default, skip_serializing_if = "Option::is_none")]
    pub window_mins: Option<u32>,
    #[serde(rename = "usedPct")]
    pub used_pct: f64,
    #[serde(rename = "resetsAt", default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

/// True once the window that holds an agent has reset (and a moment more):
/// it resumes by itself then. A window with no reset time waits to be opened.
pub fn due(why: &Why, now_s: u64) -> bool {
    why.resets_at.is_some_and(|t| now_s >= t.saturating_add(RESUME_AFTER_S))
}

/// Whether the machine-level items need sending again after a tick. A pane
/// leaving the waiting set (`left`) always counts: the item may have gone out
/// with the welcome's needs sync before any tick recorded it in `shown`, so a
/// window that resets before the first tick (during the holder catch-up on a
/// loaded machine) would otherwise leave "resumes when you open it" up.
fn items_changed(shown: &[(String, usize)], now: &[(String, usize)], left: bool) -> bool {
    left || shown != now
}

/// One waiting pane as kept on disk (the resume command is worked out again).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    pub plugin: String,
    pub kind: String,
    pub session: String,
    pub why: Why,
}

/// The waiting set an earlier run left; a missing or unreadable file is empty.
pub fn load(state_dir: &Path) -> BTreeMap<String, Saved> {
    let mut m: BTreeMap<String, Saved> = std::fs::read(state_dir.join(STATE_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    while m.len() > SAVED_MAX {
        m.pop_last();
    }
    m
}

fn save(state_dir: &Path, waiting: &BTreeMap<String, Waiting>) {
    let m: BTreeMap<&String, Saved> = waiting
        .iter()
        .map(|(p, w)| {
            let s = Saved {
                plugin: w.plugin.clone(),
                kind: w.kind.clone(),
                session: w.session.clone(),
                why: w.why.clone(),
            };
            (p, s)
        })
        .collect();
    let path = state_dir.join(STATE_FILE);
    if m.is_empty() {
        let _ = std::fs::remove_file(path);
    } else if let Ok(b) = serde_json::to_vec(&m) {
        if let Err(e) = crate::config::write_private(&path, &b) {
            log!("usage: could not keep the waiting agents: {e}");
        }
    }
}

/// One pane whose agent waits to be resumed.
#[derive(Debug, Clone)]
pub struct Waiting {
    pub plugin: String,
    pub kind: String,
    pub session: String,
    pub argv: Vec<String>,
    pub why: Why,
}

fn minutes(w: &UsageWindow) -> Option<u32> {
    w.window_mins.or(match w.id.as_str() {
        "5h" => Some(300),
        "7d" => Some(10_080),
        _ => None,
    })
}

/// The window that makes a restart resume lazily, if any: a window at its
/// limit, else the session window (the shortest one) at `pct` or more
/// ([`LAZY_RESUME_PCT`] unless set). Windows whose reset has passed do not count.
pub fn lazy_window(r: &UsageRecord, now_s: u64, pct: f64) -> Option<Why> {
    let live: Vec<&UsageWindow> = r
        .windows
        .iter()
        .filter(|w| w.resets_at.is_none_or(|t| t > now_s))
        .collect();
    let reached = live.iter().find(|w| w.used_pct >= 100.0);
    let session = live.iter().min_by_key(|w| minutes(w).unwrap_or(u32::MAX));
    let w = reached.or(session.filter(|w| w.used_pct >= pct))?;
    Some(Why {
        window: w.id.clone(),
        window_mins: w.window_mins,
        used_pct: w.used_pct,
        resets_at: w.resets_at,
    })
}

fn limit_words(why: &Why) -> String {
    let label = window_label(&why.window, why.window_mins);
    if why.used_pct >= 100.0 {
        format!("{label} limit reached")
    } else {
        format!("{label} limit at {:.0}%", why.used_pct.floor())
    }
}

/// The sentence sent with `resume_waiting`: "Claude Code 5-hour limit at 86%: resumes when you open it".
pub fn reason(name: &str, why: &Why) -> String {
    format!("{name} {}: resumes when you open it", limit_words(why))
}

/// The needs-you item id for a plugin's waiting agents.
pub fn item_id(plugin: &str) -> String {
    format!("usage-lazy-{plugin}")
}

/// The machine-level item: how many agents wait, why, and "Resume all now".
pub fn item(plugin: &str, name: &str, n: usize, why: &Why, created_at: &str) -> NeedsYou {
    let title = if n == 1 {
        format!("1 {name} agent resumes when you open it ({})", limit_words(why))
    } else {
        format!("{n} {name} agents resume when you open them ({})", limit_words(why))
    };
    let level = if why.used_pct >= 100.0 { 100 } else { 80 };
    let mut usage = json!({ "window": why.window, "level": level, "usedPct": why.used_pct, "lazy": n });
    if let Some(t) = why.resets_at {
        usage["resetsAt"] = json!(t);
    }
    NeedsYou {
        id: item_id(plugin),
        pane_id: String::new(),
        chat_id: None,
        plugin: plugin.to_string(),
        kind: "limit".into(),
        title: crate::needs::cut(&title, tmuxedo_protocol::needs::MAX_TITLE),
        detail: Some(json!({ "usage": usage })),
        context: None,
        risk: "normal".into(),
        risk_class: None,
        why: None,
        responses: vec![
            NeedsResponse::new("resume_now", "approve", "Resume all now", "control"),
            NeedsResponse::new("dismiss", "dismiss", "OK", "none"),
        ],
        answer_via: "none".into(),
        fingerprint: None,
        source: "core".into(),
        created_at: created_at.to_string(),
        expires_at: None,
    }
}

impl Daemon {
    fn usage_plugin_name(&self, id: &str) -> String {
        self.plugins
            .get(id)
            .map_or_else(|| id.to_string(), |p| p.manifest().name.clone())
    }

    /// Restore of pane `id` with an agent session to resume: true when it
    /// waits instead (the pane is registered, nothing is started).
    pub(crate) fn usage_lazy_hold(&mut self, id: &str, kind: &str, session: &str, argv: &[String]) -> bool {
        let Some(plugin) = self.plugins.by_label(kind).map(|p| p.id().to_string()) else {
            return false;
        };
        // Waiting before the restart: still waiting, unless its window reset meanwhile.
        let saved = self
            .usage_lazy_saved
            .remove(id)
            .filter(|s| s.plugin == plugin && s.kind == kind && s.session == session);
        if !self.plugins.usage_enabled(&plugin) {
            return false;
        }
        let now_s = crate::util::now_ms() / 1000;
        let Some(why) = saved.map(|s| s.why).filter(|w| !due(w, now_s)).or_else(|| {
            self.usage.records().iter().find(|r| r.plugin == plugin).and_then(|r| {
                lazy_window(
                    r,
                    now_s,
                    crate::plugin_wire::lazy_pct(&self.wire.usage_lazy_pct, &plugin),
                )
            })
        }) else {
            return false;
        };
        let name = self.usage_plugin_name(&plugin);
        let reason = reason(&name, &why);
        let cwd = self.state.pane(id).map(|p| p.pane.cwd.clone()).unwrap_or_default();
        log!("{id}: {kind} session {session} waits to be opened ({reason})");
        self.queue_event(
            id,
            "resume_waiting",
            json!({ "kind": kind, "sessionId": session, "cwd": cwd, "window": why.window,
                    "usedPct": why.used_pct, "reason": reason }),
        );
        self.register(id);
        if self.opts.pane_history {
            self.load_history(id);
        }
        self.usage_lazy.insert(
            id.to_string(),
            Waiting {
                plugin,
                kind: kind.to_string(),
                session: session.to_string(),
                argv: argv.to_vec(),
                why,
            },
        );
        self.usage_lazy_save();
        true
    }

    fn usage_lazy_save(&self) {
        save(&self.opts.state_dir, &self.usage_lazy);
    }

    /// Panes restored: what an earlier run left and nobody claimed is dropped,
    /// and the file says what waits now.
    pub(crate) fn usage_lazy_restored(&mut self) {
        self.usage_lazy_saved.clear();
        self.usage_lazy_save();
    }

    /// The pane was opened or typed into: resume its agent if it waits.
    pub(crate) fn usage_lazy_wake(&mut self, id: &str) {
        self.usage_lazy_start(id, false);
    }

    fn usage_lazy_start(&mut self, id: &str, at_reset: bool) {
        let Some(w) = self.usage_lazy.remove(id) else { return };
        // Out of the kept set before anything starts: a restart never starts it twice.
        self.usage_lazy_save();
        let Some(rec) = self.state.pane(id) else { return };
        let cwd = rec.pane.cwd.clone();
        let hid = rec.holder_id();
        if self.panes.get(id).is_none_or(|rt| rt.hid != hid) {
            return;
        }
        let how = if at_reset { "its limit reset" } else { "opened" };
        log!("{id}: resuming {} session {} in {cwd} ({how})", w.kind, w.session);
        let mut data = json!({ "kind": w.kind, "sessionId": w.session, "cwd": cwd, "lazy": true });
        if at_reset {
            data["atReset"] = json!(true);
        }
        self.queue_event(id, "resumed", data);
        self.start_spawn(id, &hid, w.argv);
        self.usage_lazy_flush = true;
    }

    /// Keep the waiting set to panes that still exist, and resume the ones
    /// whose window has reset. Returns whether the items change, and the
    /// panes just resumed at the reset (nothing else resumes them this tick).
    pub(crate) fn usage_lazy_tick(&mut self) -> (bool, Vec<String>) {
        let gone: Vec<String> = self
            .usage_lazy
            .keys()
            .filter(|p| self.state.pane(p).is_none())
            .cloned()
            .collect();
        let dropped = !gone.is_empty();
        if dropped {
            for p in gone {
                self.usage_lazy.remove(&p);
            }
            self.usage_lazy_save();
        }
        let now_s = crate::util::now_ms() / 1000;
        let reset: Vec<String> = self
            .usage_lazy
            .iter()
            .filter(|(_, w)| due(&w.why, now_s))
            .map(|(p, _)| p.clone())
            .collect();
        for p in &reset {
            self.usage_lazy_start(p, true);
        }
        let counts = self.usage_lazy_counts();
        let changed = items_changed(&self.usage_lazy_shown, &counts, dropped || !reset.is_empty());
        self.usage_lazy_shown = counts;
        (changed, reset)
    }

    fn usage_lazy_counts(&self) -> Vec<(String, usize)> {
        let mut m: std::collections::BTreeMap<String, usize> = Default::default();
        for w in self.usage_lazy.values() {
            *m.entry(w.plugin.clone()).or_default() += 1;
        }
        m.into_iter().collect()
    }

    /// The machine-level items, one per plugin with agents waiting.
    pub(crate) fn usage_lazy_items(&self, existing: &[NeedsYou]) -> Vec<NeedsYou> {
        self.usage_lazy_counts()
            .into_iter()
            .filter_map(|(plugin, n)| {
                let why = self.usage_lazy.values().find(|w| w.plugin == plugin)?.why.clone();
                let id = item_id(&plugin);
                let created = existing
                    .iter()
                    .find(|i| i.id == id)
                    .map_or_else(crate::util::iso_now, |i| i.created_at.clone());
                let it = item(&plugin, &self.usage_plugin_name(&plugin), n, &why, &created);
                it.is_valid().then_some(it)
            })
            .collect()
    }

    /// "Resume all now" (or OK) on a lazy item: Some(outcome).
    pub(crate) fn usage_lazy_respond(&mut self, item: &NeedsYou, response: &str) -> Option<&'static str> {
        let plugin = item.id.strip_prefix("usage-lazy-")?;
        if item.kind != "limit" {
            return None;
        }
        let panes: Vec<String> = self
            .usage_lazy
            .iter()
            .filter(|(_, w)| w.plugin == plugin)
            .map(|(p, _)| p.clone())
            .collect();
        if panes.is_empty() {
            return Some("stale");
        }
        if response == "resume_now" {
            for p in panes {
                self.usage_lazy_wake(&p);
            }
        }
        Some("accepted")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(windows: &[(&str, f64, Option<u32>)]) -> UsageRecord {
        UsageRecord {
            plugin: "claude".into(),
            account_key: format!("m:{}", "a".repeat(32)),
            mode: "plan".into(),
            plan: None,
            windows: windows
                .iter()
                .map(|(id, pct, mins)| UsageWindow {
                    id: (*id).into(),
                    used_pct: *pct,
                    resets_at: Some(2_000),
                    window_mins: *mins,
                })
                .collect(),
            context: None,
            reached: None,
            metered: None,
            source: "statusline".into(),
            observed_at: 0,
        }
    }

    #[test]
    fn a_reset_before_the_first_tick_still_clears_the_item() {
        // The welcome sent the item; no tick has run, so nothing is "shown" yet.
        let shown: Vec<(String, usize)> = vec![];
        // The first tick resumes the only waiting agent at its reset.
        assert!(items_changed(&shown, &[], true));
        assert!(!items_changed(&shown, &[], false));
        let one = vec![("claude".to_string(), 1)];
        assert!(items_changed(&shown, &one, false));
        assert!(!items_changed(&one, &one, false));
    }

    #[test]
    fn the_threshold_is_the_persons_setting() {
        let r = rec(&[("5h", 86.0, Some(300)), ("7d", 10.0, Some(10_080))]);
        assert!(lazy_window(&r, 1_000, LAZY_RESUME_PCT).is_some());
        assert_eq!(lazy_window(&r, 1_000, 90.0), None, "86% is under a 90% setting");
        assert!(lazy_window(&r, 1_000, 50.0).is_some());
        // 100: only a window at its limit holds an agent back.
        assert_eq!(lazy_window(&rec(&[("5h", 99.0, Some(300))]), 1_000, 100.0), None);
        assert!(lazy_window(&rec(&[("5h", 100.0, Some(300))]), 1_000, 100.0).is_some());
    }

    #[test]
    fn the_session_window_at_80_or_any_window_at_its_limit_waits() {
        assert_eq!(
            lazy_window(&rec(&[("5h", 79.9, Some(300))]), 1_000, LAZY_RESUME_PCT),
            None
        );
        let w = lazy_window(
            &rec(&[("5h", 80.0, Some(300)), ("7d", 10.0, Some(10_080))]),
            1_000,
            LAZY_RESUME_PCT,
        )
        .unwrap();
        assert_eq!((w.window.as_str(), w.used_pct), ("5h", 80.0));
        // The weekly window high but the session window low: resume as before.
        assert_eq!(
            lazy_window(&rec(&[("5h", 20.0, None), ("7d", 90.0, None)]), 1_000, LAZY_RESUME_PCT),
            None
        );
        // Any window used up waits.
        let w = lazy_window(&rec(&[("5h", 20.0, None), ("7d", 100.0, None)]), 1_000, LAZY_RESUME_PCT).unwrap();
        assert_eq!(w.window, "7d");
        // A window whose reset passed does not count.
        assert_eq!(
            lazy_window(&rec(&[("5h", 95.0, Some(300))]), 3_000, LAZY_RESUME_PCT),
            None
        );
    }

    #[test]
    fn words() {
        let why = lazy_window(&rec(&[("5h", 86.4, Some(300))]), 1_000, LAZY_RESUME_PCT).unwrap();
        assert_eq!(
            reason("Claude Code", &why),
            "Claude Code 5-hour limit at 86%: resumes when you open it"
        );
        let it = item("claude", "Claude Code", 2, &why, "2026-10-19T00:00:00Z");
        assert!(it.is_valid());
        assert_eq!(
            it.title,
            "2 Claude Code agents resume when you open them (5-hour limit at 86%)"
        );
        let full = lazy_window(&rec(&[("7d", 100.0, None)]), 1_000, LAZY_RESUME_PCT).unwrap();
        assert_eq!(
            item("claude", "Claude Code", 1, &full, "").title,
            "1 Claude Code agent resumes when you open it (weekly limit reached)"
        );
    }

    #[test]
    fn a_waiting_agent_is_due_a_moment_after_its_window_resets() {
        let why = lazy_window(&rec(&[("5h", 90.0, Some(300))]), 1_000, LAZY_RESUME_PCT).unwrap();
        assert!(!due(&why, 2_000));
        assert!(!due(&why, 2_000 + RESUME_AFTER_S - 1));
        assert!(due(&why, 2_000 + RESUME_AFTER_S));
        let no_reset = Why { resets_at: None, ..why };
        assert!(!due(&no_reset, u64::MAX));
    }

    #[test]
    fn the_waiting_set_is_kept_and_read_back() {
        let d = tempfile::tempdir().unwrap();
        assert!(load(d.path()).is_empty());
        let why = lazy_window(&rec(&[("5h", 86.0, Some(300))]), 1_000, LAZY_RESUME_PCT).unwrap();
        let mut m = BTreeMap::new();
        m.insert(
            "w3:p1".to_string(),
            Waiting {
                plugin: "claude".into(),
                kind: "claude".into(),
                session: "S2".into(),
                argv: vec!["claude".into(), "--resume".into(), "S2".into()],
                why: why.clone(),
            },
        );
        save(d.path(), &m);
        let back = load(d.path());
        assert_eq!(back.len(), 1);
        assert_eq!(back["w3:p1"].session, "S2");
        assert_eq!(back["w3:p1"].why, why);
        // The resume command is not kept.
        let raw = std::fs::read_to_string(d.path().join(STATE_FILE)).unwrap();
        assert!(!raw.contains("--resume"), "{raw}");
        save(d.path(), &BTreeMap::new());
        assert!(!d.path().join(STATE_FILE).exists());
        std::fs::write(d.path().join(STATE_FILE), b"not json").unwrap();
        assert!(load(d.path()).is_empty());
    }
}
