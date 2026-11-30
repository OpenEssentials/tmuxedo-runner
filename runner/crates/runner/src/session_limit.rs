//! The machine's session limit (docs/protocol.md "Session limit").
//!
//! A machine may cap how many AGENT sessions run on it at once. What counts:
//! a live pane with an agent in it (started with `agent.start`, a team's
//! step, an opened background session, or typed by hand), and a chat whose
//! agent is running. A plain shell pane never counts; a pane that exited, a
//! chat that was parked (idle-closed) or closed frees its slot. A headless
//! agent task is a pane or a chat, so it counts as one.
//!
//! Two caps, the lower wins:
//! - the **server** cap: the machine's settings on the web or the app, sent
//!   in `config.maxSessions` and kept in config.json (`launch.max_sessions`);
//! - the **local** cap: runner.toml `max_sessions`, set at the machine with
//!   `tmuxedo config set max-sessions <n|unlimited>` (the local socket's
//!   `runner.set_max_sessions`, refused over the gateway). Web cannot raise it.
//!
//! The runner is the authority: every start path calls [`Daemon::session_gate`]
//! before it starts anything. The Daemon is one actor, so two starts never
//! interleave, but an agent is only seen in its pane a moment after its line
//! is typed (the process appears later): the gate therefore RESERVES a slot
//! for the new session, counted until the session itself is counted or
//! [`RESERVE_FOR`] passes. Two starts at limit-1 cannot both pass.
//!
//! The count and both caps go to the gateway as a `sessions` frame after
//! `welcome` and whenever they change, so web and the app can show "2 of 4
//! running" and refuse before anything is sent.

use crate::api::{err, ApiErr};
use crate::daemon::Daemon;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use tmuxedo_protocol::frames::{RunnerFrame, MACHINE_SESSION_LIMIT, SESSION_LIMIT_MAX, SESSION_LIMIT_MIN};

/// How long a start's reservation counts while its session is not seen yet.
pub const RESERVE_FOR: Duration = Duration::from_secs(30);

/// The local socket's methods (crate::daemon::on_local; `runner.sessions` also over the gateway).
pub const METHOD_SESSIONS: &str = "runner.sessions";
pub const METHOD_SET: &str = "runner.set_max_sessions";

/// What the `sessions` frame says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub running: u32,
    pub limit: Option<u32>,
    pub local_limit: Option<u32>,
    pub server_limit: Option<u32>,
}

impl Report {
    pub fn frame(&self) -> RunnerFrame {
        RunnerFrame::Sessions {
            running: self.running,
            limit: self.limit,
            local_limit: self.local_limit,
            server_limit: self.server_limit,
        }
    }
    pub fn json(&self) -> Value {
        json!({
            "type": "sessions", "running": self.running, "limit": self.limit,
            "localLimit": self.local_limit, "serverLimit": self.server_limit,
        })
    }
    /// The machine's own cap is the one that binds (the way out is at the machine).
    pub fn local_binds(&self) -> bool {
        match (self.local_limit, self.server_limit) {
            (Some(l), Some(s)) => l < s,
            (Some(_), None) => true,
            _ => false,
        }
    }
}

/// The lower of two caps (None = unlimited).
pub fn effective(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

/// A limit from the wire or the CLI: 1–64, or null / "unlimited" = None.
/// `Err` for anything else.
pub fn parse_limit(v: &Value) -> Result<Option<u32>, String> {
    match v {
        Value::Null => Ok(None),
        Value::String(s) => parse_limit_text(s),
        Value::Number(n) => n
            .as_u64()
            .filter(|n| (u64::from(SESSION_LIMIT_MIN)..=u64::from(SESSION_LIMIT_MAX)).contains(n))
            .map(|n| Some(n as u32))
            .ok_or_else(range_message),
        _ => Err(range_message()),
    }
}

/// `unlimited` / `none` / `off`, or a number 1–64.
pub fn parse_limit_text(s: &str) -> Result<Option<u32>, String> {
    let t = s.trim();
    if matches!(t.to_ascii_lowercase().as_str(), "unlimited" | "none" | "off") {
        return Ok(None);
    }
    t.parse::<u32>()
        .ok()
        .filter(|n| (SESSION_LIMIT_MIN..=SESSION_LIMIT_MAX).contains(n))
        .map(Some)
        .ok_or_else(range_message)
}

fn range_message() -> String {
    format!("max sessions is a number {SESSION_LIMIT_MIN} to {SESSION_LIMIT_MAX}, or unlimited")
}

/// The refusal's words (packages/protocol/src/sessions.ts `sessionLimitMessage`).
pub fn limit_message(name: &str, limit: u32, local: bool) -> String {
    let n = format!("{limit} session{}", if limit == 1 { "" } else { "s" });
    let raise = if local {
        "raise the limit on the machine (tmuxedo config set max-sessions)"
    } else {
        "raise the limit in the machine's settings"
    };
    let name = if name.is_empty() { "This machine" } else { name };
    format!("{name} is at its limit of {n}. Close one, or {raise}.")
}

/// The counter: the two caps and the starts in flight.
#[derive(Debug, Default)]
pub struct Limits {
    pub local: Option<u32>,
    pub server: Option<u32>,
    /// `(session key, since)`: started, not counted yet.
    reserved: Vec<(String, Instant)>,
    /// The last report sent to the gateway (None: send the next one).
    pub sent: Option<Report>,
}

impl Limits {
    pub fn new(local: Option<u32>, server: Option<u32>) -> Self {
        Self {
            local,
            server,
            ..Default::default()
        }
    }

    pub fn limit(&self) -> Option<u32> {
        effective(self.local, self.server)
    }

    /// Forget reservations that are counted now or too old.
    fn prune(&mut self, counted: &BTreeSet<String>, now: Instant) {
        self.reserved
            .retain(|(k, at)| !counted.contains(k) && now.duration_since(*at) < RESERVE_FOR);
    }

    /// The count now: the sessions seen plus the reservations not yet seen.
    pub fn report(&mut self, counted: &BTreeSet<String>, now: Instant) -> Report {
        self.prune(counted, now);
        Report {
            running: (counted.len() + self.reserved.len()) as u32,
            limit: self.limit(),
            local_limit: self.local,
            server_limit: self.server,
        }
    }

    /// Room for one more session under `key`? Reserves it when there is.
    /// A key already counted (or already reserved) is not a new session: it passes.
    pub fn try_reserve(
        &mut self,
        key: &str,
        counted: &BTreeSet<String>,
        now: Instant,
        name: &str,
    ) -> Result<(), ApiErr> {
        let r = self.report(counted, now);
        if counted.contains(key) || self.reserved.iter().any(|(k, _)| k == key) {
            return Ok(());
        }
        if let Some(limit) = r.limit {
            if r.running >= limit {
                return Err(err(MACHINE_SESSION_LIMIT, limit_message(name, limit, r.local_binds())));
            }
        }
        self.reserved.push((key.to_string(), now));
        Ok(())
    }

    /// Is there room for one more (no reservation)? For a start that reserves later, deeper in.
    pub fn check(&mut self, counted: &BTreeSet<String>, now: Instant, name: &str) -> Result<(), ApiErr> {
        let r = self.report(counted, now);
        match r.limit {
            Some(limit) if r.running >= limit => {
                Err(err(MACHINE_SESSION_LIMIT, limit_message(name, limit, r.local_binds())))
            }
            _ => Ok(()),
        }
    }

    /// A reservation made before its session had an id moves to that id.
    pub fn rekey(&mut self, from: &str, to: &str) {
        for (k, _) in self.reserved.iter_mut().filter(|(k, _)| k == from) {
            *k = to.to_string();
        }
    }

    /// Drop reservations `keep` says no (e.g. a pane that is gone: its start is over).
    pub fn retain_reserved(&mut self, keep: impl Fn(&str) -> bool) {
        self.reserved.retain(|(k, _)| keep(k));
    }

    /// A start that failed gives its reservation back.
    pub fn release(&mut self, key: &str) {
        self.reserved.retain(|(k, _)| k != key);
    }

    /// The report when it differs from the last one sent (and remembers it as sent).
    pub fn changed(&mut self, counted: &BTreeSet<String>, now: Instant) -> Option<Report> {
        let r = self.report(counted, now);
        if self.sent == Some(r) {
            return None;
        }
        self.sent = Some(r);
        Some(r)
    }
}

/// A pane's session key.
pub fn pane_key(id: &str) -> String {
    format!("pane:{id}")
}

/// A chat's session key.
pub fn chat_key(id: &str) -> String {
    format!("chat:{id}")
}

impl Daemon {
    /// Every agent session running now, by key. A reservation for a pane that has
    /// gone (closed, or its shell exited) is dropped here: that start is over.
    pub(crate) fn session_keys(&mut self) -> BTreeSet<String> {
        let panes = &self.panes;
        self.session_limits.retain_reserved(|k| match k.strip_prefix("pane:") {
            Some(id) => panes.get(id).is_some_and(|rt| rt.alive),
            None => true,
        });
        let mut out: BTreeSet<String> = self
            .panes
            .iter()
            .filter(|(_, rt)| rt.alive && rt.track.kind().is_some())
            .map(|(id, _)| pane_key(id))
            .collect();
        // A chat handed to a terminal is that pane's session ("terminal"); a closed one is over.
        out.extend(
            self.chats
                .sessions
                .values()
                .filter(|s| s.alive && !matches!(s.meta.status.as_str(), "closed" | "terminal"))
                .map(|s| chat_key(&s.meta.id)),
        );
        out
    }

    /// The name a refusal uses: runner.toml `name`, else the host name.
    pub(crate) fn session_machine_name(&self) -> String {
        self.opts
            .machine_name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| self.info.hostname.clone())
    }

    /// Before a start: room for the session `key`, reserved; else `machine_session_limit`.
    pub(crate) fn session_gate(&mut self, key: &str) -> Result<(), ApiErr> {
        let counted = self.session_keys();
        let name = self.session_machine_name();
        let r = self.session_limits.try_reserve(key, &counted, Instant::now(), &name);
        if let Err(e) = &r {
            crate::log!("session limit: refused a start ({})", e.message);
        }
        r
    }

    /// Room for one more, nothing reserved (a start that reserves deeper in, e.g. `task.start`).
    pub(crate) fn session_check(&mut self) -> Result<(), ApiErr> {
        let counted = self.session_keys();
        let name = self.session_machine_name();
        self.session_limits.check(&counted, Instant::now(), &name)
    }

    pub(crate) fn session_release(&mut self, key: &str) {
        self.session_limits.release(key);
    }

    pub(crate) fn session_report(&mut self) -> Report {
        let counted = self.session_keys();
        self.session_limits.report(&counted, Instant::now())
    }

    /// Send the `sessions` frame when the count or a cap changed (and the gateway welcomed us).
    pub(crate) async fn sessions_sync(&mut self) {
        if !self.gateway_ready() {
            return;
        }
        let counted = self.session_keys();
        if let Some(r) = self.session_limits.changed(&counted, Instant::now()) {
            self.send_frame(r.frame()).await;
        }
    }

    /// A new gateway connection: the next report goes out whatever it says.
    pub(crate) fn sessions_resend(&mut self) {
        self.session_limits.sent = None;
    }

    /// `config.maxSessions` (web's cap): kept in config.json, effective at once.
    pub(crate) async fn set_server_max_sessions(&mut self, v: &Value) {
        let want = match parse_limit(v) {
            Ok(w) => w,
            Err(e) => {
                crate::log!("config: maxSessions ignored: {e}");
                return;
            }
        };
        if self.session_limits.server == want && self.launch.max_sessions == want {
            return;
        }
        self.session_limits.server = want;
        self.launch.max_sessions = want;
        if let Ok(b) = serde_json::to_vec_pretty(&self.launch) {
            let _ = crate::config::write_private(&self.opts.state_dir.join("config.json"), &b);
        }
        crate::log!(
            "config: session limit from web {}",
            want.map_or("unlimited".to_string(), |n| n.to_string())
        );
        self.sessions_sync().await;
    }

    /// `runner.set_max_sessions {max_sessions}` (local socket only): the machine's own cap,
    /// written to runner.toml (its other settings, the token among them, kept).
    pub(crate) async fn set_local_max_sessions(&mut self, p: &Value) -> Result<Value, ApiErr> {
        let want = parse_limit(p.get("max_sessions").unwrap_or(&Value::Null)).map_err(|e| err("invalid_params", e))?;
        let mut persisted = false;
        if let Some(path) = self.opts.config_path.clone() {
            let mut cfg = crate::config::RunnerConfig::load(&path).map_err(|e| err("internal", e))?;
            cfg.max_sessions = want;
            cfg.save(&path).map_err(|e| err("internal", e))?;
            persisted = true;
        }
        self.session_limits.local = want;
        crate::log!(
            "session limit on this machine: {}",
            want.map_or("none".to_string(), |n| n.to_string())
        );
        self.sessions_sync().await;
        let mut v = self.session_report().json();
        v["persisted"] = json!(persisted);
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(k: &[&str]) -> BTreeSet<String> {
        k.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn lower_of_the_two() {
        assert_eq!(effective(None, None), None);
        assert_eq!(effective(Some(4), None), Some(4));
        assert_eq!(effective(None, Some(3)), Some(3));
        assert_eq!(effective(Some(4), Some(3)), Some(3));
        let l = Limits::new(Some(3), Some(4));
        assert_eq!(l.limit(), Some(3));
    }

    #[test]
    fn counts_sessions_and_refuses_at_the_limit() {
        let mut l = Limits::new(None, Some(2));
        let now = Instant::now();
        let running = keys(&["pane:w1:p1", "chat:c1"]);
        let r = l.report(&running, now);
        assert_eq!((r.running, r.limit), (2, Some(2)));
        let e = l.try_reserve("pane:w1:p2", &running, now, "studio").unwrap_err();
        assert_eq!(e.code, "machine_session_limit");
        assert_eq!(
            e.message,
            "studio is at its limit of 2 sessions. Close one, or raise the limit in the machine's settings."
        );
        // One ended: its slot is free.
        let fewer = keys(&["chat:c1"]);
        l.try_reserve("pane:w1:p2", &fewer, now, "studio").unwrap();
        // An already counted session (a second start in the same pane) is not a new one.
        let mut m = Limits::new(None, Some(1));
        m.try_reserve("pane:w1:p1", &keys(&["pane:w1:p1"]), now, "s").unwrap();
    }

    #[test]
    fn unlimited_never_refuses() {
        let mut l = Limits::new(None, None);
        let now = Instant::now();
        let many: BTreeSet<String> = (0..100).map(|i| format!("pane:w1:p{i}")).collect();
        l.try_reserve("pane:new", &many, now, "s").unwrap();
        assert_eq!(l.report(&many, now).running, 101);
    }

    #[test]
    fn two_starts_at_limit_minus_one_cannot_both_pass() {
        let mut l = Limits::new(None, Some(3));
        let now = Instant::now();
        let running = keys(&["pane:w1:p1", "pane:w1:p2"]);
        // Neither new session is visible yet (its agent has not started in the pane).
        l.try_reserve("pane:w1:p3", &running, now, "s").unwrap();
        let e = l.try_reserve("chat:c9", &running, now, "s").unwrap_err();
        assert_eq!(e.code, "machine_session_limit");
        assert_eq!(l.report(&running, now).running, 3);
    }

    #[test]
    fn reservations_end_when_counted_released_or_expired() {
        let mut l = Limits::new(None, Some(2));
        let t0 = Instant::now();
        let none = BTreeSet::new();
        l.try_reserve("pane:a", &none, t0, "s").unwrap();
        l.try_reserve("pane:b", &none, t0, "s").unwrap();
        assert!(l.try_reserve("pane:c", &none, t0, "s").is_err());
        // a's agent is seen: counted once, not twice.
        let a = keys(&["pane:a"]);
        assert_eq!(l.report(&a, t0).running, 2);
        // b's start failed.
        l.release("pane:b");
        assert_eq!(l.report(&a, t0).running, 1);
        // A reservation whose session never showed up lapses.
        l.try_reserve("pane:d", &a, t0, "s").unwrap();
        assert_eq!(l.report(&a, t0 + RESERVE_FOR + Duration::from_secs(1)).running, 1);
        // Its pane went away: dropped at once.
        l.try_reserve("pane:e", &a, t0, "s").unwrap();
        l.retain_reserved(|k| k != "pane:e");
        assert_eq!(l.report(&a, t0).running, 1);
        // A background session's slot moves to the pane it opened in.
        l.try_reserve("background:claude:x", &a, t0, "s").unwrap();
        l.rekey("background:claude:x", "pane:f");
        assert_eq!(l.report(&keys(&["pane:a", "pane:f"]), t0).running, 2);
    }

    #[test]
    fn local_cap_says_where_to_raise_it() {
        let mut l = Limits::new(Some(1), Some(4));
        let now = Instant::now();
        let e = l.try_reserve("pane:x", &keys(&["chat:c"]), now, "studio").unwrap_err();
        assert_eq!(
            e.message,
            "studio is at its limit of 1 session. Close one, or raise the limit on the machine (tmuxedo config set max-sessions)."
        );
        // Equal caps: the website's words.
        let mut l = Limits::new(Some(1), Some(1));
        let e = l.try_reserve("pane:x", &keys(&["chat:c"]), now, "").unwrap_err();
        assert!(
            e.message.starts_with("This machine is at its limit of 1 session."),
            "{}",
            e.message
        );
        assert!(e.message.ends_with("in the machine's settings."));
        assert!(l.check(&keys(&["chat:c"]), now, "s").is_err());
        assert!(l.check(&BTreeSet::new(), now, "s").is_ok());
    }

    #[test]
    fn reports_only_on_change() {
        let mut l = Limits::new(None, None);
        let now = Instant::now();
        let a = keys(&["pane:a"]);
        assert_eq!(l.changed(&a, now).map(|r| r.running), Some(1));
        assert_eq!(l.changed(&a, now), None);
        l.server = Some(4);
        let r = l.changed(&a, now).unwrap();
        assert_eq!((r.limit, r.server_limit, r.local_limit), (Some(4), Some(4), None));
        assert_eq!(
            r.json(),
            json!({"type": "sessions", "running": 1, "limit": 4, "localLimit": null, "serverLimit": 4})
        );
        let f: Value = serde_json::from_str(&r.frame().to_json()).unwrap();
        assert_eq!(
            f,
            json!({"t": "sessions", "running": 1, "limit": 4, "localLimit": null, "serverLimit": 4})
        );
    }

    #[test]
    fn parses_limits() {
        assert_eq!(parse_limit(&Value::Null), Ok(None));
        assert_eq!(parse_limit(&json!("unlimited")), Ok(None));
        assert_eq!(parse_limit(&json!(1)), Ok(Some(1)));
        assert_eq!(parse_limit(&json!(64)), Ok(Some(64)));
        for bad in [json!(0), json!(65), json!(2.5), json!(-1), json!(true), json!("x")] {
            assert!(parse_limit(&bad).is_err(), "{bad}");
        }
        assert_eq!(parse_limit_text(" 3 "), Ok(Some(3)));
        assert_eq!(parse_limit_text("Unlimited"), Ok(None));
        assert!(parse_limit_text("0").is_err());
    }
}
