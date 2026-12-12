//! The daemon side of the OTLP relay (crate::usage::relay): the setup
//! profile's `telemetry` block becomes the relay's configuration, its header
//! secrets are fetched with purpose `telemetry` (docs/design/setup-profiles.md
//! §8.3) and refreshed before the delivery cache's 15-minute TTL, and the
//! relay's counters go out in `profile_status.telemetry`.

use super::relay::{self, Spec, Stats, TOKEN_UNAVAILABLE};
use crate::api::ApiErr;
use crate::daemon::Daemon;
use crate::log;
use crate::secrets::delivery::{Purpose, Values};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tmuxedo_protocol::profiles::{Profile, Step, StepResult};

/// Header secrets are fetched again this often (the delivery TTL is 15 minutes).
pub const REFRESH: Duration = Duration::from_secs(10 * 60);
/// After a failed fetch, the next try.
pub const RETRY: Duration = Duration::from_secs(60);
/// The profile step's entry.
pub const ENTRY: &str = "telemetry";

#[derive(Default)]
pub struct Telemetry {
    spec: Option<Spec>,
    /// The versions of its header secrets the profile named (a rotation fetches again).
    versions: Vec<u64>,
    /// When the header secrets are fetched next (None: at the next tick).
    next_fetch: Option<Instant>,
    fetching: bool,
    /// Bumped per fetch: a late answer for an older one is dropped.
    generation: u64,
    /// The counters last sent in `profile_status`.
    last_sent: Option<Stats>,
}

impl Daemon {
    /// The profile pass's telemetry step; None when the profile has no telemetry.
    pub(crate) fn telemetry_step(&mut self, p: &Profile) -> Option<Step> {
        let Some(t) = p.doc.get("telemetry").filter(|v| !v.is_null()) else {
            if self.telemetry.spec.take().is_some() {
                log!("telemetry: off (the profile has none)");
            }
            if let Some(r) = &self.otlp_relay {
                r.set_off();
            }
            return None;
        };
        let Some(r) = self.otlp_relay.clone() else {
            return Some(Step::new(ENTRY, StepResult::Skipped).because(
                "the local OTLP receiver is off on this machine (TMUXEDO_OTLP=0, or hooks are not injected)",
            ));
        };
        let spec = match relay::parse(t) {
            Ok(s) => s,
            Err(e) => {
                self.telemetry.spec = None;
                r.set_off();
                return Some(Step::new(ENTRY, StepResult::Failed).because(e));
            }
        };
        let changed = self.telemetry.spec.as_ref() != Some(&spec);
        let versions: Vec<u64> = spec
            .secrets()
            .iter()
            .map(|n| p.secrets.get(n).copied().unwrap_or(0))
            .collect();
        let rotated = versions != self.telemetry.versions;
        self.telemetry.spec = Some(spec.clone());
        self.telemetry.versions = versions;
        if let Some(n) = spec
            .secrets()
            .into_iter()
            .find(|n| p.secrets.get(n).copied().unwrap_or(0) == 0)
        {
            let why = format!("{TOKEN_UNAVAILABLE}: {}", crate::profile::no_secret(&n));
            r.set_unavailable(why.clone());
            self.telemetry.next_fetch = Some(Instant::now() + RETRY);
            return Some(Step::new(ENTRY, StepResult::Failed).because(why));
        }
        if changed || rotated || self.telemetry.next_fetch.is_none() || !r.is_on() {
            self.telemetry_fetch();
        }
        Some(Step::new(
            ENTRY,
            if changed { StepResult::Changed } else { StepResult::Ok },
        ))
    }

    /// Fetch the header secrets (or switch on straight away when there are none).
    fn telemetry_fetch(&mut self) {
        let (Some(spec), Some(r)) = (self.telemetry.spec.clone(), self.otlp_relay.clone()) else {
            return;
        };
        let names = spec.secrets();
        if names.is_empty() {
            r.set_on(
                spec.endpoint.clone(),
                spec.resolve(|_| None).unwrap_or_default(),
                spec.signals.clone(),
            );
            self.telemetry.next_fetch = Some(Instant::now() + REFRESH);
            return;
        }
        if !r.is_on() {
            r.set_waiting(spec.signals.clone());
        }
        self.telemetry.generation += 1;
        let generation = self.telemetry.generation;
        self.telemetry.fetching = true;
        let purpose = Purpose {
            kind: "telemetry".into(),
            ..Default::default()
        };
        self.secret_want(
            names,
            purpose,
            Box::new(move |d: &mut Daemon, res| d.telemetry_answer(generation, res)),
        );
    }

    fn telemetry_answer(&mut self, generation: u64, res: Result<Values, ApiErr>) {
        if generation != self.telemetry.generation {
            return;
        }
        self.telemetry.fetching = false;
        let (Some(spec), Some(r)) = (self.telemetry.spec.clone(), self.otlp_relay.clone()) else {
            return;
        };
        match res {
            Ok(vals) => {
                let get = |n: &str| {
                    vals.iter()
                        .find(|(k, _)| k == n)
                        .map(|(_, v)| String::from_utf8_lossy(v).trim().to_string())
                };
                match spec
                    .resolve(get)
                    .filter(|h| h.iter().all(|(_, v)| !v.contains(['\r', '\n', '\0'])))
                {
                    Some(headers) => {
                        r.set_on(spec.endpoint.clone(), headers, spec.signals.clone());
                        self.telemetry.next_fetch = Some(Instant::now() + REFRESH);
                    }
                    None => {
                        r.set_unavailable(format!("{TOKEN_UNAVAILABLE}: a header secret is empty or not one line"));
                        self.telemetry.next_fetch = Some(Instant::now() + RETRY);
                    }
                }
            }
            Err(e) => {
                // Offline or slow: the values the relay holds stay good until the next try.
                let passing = matches!(e.code.as_str(), "offline" | "timeout");
                if !(passing && r.is_on()) {
                    r.set_unavailable(format!("{TOKEN_UNAVAILABLE}: {}", e.message));
                }
                log!("telemetry: header secrets: {}", e.message);
                self.telemetry.next_fetch = Some(Instant::now() + RETRY);
            }
        }
    }

    /// The secrets policy changed: a relay waiting for its secrets tries now.
    pub(crate) fn telemetry_policy_changed(&mut self) {
        if self.telemetry.spec.is_some() && !self.telemetry.fetching {
            self.telemetry.next_fetch = None;
        }
    }

    /// `profile_status.telemetry`: the relay's counters (None while it is off).
    pub(crate) fn telemetry_status(&mut self) -> Option<Value> {
        let s = self.otlp_relay.as_ref()?.stats()?;
        self.telemetry.last_sent = Some(s.clone());
        Some(json!(s))
    }

    /// The slow tick: refresh the header secrets when due, and send the
    /// counters again when they moved.
    pub(crate) async fn telemetry_tick(&mut self) {
        if self.telemetry.spec.as_ref().is_some_and(|s| !s.secrets().is_empty())
            && !self.telemetry.fetching
            && self.telemetry.next_fetch.is_none_or(|t| Instant::now() >= t)
        {
            self.telemetry_fetch();
        }
        let now = self.otlp_relay.as_ref().and_then(|r| r.stats());
        if now == self.telemetry.last_sent || self.profile.running.is_some() {
            return;
        }
        let Some(mut f) = self.profile.last_status.clone() else {
            return;
        };
        if f["state"] == "applying" {
            return;
        }
        match self.telemetry_status() {
            Some(t) => f["telemetry"] = t,
            None => {
                self.telemetry.last_sent = None;
                if let Some(o) = f.as_object_mut() {
                    o.remove("telemetry");
                }
            }
        }
        self.profile.last_status = Some(f.clone());
        if self.gateway_ready() {
            self.send_msg(tokio_tungstenite::tungstenite::Message::Text(f.to_string().into()))
                .await;
        }
    }
}
