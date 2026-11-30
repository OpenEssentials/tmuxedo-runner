//! "Since you were away" for this machine's own menu line (docs/protocol.md
//! "Away summary").
//!
//! The local socket's `away.summary` answers with the owner's away summary
//! across all their machines (counts and titles only), fetched from web
//! through the gateway (`away_req` → `away_res`): the runner's own socket is
//! the credential, so the app needs no user token. One request in flight at a
//! time; an answer is served from memory for [`FRESH`], then (up to
//! [`STALE_MAX`]) at once marked `stale` while a fresh one is fetched, so only
//! the first caller waits. Offline, timed out or refused with nothing recent:
//! `not_available`, and the caller falls back to its own counts. Local socket
//! only, and not to a process inside a pane.

use crate::api::{err, ApiErr, ApiResult};
use serde_json::Value;
use std::time::{Duration, Instant};

pub const METHOD: &str = "away.summary";
/// How long an answer is served without asking again.
pub const FRESH: Duration = Duration::from_secs(30);
/// How long a refused or failed ask may still fall back to an older answer.
pub const STALE_MAX: Duration = Duration::from_secs(300);
/// How long one ask may take before the callers hear `not_available`.
pub const TIMEOUT: Duration = Duration::from_secs(8);

/// What to do with a new caller.
#[derive(Debug, PartialEq)]
pub enum Ask {
    /// Answer now.
    Now(ApiResult),
    /// Send `away_req {id}` and wait for its answer.
    Send(String),
    /// An ask is already on its way: wait for it.
    Wait,
    /// Answer now with the older answer, and send `away_req {id}` to refresh it
    /// (nobody waits on that one).
    NowAndSend(ApiResult, String),
}

struct Pending<W> {
    id: String,
    since: Instant,
    waiters: Vec<W>,
}

/// The cache and the ask in flight; `W` is whatever answers one caller.
pub struct Rt<W> {
    cached: Option<(Instant, Value)>,
    pending: Option<Pending<W>>,
    next: u64,
}

impl<W> Default for Rt<W> {
    fn default() -> Self {
        Rt {
            cached: None,
            pending: None,
            next: 0,
        }
    }
}

fn offline() -> ApiErr {
    err("not_available", "machine offline: the away summary needs tmuxedo")
}

impl<W> Rt<W> {
    /// A caller arrives. `online`: connected and welcomed by the gateway.
    pub fn ask(&mut self, now: Instant, online: bool) -> Ask {
        if let Some((at, v)) = &self.cached {
            if now.duration_since(*at) < FRESH {
                return Ask::Now(Ok(v.clone()));
            }
        }
        if !online {
            return Ask::Now(Err(offline()));
        }
        // An older answer is served at once (marked stale) while a fresh one is fetched.
        let older = self
            .cached
            .as_ref()
            .filter(|(at, _)| now.duration_since(*at) < STALE_MAX)
            .map(|(_, v)| {
                let mut v = v.clone();
                v["stale"] = Value::Bool(true);
                v
            });
        if self.pending.is_some() {
            return match older {
                Some(v) => Ask::Now(Ok(v)),
                None => Ask::Wait,
            };
        }
        self.next += 1;
        let id = format!("a{}", self.next);
        self.pending = Some(Pending {
            id: id.clone(),
            since: now,
            waiters: vec![],
        });
        match older {
            Some(v) => Ask::NowAndSend(Ok(v), id),
            None => Ask::Send(id),
        }
    }

    /// After [`Ask::Send`] or [`Ask::Wait`]: this caller waits for the answer.
    pub fn wait(&mut self, w: W) {
        if let Some(p) = &mut self.pending {
            p.waiters.push(w);
        }
    }

    /// `away_res {id, result | error}`. The waiters to answer, with the answer;
    /// None for an id that is not the ask in flight.
    pub fn on_res(
        &mut self,
        id: &str,
        result: Option<Value>,
        error: Option<(String, String)>,
        now: Instant,
    ) -> Option<(Vec<W>, ApiResult)> {
        if self.pending.as_ref().is_none_or(|p| p.id != id) {
            return None;
        }
        let p = self.pending.take()?;
        let r = match (result, error) {
            (_, Some((code, message))) => self.fallback(now, &format!("{code}: {message}")),
            (Some(v), None) => match clean(&v) {
                Some(v) => {
                    self.cached = Some((now, v.clone()));
                    Ok(v)
                }
                None => self.fallback(now, "the answer was not an away summary"),
            },
            (None, None) => self.fallback(now, "empty answer"),
        };
        Some((p.waiters, r))
    }

    /// Every few seconds: an ask that took too long answers its waiters.
    pub fn tick(&mut self, now: Instant) -> Option<(Vec<W>, ApiResult)> {
        if self
            .pending
            .as_ref()
            .is_none_or(|p| now.duration_since(p.since) < TIMEOUT)
        {
            return None;
        }
        let p = self.pending.take()?;
        Some((p.waiters, self.fallback(now, "tmuxedo did not answer in time")))
    }

    /// The gateway went away: nothing in flight will be answered.
    pub fn disconnected(&mut self) -> Option<(Vec<W>, ApiResult)> {
        let p = self.pending.take()?;
        Some((p.waiters, Err(offline())))
    }

    fn fallback(&self, now: Instant, why: &str) -> ApiResult {
        match &self.cached {
            Some((at, v)) if now.duration_since(*at) < STALE_MAX => {
                let mut v = v.clone();
                v["stale"] = Value::Bool(true);
                Ok(v)
            }
            _ => Err(err("not_available", format!("away summary unavailable ({why})"))),
        }
    }
}

impl crate::daemon::Daemon {
    /// Local socket `away.summary` (the caller is outside every pane; checked by the caller).
    pub(crate) fn away_summary_local(&mut self, reply: crate::api::ReplyTo) {
        let online = self.gateway_ready();
        match self.away.ask(Instant::now(), online) {
            Ask::Now(r) => crate::api::respond(reply, r, self),
            Ask::Send(id) => {
                self.away.wait(reply);
                let f = serde_json::json!({ "t": "away_req", "id": id });
                self.queue_msg(tokio_tungstenite::tungstenite::Message::Text(f.to_string().into()));
            }
            Ask::Wait => self.away.wait(reply),
            Ask::NowAndSend(r, id) => {
                crate::api::respond(reply, r, self);
                let f = serde_json::json!({ "t": "away_req", "id": id });
                self.queue_msg(tokio_tungstenite::tungstenite::Message::Text(f.to_string().into()));
            }
        }
    }

    pub(crate) fn on_away_res(
        &mut self,
        id: String,
        result: Option<Value>,
        error: Option<tmuxedo_protocol::frames::ErrorBody>,
    ) {
        let error = error.map(|e| (e.code, e.message.unwrap_or_default()));
        if let Some(done) = self.away.on_res(&id, result, error, Instant::now()) {
            self.away_answer(done);
        }
    }

    /// Every few seconds (an ask that took too long), and when the gateway goes.
    pub(crate) fn away_tick(&mut self) {
        if let Some(done) = self.away.tick(Instant::now()) {
            self.away_answer(done);
        }
    }

    pub(crate) fn away_disconnected(&mut self) {
        if let Some(done) = self.away.disconnected() {
            self.away_answer(done);
        }
    }

    fn away_answer(&mut self, (waiters, r): (Vec<crate::api::ReplyTo>, ApiResult)) {
        for w in waiters {
            crate::api::respond(w, r.clone(), self);
        }
    }
}

/// Keep only what the menu line uses: counts, the line, the window and card titles.
fn clean(v: &Value) -> Option<Value> {
    if v["type"] != "away_summary" {
        return None;
    }
    let n = |k: &str| v["counts"][k].as_u64().unwrap_or(0);
    let text = |x: &Value, max: usize| -> String {
        x.as_str()
            .unwrap_or("")
            .chars()
            .filter(|c| !c.is_control())
            .take(max)
            .collect()
    };
    let cards: Vec<Value> = v["cards"]
        .as_array()
        .into_iter()
        .flatten()
        .take(10)
        .map(|c| {
            serde_json::json!({
                "group": text(&c["group"], 16),
                "title": text(&c["title"], 120),
                "machine": text(&c["machine"], 64),
            })
        })
        .collect();
    let window = if v["window"].is_object() {
        serde_json::json!({ "from": text(&v["window"]["from"], 40), "until": text(&v["window"]["until"], 40) })
    } else {
        Value::Null
    };
    Some(serde_json::json!({
        "type": "away_summary",
        "window": window,
        "counts": {
            "needs_you": n("needs_you"),
            "finished": n("finished"),
            "failed": n("failed"),
            "working": n("working"),
        },
        "automation": v["automation"].as_u64().unwrap_or(0),
        "hasNews": v["hasNews"].as_bool().unwrap_or(false),
        "line": text(&v["line"], 200),
        "cards": cards,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn summary() -> Value {
        json!({
            "type": "away_summary",
            "window": {"from": "2026-10-13T23:40:00.000Z", "until": "2026-10-14T07:40:00.000Z"},
            "counts": {"needs_you": 1, "finished": 2, "failed": 0, "working": 3},
            "automation": 0, "hasNews": true, "line": "1 needs you · 2 finished",
            "cards": [{"group": "needs_you", "title": "cleanup\u{1b}[2J", "machine": "laptop", "line": "never kept"}],
            "extra": "dropped",
        })
    }

    #[test]
    fn away_offline_is_not_available() {
        let mut rt: Rt<u8> = Rt::default();
        match rt.ask(Instant::now(), false) {
            Ask::Now(Err(e)) => assert_eq!(e.code, "not_available"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn away_one_ask_in_flight_then_cached() {
        let mut rt: Rt<u8> = Rt::default();
        let t0 = Instant::now();
        let Ask::Send(id) = rt.ask(t0, true) else { panic!() };
        rt.wait(1);
        assert_eq!(rt.ask(t0, true), Ask::Wait);
        rt.wait(2);
        // Another id is not this ask.
        assert!(rt.on_res("zz", Some(summary()), None, t0).is_none());
        let (ws, r) = rt.on_res(&id, Some(summary()), None, t0).unwrap();
        assert_eq!(ws, vec![1, 2]);
        let v = r.unwrap();
        assert_eq!(v["counts"]["finished"], 2);
        assert_eq!(v["line"], "1 needs you · 2 finished");
        assert_eq!(
            v["cards"][0],
            json!({"group": "needs_you", "title": "cleanup[2J", "machine": "laptop"})
        );
        assert!(v.get("extra").is_none());
        // Served from memory while fresh, even offline; asked again after.
        assert_eq!(rt.ask(t0 + Duration::from_secs(10), false), Ask::Now(Ok(v.clone())));
        // Past FRESH: the older answer at once, marked stale, while a refresh goes out.
        let Ask::NowAndSend(Ok(old), _) = rt.ask(t0 + FRESH, true) else {
            panic!()
        };
        assert_eq!(old["stale"], true);
        assert_eq!(old["counts"], v["counts"]);
        let Ask::Now(Ok(again)) = rt.ask(t0 + FRESH, true) else {
            panic!()
        };
        assert_eq!(again["stale"], true);
    }

    #[test]
    fn away_refused_or_late_falls_back_to_a_recent_answer_marked_stale() {
        let mut rt: Rt<u8> = Rt::default();
        let t0 = Instant::now();
        let Ask::Send(id) = rt.ask(t0, true) else { panic!() };
        rt.on_res(&id, Some(summary()), None, t0).unwrap().1.unwrap();
        let t1 = t0 + FRESH;
        let Ask::NowAndSend(_, id) = rt.ask(t1, true) else {
            panic!()
        };
        let (_, r) = rt
            .on_res(&id, None, Some(("rate_limited".into(), "slow down".into())), t1)
            .unwrap();
        assert_eq!(r.unwrap()["stale"], true);
        // Too old to fall back on: not_available. A late ask times out the same way.
        let t2 = t0 + STALE_MAX;
        let Ask::Send(_) = rt.ask(t2, true) else { panic!() };
        rt.wait(7);
        assert!(rt.tick(t2 + Duration::from_secs(1)).is_none());
        let (ws, r) = rt.tick(t2 + TIMEOUT).unwrap();
        assert_eq!(ws, vec![7]);
        assert_eq!(r.unwrap_err().code, "not_available");
    }

    #[test]
    fn away_junk_answers_and_a_lost_gateway_are_not_available() {
        let mut rt: Rt<u8> = Rt::default();
        let t0 = Instant::now();
        let Ask::Send(id) = rt.ask(t0, true) else { panic!() };
        let (_, r) = rt.on_res(&id, Some(json!({"type": "other"})), None, t0).unwrap();
        assert_eq!(r.unwrap_err().code, "not_available");
        let Ask::Send(_) = rt.ask(t0, true) else { panic!() };
        rt.wait(3);
        let (ws, r) = rt.disconnected().unwrap();
        assert_eq!(ws, vec![3]);
        assert_eq!(r.unwrap_err().code, "not_available");
        assert!(rt.disconnected().is_none());
    }
}
