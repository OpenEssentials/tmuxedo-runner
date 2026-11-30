//! Live previews (docs/protocol.md "Live previews", design
//! previews-and-schedules.md §6.1): offer the ports a session's processes
//! listen on, and carry the gateway's per-request streams to them.
//!
//! A worker task of its own: the gateway connection hands it the preview
//! frames straight from the socket (crate::gateway), the daemon hands it the
//! panes' own pids when they change, and each stream is a task with one TCP
//! connection.
//!
//! THE CONNECT (SSRF). A stream connects to `127.0.0.1:<port>` (else
//! `[::1]:<port>`) only, and only when `(session, port)` is offered at that
//! moment. Nothing from the browser reaches the connect call: the gateway
//! sends a stream number, a session and a port, and the bytes are passed
//! through unread. When a port stops being offered its streams end (`gone`).

pub mod detect;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tmuxedo_protocol::preview::{self as wire, PreviewCtl, PreviewFrame};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

/// The worker's inbox size.
pub const CHANNEL: usize = 512;
/// How long a connect to the dev server may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Bytes read from the dev server at a time (one frame).
const READ_CHUNK: usize = 64 * 1024;
/// How long an agent's ask for a port not offered yet is kept.
pub const ASK_KEEP: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct Options {
    /// Off with `TMUXEDO_PREVIEW=0` (and on any OS without detection).
    pub enabled: bool,
    pub max_streams: usize,
    pub rate: u32,
    pub max_response: u64,
    /// An HTTP stream with no bytes either way this long ends (`idle`).
    pub idle: Duration,
    /// How often the ports are looked at.
    pub interval: Duration,
    /// Looks in a row a port must be missing before it is gone.
    pub gone_after: u8,
    /// `/proc` (tests: a fake one).
    pub proc_root: PathBuf,
}

impl Options {
    pub fn from_env() -> Self {
        let num = |k: &str| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .filter(|v| *v > 0)
        };
        Self {
            enabled: cfg!(any(target_os = "linux", target_os = "macos"))
                && std::env::var("TMUXEDO_PREVIEW").map_or(true, |v| v.trim() != "0"),
            max_streams: num("TMUXEDO_PREVIEW_STREAMS").map_or(wire::MAX_STREAMS, |v| v.min(1000) as usize),
            rate: num("TMUXEDO_PREVIEW_RATE").map_or(wire::RATE, |v| v.min(10_000) as u32),
            max_response: num("TMUXEDO_PREVIEW_MAX_RESPONSE").unwrap_or(wire::MAX_RESPONSE_BYTES),
            idle: Duration::from_secs(120),
            interval: Duration::from_millis(1500),
            gone_after: 2,
            proc_root: PathBuf::from("/proc"),
        }
    }
}

/// What the worker is told.
#[derive(Debug)]
pub enum Msg {
    /// A gateway connection's outbound queue (None: it went away).
    Link(Option<mpsc::Sender<Message>>),
    /// The gateway admitted us: say every offered port again.
    Welcomed,
    /// The live panes: `(pane id, the pane's own pid)`.
    Panes(Vec<(String, u32)>),
    /// Each pane's folder (`place`, the last part of its cwd), by pane id.
    Places(HashMap<String, String>),
    /// An agent in `session` asks the person to look at `port` (D-PS4 (b));
    /// `reply` hears whether the port is offered now (else the ask waits [`ASK_KEEP`]).
    Ask {
        session: String,
        port: u16,
        name: Option<String>,
        reply: Option<tokio::sync::oneshot::Sender<bool>>,
    },
    Ctl(PreviewCtl),
    Data(PreviewFrame),
    /// A scan finished (internal).
    Scanned(Vec<detect::Found>),
    /// A stream's task ended (internal).
    Done(u32),
}

/// What a stream's task hears.
#[derive(Debug)]
enum In {
    Data(Vec<u8>),
    Ack(u64),
    /// The gateway ended it: close without a word.
    End,
    /// End it and tell the gateway why (`gone`).
    Stop(&'static str),
}

type Key = (String, u16);

struct Offer {
    name: String,
    missing: u8,
    /// The pane's folder when the port was first seen.
    place: Option<String>,
    /// An agent asked the person to look (`preview.ask`).
    asked: bool,
}

impl Offer {
    fn frame(&self, k: &Key) -> String {
        wire::available(&k.0, k.1, &self.name, self.place.as_deref(), self.asked)
    }
}

struct Slot {
    key: Key,
    tx: mpsc::UnboundedSender<In>,
}

struct Bucket {
    tokens: f64,
    at: Instant,
}

pub struct Worker {
    opts: Options,
    me: mpsc::Sender<Msg>,
    out: Option<mpsc::Sender<Message>>,
    welcomed: bool,
    panes: Vec<(String, u32)>,
    places: HashMap<String, String>,
    offers: BTreeMap<Key, Offer>,
    /// Asks for ports not offered yet: the name asked for, and when.
    asks: HashMap<Key, (Option<String>, Instant)>,
    streams: HashMap<u32, Slot>,
    buckets: HashMap<Key, Bucket>,
    scanning: bool,
}

/// Start the worker; returns its inbox.
pub fn spawn(opts: Options) -> mpsc::Sender<Msg> {
    let (tx, mut rx) = mpsc::channel(CHANNEL);
    let mut w = Worker {
        opts,
        me: tx.clone(),
        out: None,
        welcomed: false,
        panes: Vec::new(),
        places: HashMap::new(),
        offers: BTreeMap::new(),
        asks: HashMap::new(),
        streams: HashMap::new(),
        buckets: HashMap::new(),
        scanning: false,
    };
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(w.opts.interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                m = rx.recv() => match m {
                    Some(m) => w.on(m).await,
                    None => return,
                },
                _ = tick.tick() => w.scan(),
            }
        }
    });
    tx
}

impl Worker {
    async fn send(&self, text: String) {
        if let (Some(out), true) = (&self.out, self.welcomed) {
            let _ = out.send(Message::Text(text.into())).await;
        }
    }

    fn scan(&mut self) {
        if self.scanning || (self.panes.is_empty() && self.offers.is_empty()) {
            return;
        }
        self.scanning = true;
        let (root, panes, me) = (self.opts.proc_root.clone(), self.panes.clone(), self.me.clone());
        tokio::spawn(async move {
            let found = tokio::task::spawn_blocking(move || detect::scan(&root, &panes))
                .await
                .unwrap_or_default();
            let _ = me.send(Msg::Scanned(found)).await;
        });
    }

    async fn on(&mut self, m: Msg) {
        match m {
            Msg::Link(out) => {
                // Streams belong to the connection they were opened on.
                for (_, s) in self.streams.drain() {
                    let _ = s.tx.send(In::End);
                }
                self.out = out;
                self.welcomed = false;
            }
            Msg::Welcomed => {
                self.welcomed = true;
                let all: Vec<String> = self.offers.iter().map(|(k, o)| o.frame(k)).collect();
                for t in all {
                    self.send(t).await;
                }
            }
            Msg::Panes(p) => {
                self.panes = p;
                self.scan();
            }
            Msg::Places(p) => self.places = p,
            Msg::Ask {
                session,
                port,
                name,
                reply,
            } => {
                let name = name.map(|n| wire::display_name(&[], &n, port));
                let key = (session, port);
                let offered = match self.offers.get_mut(&key) {
                    Some(o) => {
                        o.asked = true;
                        if let Some(n) = name {
                            o.name = n;
                        }
                        let f = o.frame(&key);
                        self.send(f).await;
                        true
                    }
                    None => {
                        let now = Instant::now();
                        self.asks.retain(|_, (_, at)| now.duration_since(*at) < ASK_KEEP);
                        if self.asks.len() < 256 {
                            self.asks.insert(key, (name, now));
                        }
                        false
                    }
                };
                if let Some(r) = reply {
                    let _ = r.send(offered);
                }
            }
            Msg::Scanned(found) => {
                self.scanning = false;
                self.apply(found).await;
            }
            Msg::Done(stream) => {
                self.streams.remove(&stream);
            }
            Msg::Data(f) => {
                if let Some(s) = self.streams.get(&f.stream) {
                    let _ = s.tx.send(In::Data(f.payload));
                }
            }
            Msg::Ctl(PreviewCtl::Ack { stream, offset }) => {
                if let Some(s) = self.streams.get(&stream) {
                    let _ = s.tx.send(In::Ack(offset));
                }
            }
            Msg::Ctl(PreviewCtl::End { stream, .. }) => {
                if let Some(s) = self.streams.remove(&stream) {
                    let _ = s.tx.send(In::End);
                }
            }
            Msg::Ctl(PreviewCtl::Open {
                stream,
                session,
                port,
                ws,
            }) => self.open(stream, session, port, ws).await,
        }
    }

    /// A finished scan: new ports are offered, ports missing `gone_after` looks in a row are gone.
    async fn apply(&mut self, found: Vec<detect::Found>) {
        let mut seen: HashMap<Key, String> = found.into_iter().map(|f| ((f.session, f.port), f.name)).collect();
        let mut gone = Vec::new();
        for (k, o) in self.offers.iter_mut() {
            if seen.remove(k).is_some() {
                o.missing = 0;
            } else {
                o.missing += 1;
                if o.missing >= self.opts.gone_after {
                    gone.push(k.clone());
                }
            }
        }
        for k in gone {
            self.offers.remove(&k);
            self.buckets.remove(&k);
            let ids: Vec<u32> = self
                .streams
                .iter()
                .filter(|(_, s)| s.key == k)
                .map(|(id, _)| *id)
                .collect();
            for id in ids {
                if let Some(s) = self.streams.remove(&id) {
                    let _ = s.tx.send(In::Stop("gone"));
                }
            }
            crate::log!("preview: port {} in {} closed", k.1, k.0);
            self.send(wire::gone(&k.0, k.1)).await;
        }
        for (k, name) in seen {
            crate::log!("preview: offering port {} in {} ({name})", k.1, k.0);
            let ask = self.asks.remove(&k).filter(|(_, at)| at.elapsed() < ASK_KEEP);
            let o = Offer {
                name: ask.as_ref().and_then(|(n, _)| n.clone()).unwrap_or(name),
                missing: 0,
                place: self.places.get(&k.0).cloned(),
                asked: ask.is_some(),
            };
            self.send(o.frame(&k)).await;
            self.offers.insert(k, o);
        }
    }

    /// Take one new stream from the port's bucket; false = too fast.
    fn take(&mut self, k: &Key) -> bool {
        let now = Instant::now();
        let rate = self.opts.rate as f64;
        let b = self
            .buckets
            .entry(k.clone())
            .or_insert(Bucket { tokens: rate, at: now });
        b.tokens = (b.tokens + now.duration_since(b.at).as_secs_f64() * rate).min(rate);
        b.at = now;
        if b.tokens < 1.0 {
            return false;
        }
        b.tokens -= 1.0;
        true
    }

    async fn open(&mut self, stream: u32, session: String, port: u16, ws: bool) {
        let Some(out) = self.out.clone() else { return };
        let key = (session.clone(), port);
        let refuse = if !self.offers.contains_key(&key) {
            Some("not_offered")
        } else if self.streams.contains_key(&stream) {
            Some("connect_failed")
        } else if self.streams.values().filter(|s| s.key == key).count() >= self.opts.max_streams {
            Some("too_many_streams")
        } else if !self.take(&key) {
            Some("rate_limited")
        } else {
            None
        };
        if let Some(code) = refuse {
            let _ = out.send(Message::Text(wire::opened(stream, Some(code)).into())).await;
            return;
        }
        let (tx, rx) = mpsc::unbounded_channel();
        self.streams.insert(stream, Slot { key, tx });
        let limits = Limits {
            max_response: if ws { None } else { Some(self.opts.max_response) },
            idle: (!ws).then_some(self.opts.idle),
        };
        let me = self.me.clone();
        tokio::spawn(async move {
            run_stream(stream, session, port, limits, out, rx).await;
            let _ = me.send(Msg::Done(stream)).await;
        });
    }
}

struct Limits {
    max_response: Option<u64>,
    idle: Option<Duration>,
}

/// Connect to the offered port on loopback: IPv4 first, then IPv6.
async fn connect(port: u16) -> Option<TcpStream> {
    for addr in [
        std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port)),
    ] {
        if let Ok(Ok(s)) = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            let _ = s.set_nodelay(true);
            return Some(s);
        }
    }
    None
}

async fn run_stream(
    stream: u32,
    session: String,
    port: u16,
    limits: Limits,
    out: mpsc::Sender<Message>,
    mut rx: mpsc::UnboundedReceiver<In>,
) {
    let text = |t: String| Message::Text(t.into());
    let Some(tcp) = connect(port).await else {
        let _ = out.send(text(wire::opened(stream, Some("connect_failed")))).await;
        return;
    };
    if out.send(text(wire::opened(stream, None))).await.is_err() {
        return;
    }
    let (mut rd, mut wr) = tcp.into_split();
    let mut buf = vec![0u8; READ_CHUNK];
    let mut pending: Vec<u8> = Vec::new();
    let (mut sent, mut acked, mut written, mut ack_sent) = (0u64, 0u64, 0u64, 0u64);
    let mut last = tokio::time::Instant::now();
    let end = |reason: &str| text(wire::end(stream, reason));
    loop {
        let idle_at = last + limits.idle.unwrap_or(Duration::from_secs(365 * 24 * 3600));
        tokio::select! {
            m = rx.recv() => match m {
                Some(In::Data(b)) => { pending.extend_from_slice(&b); last = tokio::time::Instant::now(); }
                Some(In::Ack(o)) => acked = acked.max(o.min(sent)),
                Some(In::End) | None => return,
                Some(In::Stop(reason)) => { let _ = out.send(end(reason)).await; return; }
            },
            r = wr.write(&pending), if !pending.is_empty() => match r {
                Ok(n) if n > 0 => {
                    pending.drain(..n);
                    written += n as u64;
                    last = tokio::time::Instant::now();
                    if written - ack_sent >= wire::ACK_EVERY || (pending.is_empty() && written > ack_sent) {
                        ack_sent = written;
                        if out.send(text(wire::ack(stream, written))).await.is_err() { return; }
                    }
                }
                _ => { let _ = out.send(end("closed")).await; return; }
            },
            r = rd.read(&mut buf), if sent - acked < wire::WINDOW => match r {
                Ok(0) => { let _ = out.send(end("closed")).await; return; }
                Ok(n) => {
                    let f = PreviewFrame { stream, session: session.clone(), offset: sent, payload: buf[..n].to_vec() };
                    sent += n as u64;
                    last = tokio::time::Instant::now();
                    let Some(bytes) = f.encode() else { return };
                    if out.send(Message::Binary(bytes.into())).await.is_err() { return; }
                    if limits.max_response.is_some_and(|m| sent > m) {
                        let _ = out.send(end("too_large")).await;
                        return;
                    }
                }
                Err(_) => { let _ = out.send(end("error")).await; return; }
            },
            _ = tokio::time::sleep_until(idle_at), if limits.idle.is_some() => {
                let _ = out.send(end("idle")).await;
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
