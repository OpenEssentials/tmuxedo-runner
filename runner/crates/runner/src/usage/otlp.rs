//! The local OTLP receiver (docs/design/multi-agent-workflows.md §4.4,
//! docs/protocol.md "Usage per run step"): an agent CLI that speaks
//! OpenTelemetry sends its metrics here, and the runner turns the token and
//! cost counters its plugin names into usage per pane, chat and run step.
//!
//! - Bound to 127.0.0.1 only, on a port picked at random the first time and
//!   kept (with the token) in `<state>/otlp.json` (mode 0600), so an agent
//!   started before a runner restart still reaches it.
//! - Two classes of request on the one listener (docs/design/setup-profiles.md
//!   §10, D-SP6):
//!   - with `Authorization: Bearer <token>`: metered (OTLP/HTTP JSON,
//!     `POST /v1/metrics`), and forwarded too while the setup profile has
//!     telemetry (crate::usage::relay);
//!   - without any `Authorization`: forwarded only, never metered, and only
//!     while telemetry is configured (else 401, as before the relay).
//!
//!   A wrong token is always 401, and nothing is read past the head.
//! - The metering path reads JSON only (protobuf is 415 unless the export is
//!   forwarded). A head over [`HEAD_MAX`] or a body over [`BODY_MAX`] is
//!   refused, at most [`CONNS_MAX`] connections at once.
//! - Only counters (`sum`) are read; only string attributes are kept. Nothing
//!   from a request is logged.

use crate::plugin::manifest::UsageOtlp;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const STATE_FILE: &str = "otlp.json";
/// The longest request head (request line and headers).
pub const HEAD_MAX: usize = 8 * 1024;
/// The largest body (one export of an agent's metrics is a few KiB).
pub const BODY_MAX: usize = 1024 * 1024;
/// Data points read from one request; the rest are dropped.
pub const POINTS_MAX: usize = 2000;
/// Connections served at once; more are closed straight away.
pub const CONNS_MAX: usize = 16;
/// Attributes kept per data point.
const ATTRS_MAX: usize = 24;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(60);
/// Series whose last value is remembered (cumulative counters).
const SERIES_MAX: usize = 4096;
/// The most a single data point may say (anything above is not believed).
const COST_POINT_MAX: f64 = 1_000_000.0;
const TOKENS_POINT_MAX: f64 = 1e12;

/// Where an agent sends its metrics, and the token it sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub endpoint: String,
    pub token: String,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    port: u16,
    token: String,
}

fn token_ok(t: &str) -> bool {
    t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The receiver's socket, bound and not yet served.
pub struct Bound {
    pub target: Target,
    listener: std::net::TcpListener,
}

/// Bind the receiver: the port and token from last time when the port is
/// still free, else a new port (and the old token).
pub fn bind(state_dir: &Path) -> std::io::Result<Bound> {
    let file = state_dir.join(STATE_FILE);
    let saved: Option<Saved> = std::fs::read(&file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(|s: &Saved| token_ok(&s.token));
    let listener = saved
        .as_ref()
        .filter(|s| s.port != 0)
        .and_then(|s| std::net::TcpListener::bind(("127.0.0.1", s.port)).ok())
        .map_or_else(|| std::net::TcpListener::bind(("127.0.0.1", 0)), Ok)?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let token = saved.map(|s| s.token).unwrap_or_else(|| {
        let mut raw = [0u8; 32];
        let _ = getrandom::getrandom(&mut raw);
        raw.iter().map(|b| format!("{b:02x}")).collect()
    });
    let body = serde_json::to_vec(&Saved {
        port,
        token: token.clone(),
    })?;
    crate::config::write_private(&file, &body).map_err(std::io::Error::other)?;
    Ok(Bound {
        target: Target {
            endpoint: format!("http://127.0.0.1:{port}/v1/metrics"),
            token,
        },
        listener,
    })
}

/// Serve the receiver: every accepted export's data points go to `sink`,
/// and what may be forwarded goes to `relay`.
pub fn serve(
    b: Bound,
    relay: super::relay::Relay,
    sink: impl Fn(Vec<Point>) + Send + Sync + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::from_std(b.listener)?;
    let token = Arc::new(b.target.token);
    let sink = Arc::new(sink);
    let slots = Arc::new(tokio::sync::Semaphore::new(CONNS_MAX));
    tokio::spawn(async move {
        loop {
            let Ok((s, peer)) = listener.accept().await else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            if !peer.ip().is_loopback() {
                continue;
            }
            let Ok(slot) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let (token, sink, relay) = (token.clone(), sink.clone(), relay.clone());
            tokio::spawn(async move {
                let _slot = slot;
                connection(s, &token, &relay, &*sink).await;
            });
        }
    });
    Ok(())
}

// ── HTTP/1.1, as little as an OTLP exporter needs ──────────────────────────

struct Conn {
    s: tokio::net::TcpStream,
    buf: Vec<u8>,
}

impl Conn {
    /// Read more; false at the end of the stream or after `wait`.
    async fn more(&mut self, wait: Duration) -> bool {
        let mut chunk = [0u8; 8192];
        match tokio::time::timeout(wait, self.s.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => {
                self.buf.extend_from_slice(&chunk[..n]);
                true
            }
            _ => false,
        }
    }

    async fn line(&mut self, max: usize) -> Option<Vec<u8>> {
        loop {
            if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let l = self.buf[..i].to_vec();
                self.buf.drain(..i + 2);
                return Some(l);
            }
            if self.buf.len() > max || !self.more(READ_TIMEOUT).await {
                return None;
            }
        }
    }

    async fn exact(&mut self, n: usize) -> Option<Vec<u8>> {
        while self.buf.len() < n {
            if !self.more(READ_TIMEOUT).await {
                return None;
            }
        }
        Some(self.buf.drain(..n).collect())
    }

    async fn chunked(&mut self) -> Result<Vec<u8>, u16> {
        let mut out = Vec::new();
        loop {
            let l = self.line(64).await.ok_or(400u16)?;
            let l = String::from_utf8_lossy(&l);
            let size = usize::from_str_radix(l.split(';').next().unwrap_or("").trim(), 16).map_err(|_| 400u16)?;
            if out.len() + size > BODY_MAX {
                return Err(413);
            }
            if size == 0 {
                // Trailers, then the empty line.
                loop {
                    let t = self.line(HEAD_MAX).await.ok_or(400u16)?;
                    if t.is_empty() {
                        return Ok(out);
                    }
                }
            }
            out.extend(self.exact(size).await.ok_or(400u16)?);
            if self.exact(2).await.as_deref() != Some(b"\r\n") {
                return Err(400);
            }
        }
    }

    async fn reply(&mut self, code: u16, close: bool) {
        let (word, body) = match code {
            200 => ("OK", "{}"),
            400 => ("Bad Request", ""),
            401 => ("Unauthorized", ""),
            404 => ("Not Found", ""),
            405 => ("Method Not Allowed", ""),
            411 => ("Length Required", ""),
            413 => ("Payload Too Large", ""),
            415 => ("Unsupported Media Type", ""),
            _ => ("Request Header Fields Too Large", ""),
        };
        let head = format!(
            "HTTP/1.1 {code} {word}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}\r\n",
            body.len(),
            if close { "Connection: close\r\n" } else { "" }
        );
        let _ = self.s.write_all(head.as_bytes()).await;
        let _ = self.s.write_all(body.as_bytes()).await;
        let _ = self.s.flush().await;
        if close {
            // Read (and drop) what the client still sends for a moment: closing with
            // unread bytes resets the connection, and the client may lose the answer.
            let _ = self.s.shutdown().await;
            let mut sink = [0u8; 8192];
            let mut left = BODY_MAX;
            let until = tokio::time::Instant::now() + Duration::from_millis(500);
            while left > 0 {
                match tokio::time::timeout_at(until, self.s.read(&mut sink)).await {
                    Ok(Ok(n)) if n > 0 => left = left.saturating_sub(n),
                    _ => break,
                }
            }
        }
    }
}

/// Equal in time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// What a request head asks, or the status that answers it.
struct Head {
    close: bool,
    chunked: bool,
    length: Option<usize>,
    /// `metrics`, `logs` or `traces`.
    signal: &'static str,
    /// Read for usage (the token was sent; JSON metrics).
    meter: bool,
    /// Handed to the relay.
    forward: bool,
    content_type: Option<String>,
    encoding: Option<String>,
}

fn check_head(head: &[u8], token: &str, relay: &super::relay::Relay) -> Result<Head, (u16, bool)> {
    let text = std::str::from_utf8(head).map_err(|_| (400u16, true))?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (method, target, version) = (
        first.next().unwrap_or(""),
        first.next().unwrap_or(""),
        first.next().unwrap_or(""),
    );
    if !version.starts_with("HTTP/1.") {
        return Err((400, true));
    }
    let mut h: HashMap<String, String> = HashMap::new();
    for l in lines.filter(|l| !l.is_empty()) {
        let Some((k, v)) = l.split_once(':') else {
            return Err((400, true));
        };
        h.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
    }
    let close = version == "HTTP/1.0" || h.get("connection").is_some_and(|c| c.eq_ignore_ascii_case("close"));
    // A token is right or the request is refused; no token at all is the relay's class.
    let tokened = match h.get("authorization") {
        Some(a) if same(a.as_bytes(), format!("Bearer {token}").as_bytes()) => true,
        Some(_) => return Err((401, true)),
        None => false,
    };
    let forwarding = relay.accepting();
    if !tokened && !forwarding {
        return Err((401, true));
    }
    let signal = match target.split('?').next() {
        Some("/v1/metrics") => "metrics",
        Some("/v1/logs") if forwarding => "logs",
        Some("/v1/traces") if forwarding => "traces",
        _ => return Err((404, true)),
    };
    if method != "POST" {
        return Err((405, true));
    }
    let json = h.get("content-type").is_some_and(|t| {
        t.split(';')
            .next()
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
    });
    let plain = h
        .get("content-encoding")
        .is_none_or(|e| e.eq_ignore_ascii_case("identity"));
    let meter = tokened && signal == "metrics" && json && plain;
    if !meter && !forwarding {
        return Err((415, true));
    }
    let chunked = h
        .get("transfer-encoding")
        .is_some_and(|t| t.to_ascii_lowercase().contains("chunked"));
    let length = match h.get("content-length") {
        Some(l) => Some(l.parse::<usize>().map_err(|_| (400u16, true))?),
        None => None,
    };
    if length.is_some_and(|n| n > BODY_MAX) {
        return Err((413, true));
    }
    if !chunked && length.is_none() {
        return Err((411, true));
    }
    let one_line = |v: &String| v.len() <= 256 && !v.contains(['\0', '\r', '\n']);
    Ok(Head {
        close,
        chunked,
        length,
        signal,
        meter,
        forward: forwarding,
        content_type: h.get("content-type").filter(|v| one_line(v)).cloned(),
        encoding: h
            .get("content-encoding")
            .filter(|e| !e.eq_ignore_ascii_case("identity") && one_line(e))
            .cloned(),
    })
}

async fn connection(
    s: tokio::net::TcpStream,
    token: &str,
    relay: &super::relay::Relay,
    sink: &(dyn Fn(Vec<Point>) + Send + Sync),
) {
    let mut c = Conn { s, buf: Vec::new() };
    loop {
        // The head, all of it, before anything else is looked at.
        let end = loop {
            if let Some(i) = c.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            if c.buf.len() > HEAD_MAX {
                c.reply(431, true).await;
                return;
            }
            let wait = if c.buf.is_empty() { IDLE } else { READ_TIMEOUT };
            if !c.more(wait).await {
                return;
            }
        };
        if end > HEAD_MAX {
            c.reply(431, true).await;
            return;
        }
        let head: Vec<u8> = c.buf.drain(..end + 4).collect();
        let h = match check_head(&head[..end], token, relay) {
            Ok(h) => h,
            Err((code, close)) => {
                c.reply(code, close).await;
                return;
            }
        };
        let mut body = if h.chunked {
            match c.chunked().await {
                Ok(b) => b,
                Err(code) => {
                    c.reply(code, true).await;
                    return;
                }
            }
        } else {
            match c.exact(h.length.unwrap_or(0)).await {
                Some(b) => b,
                None => return,
            }
        };
        // Forwarded byte for byte, before (and whatever) the meter reads.
        let forwarded = h.forward
            && relay.push(super::relay::Item {
                signal: h.signal,
                content_type: h.content_type.clone(),
                encoding: h.encoding.clone(),
                body: if h.meter {
                    body.clone()
                } else {
                    std::mem::take(&mut body)
                },
            });
        if !h.meter {
            c.reply(if forwarded { 200 } else { 401 }, h.close || !forwarded).await;
        } else {
            match parse_metrics(&body) {
                Ok(points) => {
                    if !points.is_empty() {
                        sink(points);
                    }
                    c.reply(200, h.close).await;
                }
                // The collector may still take what the meter cannot read.
                Err(_) => c.reply(if forwarded { 200 } else { 400 }, h.close).await,
            }
        }
        if h.close {
            return;
        }
    }
}

// ── OTLP JSON ─────────────────────────────────────────────────────────────

/// One counter data point, as numbers and string attributes.
#[derive(Debug, Clone, PartialEq)]
pub struct Point {
    pub metric: String,
    pub attrs: BTreeMap<String, String>,
    pub value: f64,
    /// A running total since `start_ns` (else the change since the last export).
    pub cumulative: bool,
    pub start_ns: u64,
}

fn name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= 128 && n.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// An OTLP JSON number: a number or (64-bit integers) a string of digits.
fn number(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) if s.len() <= 32 => s.parse::<f64>().ok(),
        _ => None,
    }
}

fn attrs_into(list: Option<&Value>, out: &mut BTreeMap<String, String>) {
    for a in list.and_then(Value::as_array).into_iter().flatten().take(64) {
        let Some(k) = a.get("key").and_then(Value::as_str).filter(|k| name_ok(k)) else {
            continue;
        };
        let v = &a["value"];
        let s = v
            .get("stringValue")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| number(v.get("intValue")).map(|n| format!("{n}")));
        let Some(s) = s.filter(|s| s.len() <= 256 && !s.chars().any(char::is_control)) else {
            continue;
        };
        if out.len() < ATTRS_MAX || out.contains_key(k) {
            out.insert(k.to_string(), s);
        }
    }
}

/// The counters of an OTLP/HTTP JSON metrics export. Anything that is not a
/// counter, not a number or not sane is left out; a body that is not an
/// export at all is an error.
pub fn parse_metrics(body: &[u8]) -> Result<Vec<Point>, &'static str> {
    let v: Value = serde_json::from_slice(body).map_err(|_| "not JSON")?;
    let rms = v
        .get("resourceMetrics")
        .and_then(Value::as_array)
        .ok_or("not a metrics export")?;
    let mut out = vec![];
    for rm in rms {
        let mut base = BTreeMap::new();
        attrs_into(rm.pointer("/resource/attributes"), &mut base);
        let scopes = rm
            .get("scopeMetrics")
            .or_else(|| rm.get("instrumentationLibraryMetrics"))
            .and_then(Value::as_array);
        for sm in scopes.into_iter().flatten() {
            for m in sm.get("metrics").and_then(Value::as_array).into_iter().flatten() {
                let Some(name) = m.get("name").and_then(Value::as_str).filter(|n| name_ok(n)) else {
                    continue;
                };
                let Some(sum) = m.get("sum") else { continue };
                let cumulative = match sum.get("aggregationTemporality") {
                    Some(Value::Number(n)) => n.as_u64() == Some(2),
                    Some(Value::String(s)) => s == "AGGREGATION_TEMPORALITY_CUMULATIVE",
                    _ => false,
                };
                for dp in sum.get("dataPoints").and_then(Value::as_array).into_iter().flatten() {
                    if out.len() >= POINTS_MAX {
                        return Ok(out);
                    }
                    let Some(value) = number(dp.get("asDouble")).or_else(|| number(dp.get("asInt"))) else {
                        continue;
                    };
                    if !value.is_finite() || value < 0.0 {
                        continue;
                    }
                    let mut attrs = base.clone();
                    attrs_into(dp.get("attributes"), &mut attrs);
                    out.push(Point {
                        metric: name.to_string(),
                        attrs,
                        value,
                        cumulative,
                        start_ns: number(dp.get("startTimeUnixNano")).map_or(0, |n| n as u64),
                    });
                }
            }
        }
    }
    Ok(out)
}

/// Turns running totals into changes (delta points pass as they are).
#[derive(Default)]
pub struct Meter {
    last: HashMap<String, f64>,
}

impl Meter {
    /// What this point adds. A cumulative total that went down started over.
    pub fn delta(&mut self, p: &Point) -> f64 {
        if !p.cumulative {
            return p.value;
        }
        let mut key = format!("{}\0{}", p.metric, p.start_ns);
        for (k, v) in &p.attrs {
            key.push('\0');
            key.push_str(k);
            key.push('=');
            key.push_str(v);
        }
        if !self.last.contains_key(&key) && self.last.len() >= SERIES_MAX {
            self.last.clear();
        }
        let before = self.last.insert(key, p.value);
        match before {
            Some(b) if p.value >= b => p.value - b,
            _ => p.value,
        }
    }
}

/// What a plugin's points add up to for one agent session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Add {
    pub session: String,
    pub tokens: u64,
    pub cost_usd: f64,
}

/// The plugin's counters in `points`, by session (attribute `o.session`).
pub fn tally(o: &UsageOtlp, points: &[Point], meter: &mut Meter) -> Vec<Add> {
    let mut by: BTreeMap<String, Add> = BTreeMap::new();
    for p in points {
        let is_cost = o.cost.as_deref() == Some(p.metric.as_str());
        let is_tokens = o.tokens.as_deref() == Some(p.metric.as_str());
        if !is_cost && !is_tokens {
            continue;
        }
        let Some(session) = p.attrs.get(&o.session).filter(|s| !s.is_empty() && s.len() <= 128) else {
            continue;
        };
        let d = meter.delta(p);
        let a = by.entry(session.clone()).or_insert_with(|| Add {
            session: session.clone(),
            ..Default::default()
        });
        if is_cost && d <= COST_POINT_MAX {
            a.cost_usd += d;
        }
        if is_tokens && d <= TOKENS_POINT_MAX {
            a.tokens = a.tokens.saturating_add(d.round() as u64);
        }
    }
    by.into_values().filter(|a| a.tokens > 0 || a.cost_usd > 0.0).collect()
}

// ── the agent's launch ────────────────────────────────────────────────────

fn set(v: Option<String>) -> bool {
    v.is_some_and(|v| !v.trim().is_empty())
}

/// Has the person telemetry of their own for this agent? Any `own_env` in
/// `lookup` (the runner's and the terminal's environment) or in the `env`
/// object of one of `own_settings`.
pub fn user_owns(o: &UsageOtlp, lookup: &dyn Fn(&str) -> Option<String>, home: &Path) -> bool {
    if o.own_env.iter().any(|k| set(lookup(k))) {
        return true;
    }
    o.own_settings.iter().any(|f| {
        let Some(rest) = f.strip_prefix("{home}/") else {
            return false;
        };
        let v: Option<Value> = std::fs::read(home.join(rest))
            .ok()
            .filter(|b| b.len() <= 1024 * 1024)
            .and_then(|b| serde_json::from_slice(&b).ok());
        v.as_ref()
            .and_then(|v| v.get("env"))
            .and_then(Value::as_object)
            .is_some_and(|env| {
                o.own_env
                    .iter()
                    .any(|k| env.get(k).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()))
            })
    })
}

/// Is the agent's login pay per use (`metered_env` set)?
pub fn metered(o: &UsageOtlp, lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    o.metered_env.iter().any(|k| set(lookup(k)))
}

/// The plugin's `env`, with the receiver filled in.
pub fn launch_env(o: &UsageOtlp, t: &Target) -> Map<String, Value> {
    o.env
        .iter()
        .map(|(k, v)| {
            let v = v
                .replace("{otlp.endpoint}", &t.endpoint)
                .replace("{otlp.token}", &t.token);
            (k.clone(), Value::String(v))
        })
        .collect()
}

#[cfg(test)]
#[path = "otlp_tests.rs"]
mod tests;
