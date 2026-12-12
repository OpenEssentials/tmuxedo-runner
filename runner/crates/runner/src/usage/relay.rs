//! The token-less OTLP relay (docs/design/setup-profiles.md §10, item
//! `otlp-relay`): the local OTLP receiver (crate::usage::otlp) hands every
//! export it may forward to [`Relay::push`], and a forwarder thread sends it
//! on to the collector the setup profile's `telemetry` block names, adding the
//! configured headers. Header values from secrets (purpose `telemetry`, §8.3)
//! live only here, in memory: no agent, pane or script ever sees them.
//!
//! - Bodies go byte for byte (protobuf or JSON, gzip passed through); the
//!   relay never parses them.
//! - HTTPS only; `http` only to a loopback collector.
//! - A bounded queue: [`QUEUE_BYTES`] or [`QUEUE_ITEMS`], whichever comes
//!   first, dropping the oldest.
//! - 429, 5xx and network errors are retried with exponential backoff
//!   (honouring `Retry-After`) up to [`BACKOFF_MAX`]; any other answer drops
//!   the export.
//! - While the header secrets cannot be had, exports are dropped (counted),
//!   never buffered forever: "Telemetry token unavailable".
//! - Counters (forwarded, dropped, retried, last error) are reported in
//!   `profile_status.telemetry`.

use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Queued bytes at most.
pub const QUEUE_BYTES: usize = 8 * 1024 * 1024;
/// Queued exports at most.
pub const QUEUE_ITEMS: usize = 2000;
/// The longest wait between two tries.
pub const BACKOFF_MAX: Duration = Duration::from_secs(300);
const BACKOFF_FIRST: Duration = Duration::from_secs(1);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);
/// Headers a profile cannot set (the relay owns them, or they are hop-by-hop).
const OWN_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "content-type",
    "content-encoding",
    "transfer-encoding",
    "connection",
    "te",
    "upgrade",
];
pub const SIGNALS: &[&str] = &["metrics", "logs", "traces"];
/// What the relay says when the header secrets cannot be had.
pub const TOKEN_UNAVAILABLE: &str = "Telemetry token unavailable";

/// One header the profile asks for: a literal, or a secret (with an optional prefix such as `Bearer `).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderSpec {
    Value(String),
    Secret { secret: String, prefix: String },
}

/// The profile's `telemetry` block, as the relay reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// The collector's base URL (no trailing `/`); `/v1/<signal>` is added.
    pub endpoint: String,
    pub headers: Vec<(String, HeaderSpec)>,
    pub signals: BTreeSet<String>,
}

impl Spec {
    /// Secret names the headers need, in order, once each.
    pub fn secrets(&self) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        for (_, h) in &self.headers {
            if let HeaderSpec::Secret { secret, .. } = h {
                if !out.contains(secret) {
                    out.push(secret.clone());
                }
            }
        }
        out
    }

    /// The headers with values, from `secret` (None: a secret is missing).
    pub fn resolve(&self, secret: impl Fn(&str) -> Option<String>) -> Option<Vec<(String, String)>> {
        self.headers
            .iter()
            .map(|(n, h)| match h {
                HeaderSpec::Value(v) => Some((n.clone(), v.clone())),
                HeaderSpec::Secret { secret: s, prefix } => secret(s).map(|v| (n.clone(), format!("{prefix}{v}"))),
            })
            .collect()
    }
}

fn header_name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

fn one_line(s: &str) -> bool {
    !s.contains(['\0', '\r', '\n'])
}

fn loopback_host(h: &str) -> bool {
    h == "localhost" || h == "127.0.0.1" || h == "[::1]" || h == "::1"
}

/// Read a profile's `telemetry` block. A field this runner does not know is
/// refused, naming it, so a profile written for a newer relay fails loudly
/// here instead of being forwarded without what it asked for.
pub fn parse(t: &Value) -> Result<Spec, String> {
    let o = t.as_object().ok_or("telemetry is an object or null")?;
    const KNOWN: &[&str] = &["endpoint", "headers", "signals", "resource", "options", "lock"];
    if let Some(k) = o.keys().find(|k| !KNOWN.contains(&k.as_str())) {
        return Err(format!(
            "telemetry.{k}: unknown field (this runner does not know it; update the runner)"
        ));
    }
    let endpoint = o.get("endpoint").and_then(Value::as_str).unwrap_or("");
    let (scheme, rest) = endpoint.split_once("://").ok_or("telemetry.endpoint: not a URL")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority
            .split_once(']')
            .map(|(h, _)| format!("{h}]"))
            .unwrap_or_default()
    } else {
        authority.rsplit_once(':').map_or(authority, |(h, _)| h).to_string()
    };
    if authority.contains('@') {
        return Err("telemetry.endpoint: no user or password in the URL".into());
    }
    if host.is_empty() || !one_line(endpoint) || endpoint.contains(char::is_whitespace) {
        return Err("telemetry.endpoint: not a URL".into());
    }
    match scheme {
        "https" => {}
        "http" if loopback_host(&host) => {}
        _ => return Err("telemetry.endpoint: https only (http only to this machine)".into()),
    }
    if rest.contains(['?', '#']) {
        return Err("telemetry.endpoint: no query or fragment".into());
    }
    let mut headers = vec![];
    if let Some(h) = o.get("headers") {
        let h = h.as_object().ok_or("telemetry.headers: an object")?;
        for (name, v) in h {
            let path = format!("telemetry.headers.{name}");
            if !header_name_ok(name) {
                return Err(format!("{path}: not a header name"));
            }
            if OWN_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
                return Err(format!("{path}: the relay sets this header itself"));
            }
            let v = v
                .as_object()
                .ok_or(format!("{path}: {{value}} or {{secret, prefix?}}"))?;
            if let Some(k) = v.keys().find(|k| !["value", "secret", "prefix"].contains(&k.as_str())) {
                return Err(format!("{path}.{k}: unknown field"));
            }
            let spec = match (v.get("value"), v.get("secret")) {
                (Some(Value::String(s)), None) if v.len() == 1 && one_line(s) => HeaderSpec::Value(s.clone()),
                (None, Some(Value::String(s))) if !s.is_empty() && one_line(s) => HeaderSpec::Secret {
                    secret: s.clone(),
                    prefix: match v.get("prefix") {
                        None => String::new(),
                        Some(Value::String(p)) if one_line(p) && p.len() <= 32 => p.clone(),
                        _ => return Err(format!("{path}.prefix: one line of at most 32 characters")),
                    },
                },
                _ => return Err(format!("{path}: {{value}} or {{secret, prefix?}}")),
            };
            headers.push((name.clone(), spec));
        }
    }
    let signals: BTreeSet<String> = o
        .get("signals")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    if signals.is_empty() {
        return Err("telemetry.signals: a list of metrics, logs, traces".into());
    }
    if let Some(s) = signals.iter().find(|s| !SIGNALS.contains(&s.as_str())) {
        return Err(format!("telemetry.signals: unknown signal {s}"));
    }
    Ok(Spec {
        endpoint: endpoint.trim_end_matches('/').to_string(),
        headers,
        signals,
    })
}

/// One export to forward, as it came.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// `metrics`, `logs` or `traces`.
    pub signal: &'static str,
    pub content_type: Option<String>,
    pub encoding: Option<String>,
    pub body: Vec<u8>,
}

/// What a collector made of one try.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sent {
    Ok,
    /// 429, 5xx or a network error: try again (after `Retry-After` seconds when given).
    Retry {
        why: String,
        after: Option<Duration>,
    },
    /// Any other answer: drop it.
    Refused(String),
}

/// The relay's counters (`profile_status.telemetry`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub forwarded: u64,
    pub dropped: u64,
    pub retried: u64,
    pub queued: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Where the relay stands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    /// No telemetry in the profile: token-less requests are refused (401), as before the relay.
    Off,
    /// Configured; the header secrets are being fetched. Exports queue.
    Waiting,
    /// Forwarding to the endpoint with these headers.
    On {
        endpoint: String,
        headers: Vec<(String, String)>,
    },
    /// The secrets cannot be had: exports are dropped.
    Unavailable(String),
}

struct State {
    mode: Mode,
    signals: BTreeSet<String>,
    queue: VecDeque<Item>,
    bytes: usize,
    stats: Stats,
    /// Bumped on every configure: a try under an older one is not retried.
    generation: u64,
    stop: bool,
}

impl State {
    fn evict_for(&mut self, n: usize) {
        while !self.queue.is_empty() && (self.queue.len() >= QUEUE_ITEMS || self.bytes + n > QUEUE_BYTES) {
            if let Some(old) = self.queue.pop_front() {
                self.bytes -= old.body.len();
                self.stats.dropped += 1;
            }
        }
    }
}

/// The relay: cheap to clone, one forwarder thread behind it.
#[derive(Clone)]
pub struct Relay {
    inner: Arc<(Mutex<State>, Condvar)>,
}

impl Default for Relay {
    fn default() -> Self {
        Relay {
            inner: Arc::new((
                Mutex::new(State {
                    mode: Mode::Off,
                    signals: BTreeSet::new(),
                    queue: VecDeque::new(),
                    bytes: 0,
                    stats: Stats::default(),
                    generation: 0,
                    stop: false,
                }),
                Condvar::new(),
            )),
        }
    }
}

/// How long to wait before the next try: `Retry-After` when the collector
/// said, else double the last wait (from 1 s), never over [`BACKOFF_MAX`].
pub fn next_wait(last: Option<Duration>, retry_after: Option<Duration>) -> Duration {
    retry_after
        .unwrap_or_else(|| last.map_or(BACKOFF_FIRST, |d| d.saturating_mul(2)))
        .min(BACKOFF_MAX)
}

impl Relay {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start the forwarder with the real HTTP sender.
    pub fn start() -> Relay {
        Relay::start_with(http_send)
    }

    /// Start the forwarder with `send` (tests pass their own).
    pub fn start_with(send: impl Fn(&str, &[(String, String)], &Item) -> Sent + Send + 'static) -> Relay {
        let r = Relay::default();
        let me = r.clone();
        std::thread::Builder::new()
            .name("otlp-relay".into())
            .spawn(move || me.forward_loop(send))
            .expect("spawn the otlp relay");
        r
    }

    /// Forwarding (the headers are there)?
    pub fn is_on(&self) -> bool {
        matches!(self.state().mode, Mode::On { .. })
    }

    /// Is a token-less export taken? (Telemetry is configured.)
    pub fn accepting(&self) -> bool {
        self.state().mode != Mode::Off
    }

    /// Take one export: queued while configured (dropped while the token is
    /// unavailable; not counted for a signal the profile does not send).
    /// False when telemetry is off: the receiver answers as it did before.
    pub fn push(&self, item: Item) -> bool {
        let mut s = self.state();
        match &s.mode {
            Mode::Off => return false,
            Mode::Unavailable(_) => {
                s.stats.dropped += 1;
                return true;
            }
            _ => {}
        }
        if !s.signals.contains(item.signal) {
            return true;
        }
        if item.body.len() > QUEUE_BYTES {
            s.stats.dropped += 1;
            return true;
        }
        s.evict_for(item.body.len());
        s.bytes += item.body.len();
        s.queue.push_back(item);
        self.inner.1.notify_all();
        true
    }

    /// The profile has no telemetry (or the relay must stop): drop what is queued.
    pub fn set_off(&self) {
        let mut s = self.state();
        s.mode = Mode::Off;
        s.generation += 1;
        s.stats.dropped += s.queue.len() as u64;
        s.queue.clear();
        s.bytes = 0;
        self.inner.1.notify_all();
    }

    /// Configured; the header secrets are on their way.
    pub fn set_waiting(&self, signals: BTreeSet<String>) {
        let mut s = self.state();
        if !matches!(s.mode, Mode::On { .. }) {
            s.mode = Mode::Waiting;
        }
        s.signals = signals;
        self.inner.1.notify_all();
    }

    /// Forward to `endpoint` with `headers` from now on.
    pub fn set_on(&self, endpoint: String, headers: Vec<(String, String)>, signals: BTreeSet<String>) {
        let mut s = self.state();
        let mode = Mode::On { endpoint, headers };
        if s.mode != mode {
            s.generation += 1;
            s.mode = mode;
        }
        s.signals = signals;
        if s.stats
            .last_error
            .as_deref()
            .is_some_and(|e| e.starts_with(TOKEN_UNAVAILABLE))
        {
            s.stats.last_error = None;
        }
        self.inner.1.notify_all();
    }

    /// The header secrets cannot be had: drop what is queued and what comes.
    pub fn set_unavailable(&self, why: impl Into<String>) {
        let why = why.into();
        let mut s = self.state();
        s.generation += 1;
        s.stats.dropped += s.queue.len() as u64;
        s.queue.clear();
        s.bytes = 0;
        s.stats.last_error = Some(why.chars().take(300).collect());
        s.mode = Mode::Unavailable(why);
        self.inner.1.notify_all();
    }

    /// The counters, or None while telemetry is off.
    pub fn stats(&self) -> Option<Stats> {
        let s = self.state();
        (s.mode != Mode::Off).then(|| Stats {
            queued: s.queue.len(),
            ..s.stats.clone()
        })
    }

    /// Stop the forwarder thread (tests).
    pub fn stop(&self) {
        self.state().stop = true;
        self.inner.1.notify_all();
    }

    fn forward_loop(&self, send: impl Fn(&str, &[(String, String)], &Item) -> Sent) {
        let mut wait: Option<Duration> = None;
        loop {
            // The next export and where it goes, once both are there.
            let (item, endpoint, headers, generation) = {
                let mut s = self.state();
                loop {
                    if s.stop {
                        return;
                    }
                    if let (Mode::On { endpoint, headers }, Some(_)) = (&s.mode, s.queue.front()) {
                        let (e, h) = (endpoint.clone(), headers.clone());
                        let item = s.queue.pop_front().expect("front");
                        s.bytes -= item.body.len();
                        break (item, e, h, s.generation);
                    }
                    s = self.inner.1.wait(s).unwrap_or_else(|e| e.into_inner());
                }
            };
            let outcome = send(&endpoint, &headers, &item);
            let mut s = self.state();
            match outcome {
                Sent::Ok => {
                    s.stats.forwarded += 1;
                    wait = None;
                }
                Sent::Refused(why) => {
                    s.stats.dropped += 1;
                    s.stats.last_error = Some(why);
                    wait = None;
                }
                Sent::Retry { why, after } => {
                    s.stats.retried += 1;
                    s.stats.last_error = Some(why);
                    if s.generation == generation && s.mode != Mode::Off {
                        // Back at the front, unless newer exports filled the queue meanwhile.
                        if s.queue.len() < QUEUE_ITEMS && s.bytes + item.body.len() <= QUEUE_BYTES {
                            s.bytes += item.body.len();
                            s.queue.push_front(item);
                        } else {
                            s.stats.dropped += 1;
                        }
                    } else {
                        s.stats.dropped += 1;
                    }
                    let w = next_wait(wait, after);
                    wait = Some(w);
                    // Sleep, but wake for a new configuration or a stop.
                    let deadline = std::time::Instant::now() + w;
                    while !s.stop && s.generation == generation {
                        let left = deadline.saturating_duration_since(std::time::Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        s = self.inner.1.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
                    }
                    if s.generation != generation {
                        wait = None;
                    }
                }
            }
        }
    }
}

fn agent() -> ureq::Agent {
    crate::tls::agent_builder()
        .timeout(SEND_TIMEOUT)
        .redirects(0)
        .user_agent(&format!("tmuxedo-runner/{} otlp-relay", crate::VERSION))
        .build()
}

fn retry_after(r: &ureq::Response) -> Option<Duration> {
    r.header("retry-after")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// POST one export to `<endpoint>/v1/<signal>`.
pub fn http_send(endpoint: &str, headers: &[(String, String)], item: &Item) -> Sent {
    thread_local! {
        static AGENT: ureq::Agent = agent();
    }
    let url = format!("{endpoint}/v1/{}", item.signal);
    let mut req = AGENT.with(|a| a.post(&url));
    req = req.set(
        "Content-Type",
        item.content_type.as_deref().unwrap_or("application/x-protobuf"),
    );
    if let Some(e) = &item.encoding {
        req = req.set("Content-Encoding", e);
    }
    for (k, v) in headers {
        req = req.set(k, v);
    }
    match req.send_bytes(&item.body) {
        Ok(r) if r.status() < 300 => Sent::Ok,
        Ok(r) => Sent::Refused(format!("collector answered {}", r.status())),
        Err(ureq::Error::Status(code, r)) if code == 429 || code >= 500 => Sent::Retry {
            why: format!("collector answered {code}"),
            after: retry_after(&r),
        },
        Err(ureq::Error::Status(code, _)) => Sent::Refused(format!("collector answered {code}")),
        // Never the URL's details beyond its host: no header value is in it.
        Err(ureq::Error::Transport(t)) => Sent::Retry {
            why: format!("collector unreachable: {}", t.kind()),
            after: None,
        },
    }
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
