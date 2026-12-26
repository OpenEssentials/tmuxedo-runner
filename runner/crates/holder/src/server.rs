//! The holder process. Small and boring on purpose: plain threads, no async.
//!
//! Per pane: a reader thread drains the PTY into a ring with absolute offsets
//! (so the child never blocks, whether or not anybody is attached) and
//! answers stateless terminal queries; a writer thread feeds input; a waiter
//! thread reaps the child and broadcasts its exit.
//!
//! Per connection: a request thread; per attachment, a sender thread that
//! streams the ring from an offset and then live. A slow or dead client only
//! ever blocks its own sender threads.

use crate::platform::{self, ChildSpec, Control, Listener, Spawned, Stream};
use crate::queries::QueryAnswerer;
use crate::wire::{self, Event, ExitInfo, Msg, PaneInfo, Request, SpawnSpec, HOLDER_PROTO};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

pub const DEFAULT_RING: usize = 2 * 1024 * 1024;
const READ_CHUNK: usize = 64 * 1024;
const SEND_CHUNK: usize = 256 * 1024;

/// Environment variables never passed to panes (decision 0001: a Claude
/// launched under an inherited child-session marker disables transcripts).
/// Exact names plus the `CLAUDE_CODE_` prefix: Claude Code keeps adding
/// session variables under that prefix, so it is matched whole. A bare
/// `CLAUDE_` prefix is NOT safe: `CLAUDE_CONFIG_DIR` is the user's own setting
/// and must reach panes. `AI_AGENT` and `CLAUDE_EFFORT` are session markers
/// outside the prefix, so they are listed by name. Keep the claude plugin's
/// `env.scrub` in step (the conformance check enforces it).
pub fn scrubbed_env_key(k: &str) -> bool {
    matches!(k, "CLAUDECODE" | "CLAUDE_PID" | "CLAUDE_EFFORT" | "AI_AGENT") || k.starts_with("CLAUDE_CODE_")
}

pub struct Config {
    pub socket: PathBuf,
    pub ring_capacity: usize,
}

struct Ring {
    buf: VecDeque<u8>,
    end: u64,
    closed: bool,
}

impl Ring {
    fn start(&self) -> u64 {
        self.end - self.buf.len() as u64
    }
}

struct Pane {
    id: String,
    pid: u32,
    argv: Vec<String>,
    cwd: Option<String>,
    size: Mutex<(u16, u16)>,
    ring: Mutex<Ring>,
    cv: Condvar,
    input: Mutex<mpsc::Sender<Vec<u8>>>,
    /// Input chunks sent to the writer and not yet written: a re-exec waits
    /// for none, so no keystroke is left behind in the old process.
    queued: Arc<AtomicUsize>,
    /// The child's terminal (or pipes) and process group (or job object).
    control: Box<dyn Control>,
    pipe: bool,
    /// The spawn's `keep_env` names (kept for the hand-off state).
    keep_env: Vec<String>,
    exited: Mutex<Option<ExitInfo>>,
}

impl Pane {
    fn info(&self) -> PaneInfo {
        let (start, end) = {
            let r = self.ring.lock().unwrap();
            (r.start(), r.end)
        };
        let (cols, rows) = *self.size.lock().unwrap();
        PaneInfo {
            id: self.id.clone(),
            pid: self.pid,
            argv: self.argv.clone(),
            cwd: self.cwd.clone(),
            cols,
            rows,
            start,
            end,
            exited: self.exited.lock().unwrap().clone(),
            pipe: self.pipe,
        }
    }

    fn signal(&self, sig: i32) -> io::Result<()> {
        self.control.signal(sig)
    }

    fn push_input(&self, bytes: Vec<u8>) {
        self.queued.fetch_add(1, Ordering::SeqCst);
        if self.input.lock().unwrap().send(bytes).is_err() {
            self.queued.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

struct Conn {
    out: Mutex<Stream>,
    attachments: Mutex<HashMap<String, Arc<AtomicBool>>>,
    dead: AtomicBool,
}

impl Conn {
    fn send(&self, bytes: &[u8]) -> bool {
        if self.dead.load(Ordering::Relaxed) {
            return false;
        }
        let mut s = self.out.lock().unwrap();
        if wire::write_all(&mut *s, bytes).is_err() {
            self.dead.store(true, Ordering::Relaxed);
            platform::shutdown(&s);
            return false;
        }
        true
    }

    fn event(&self, ev: &Event) -> bool {
        self.send(&wire::encode_json(ev))
    }

    fn cancel_all(&self, panes: &HashMap<String, Arc<Pane>>) {
        let mut a = self.attachments.lock().unwrap();
        for (id, flag) in a.drain() {
            flag.store(true, Ordering::Relaxed);
            if let Some(p) = panes.get(&id) {
                p.cv.notify_all();
            }
        }
    }
}

struct Shared {
    panes: Mutex<HashMap<String, Arc<Pane>>>,
    conns: Mutex<Vec<Arc<Conn>>>,
    ring_capacity: usize,
    /// Parks readers and reapers while a re-exec hands over.
    gate: Gate,
    /// Ops being handled, and whether new ones are refused (a re-exec).
    ops: Mutex<Ops>,
    ops_cv: Condvar,
    /// The listening socket's and the lock's fd numbers while [`run`] serves.
    #[cfg_attr(windows, allow(dead_code))]
    handoff: Mutex<Option<(i32, i32)>>,
}

#[derive(Default)]
struct Ops {
    running: usize,
    updating: bool,
}

impl Shared {
    fn new(ring_capacity: usize) -> Shared {
        Shared {
            panes: Mutex::new(HashMap::new()),
            conns: Mutex::new(Vec::new()),
            ring_capacity,
            gate: Gate::new(),
            ops: Mutex::new(Ops::default()),
            ops_cv: Condvar::new(),
            handoff: Mutex::new(None),
        }
    }

    /// Count an op in, unless a re-exec is under way.
    fn begin_op(&self) -> bool {
        let mut o = self.ops.lock().unwrap();
        if o.updating {
            return false;
        }
        o.running += 1;
        true
    }

    fn end_op(&self) {
        self.ops.lock().unwrap().running -= 1;
        self.ops_cv.notify_all();
    }
}

/// Readers and reapers pass through here. While it is paused, a reader
/// parks before its next read (so every byte it took is in the ring) and a
/// reaper parks before it reaps (so a child that exits stays a zombie the
/// next binary reaps). Only Linux readers can be woken from their wait
/// (poll on a wake pipe); elsewhere nothing pauses, as there is no re-exec.
struct Gate {
    st: Mutex<GateSt>,
    cv: Condvar,
    #[cfg(target_os = "linux")]
    wake: Option<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)>,
}

#[derive(Default)]
struct GateSt {
    paused: bool,
    readers: usize,
    parked: usize,
}

/// A reader counted in by [`Gate::reader`], counted out on drop.
struct ReaderIn<'a>(&'a Gate);

impl Drop for ReaderIn<'_> {
    fn drop(&mut self) {
        self.0.st.lock().unwrap().readers -= 1;
        self.0.cv.notify_all();
    }
}

impl Gate {
    fn new() -> Gate {
        Gate {
            st: Mutex::new(GateSt::default()),
            cv: Condvar::new(),
            #[cfg(target_os = "linux")]
            wake: platform::linux::wake_pipe().ok(),
        }
    }

    fn reader(&self) -> ReaderIn<'_> {
        self.st.lock().unwrap().readers += 1;
        ReaderIn(self)
    }

    /// Park while paused; then, where it can be woken, wait until `fd` has
    /// something to read. Returns when the reader may read.
    // Off Linux nothing can wake the wait, so the loop body runs once.
    #[cfg_attr(not(target_os = "linux"), allow(clippy::never_loop))]
    fn before_read(&self, fd: Option<i32>) {
        loop {
            {
                let mut st = self.st.lock().unwrap();
                if st.paused {
                    st.parked += 1;
                    self.cv.notify_all();
                    while st.paused {
                        st = self.cv.wait(st).unwrap();
                    }
                    st.parked -= 1;
                }
            }
            #[cfg(target_os = "linux")]
            if let (Some(fd), Some((wr, _))) = (fd, self.wake.as_ref()) {
                use std::os::fd::AsRawFd;
                if !platform::linux::wait_readable(fd, wr.as_raw_fd()) {
                    continue;
                }
            }
            let _ = fd;
            return;
        }
    }

    /// Run `reap` (reap the child and record its exit) unless paused; while
    /// paused, wait. The gate is held while it runs, so a pause never comes
    /// between the reap and the record.
    /// Elsewhere the reaper blocks inside `reap` (nothing pauses there), so
    /// it must not hold the gate.
    fn reap<R>(&self, reap: impl FnOnce() -> R) -> R {
        if !cfg!(target_os = "linux") {
            return reap();
        }
        let mut st = self.st.lock().unwrap();
        while st.paused {
            st = self.cv.wait(st).unwrap();
        }
        reap()
    }

    /// Stop every reader before its next read. Err (and nothing paused)
    /// when some reader does not park in time: it is in a read that cannot
    /// be woken.
    #[cfg(target_os = "linux")]
    fn pause(&self, within: Duration) -> Result<(), String> {
        use std::time::Instant;
        let Some((_, ww)) = self.wake.as_ref() else {
            return Err("no wake pipe: readers cannot be paused".into());
        };
        let until = Instant::now() + within;
        let mut st = self.st.lock().unwrap();
        st.paused = true;
        platform::linux::wake(ww);
        while st.parked < st.readers {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let (parked, readers) = (st.parked, st.readers);
                drop(st);
                self.resume();
                return Err(format!("only {parked} of {readers} pane readers stopped in time"));
            }
            st = self.cv.wait_timeout(st, left).unwrap().0;
        }
        Ok(())
    }

    /// Let readers and reapers go on (a re-exec that failed).
    #[cfg(target_os = "linux")]
    fn resume(&self) {
        let mut st = self.st.lock().unwrap();
        if let Some((rd, _)) = self.wake.as_ref() {
            platform::linux::drain(rd);
        }
        st.paused = false;
        drop(st);
        self.cv.notify_all();
    }
}

pub struct Bound {
    listener: Listener,
    _lock: platform::BindGuard,
    shared: Arc<Shared>,
}

/// Bind the socket (0600) under an exclusive lock. Separate from [`run`] so a
/// caller can report readiness only once the socket exists.
pub fn bind(cfg: &Config) -> io::Result<Bound> {
    let (listener, lock) = platform::bind_holder(&cfg.socket)?;
    Ok(Bound {
        listener,
        _lock: lock,
        shared: Arc::new(Shared::new(cfg.ring_capacity.max(1024))),
    })
}

/// Serve forever.
pub fn run(bound: Bound) -> io::Result<()> {
    let Bound {
        listener,
        _lock,
        shared,
    } = bound;
    // Here and not at bind: a holder resumed from an older one comes this way too.
    #[cfg(unix)]
    {
        platform::raise_fd_limit();
        *shared.handoff.lock().unwrap() = Some(platform::handoff_fds(&listener, &_lock));
    }
    for conn in listener.incoming() {
        let Ok(conn) = conn else { continue };
        let shared = shared.clone();
        thread::spawn(move || serve_conn(shared, conn));
    }
    Ok(())
}

fn serve_conn(shared: Arc<Shared>, stream: Stream) {
    let Ok(out) = stream.try_clone() else { return };
    let conn = Arc::new(Conn {
        out: Mutex::new(out),
        attachments: Mutex::new(HashMap::new()),
        dead: AtomicBool::new(false),
    });
    let mut rd = io::BufReader::new(stream);

    // Versioned handshake.
    match wire::read_msg(&mut rd) {
        Ok(Msg::Json(j)) => match serde_json::from_slice::<Request>(&j) {
            Ok(Request::Hello { proto, .. }) if proto == HOLDER_PROTO => {
                conn.event(&Event::Hello {
                    proto: HOLDER_PROTO,
                    version: crate::VERSION.into(),
                    pid: std::process::id(),
                    build: Some(crate::BUILD.into()),
                    features: wire::HOLDER_FEATURES.iter().map(|f| f.to_string()).collect(),
                    state_version: Some(crate::state::STATE_VERSION),
                });
            }
            Ok(Request::Hello { proto, .. }) => {
                conn.event(&Event::Error {
                    rid: 0,
                    message: format!("holder speaks protocol {HOLDER_PROTO}, client {proto}"),
                });
                return;
            }
            Ok(_) => return,
            Err(e) => {
                // A hello with a field this holder does not know: say which.
                conn.event(&refusal(&j, &e));
                return;
            }
        },
        _ => return,
    }
    shared.conns.lock().unwrap().push(conn.clone());

    loop {
        match wire::read_msg(&mut rd) {
            Ok(Msg::Json(j)) => match serde_json::from_slice::<Request>(&j) {
                Ok(Request::Reexec { rid, exe }) => {
                    // Returns only when the re-exec did not happen.
                    let message = reexec(&shared, Path::new(&exe));
                    log_line(&format!("re-exec into {exe} refused, carrying on: {message}"));
                    conn.event(&Event::Error { rid, message });
                }
                Ok(req) if shared.begin_op() => {
                    handle(&shared, &conn, req);
                    shared.end_op();
                }
                Ok(req) => {
                    let rid = req_rid(&req);
                    conn.event(&Event::Error {
                        rid,
                        message: "holder is updating: try again on a new connection".into(),
                    });
                }
                // An op or a field this holder does not know is refused,
                // naming it, never ignored: a caller built for a newer holder
                // then fails loudly here instead of getting the old behaviour.
                Err(e) => {
                    conn.event(&refusal(&j, &e));
                }
            },
            Ok(Msg::Data { id, bytes, .. }) => {
                let pane = shared.panes.lock().unwrap().get(&id).cloned();
                if let Some(p) = pane {
                    p.push_input(bytes);
                }
            }
            Err(_) => break,
        }
    }
    conn.dead.store(true, Ordering::Relaxed);
    let panes = shared.panes.lock().unwrap().clone();
    conn.cancel_all(&panes);
    shared.conns.lock().unwrap().retain(|c| !Arc::ptr_eq(c, &conn));
}

/// The error a request this holder cannot read gets: serde's message names
/// the unknown op (`unknown variant`) or field (`unknown field`). The `rid`
/// is read from the raw JSON so the caller's waiter gets the answer.
fn refusal(raw: &[u8], e: &serde_json::Error) -> Event {
    let v: Option<serde_json::Value> = serde_json::from_slice(raw).ok();
    let rid = v
        .as_ref()
        .and_then(|v| v.get("rid"))
        .and_then(|r| r.as_u64())
        .unwrap_or(0);
    let op = v
        .as_ref()
        .and_then(|v| v.get("op"))
        .and_then(|o| o.as_str())
        .unwrap_or("?")
        .to_string();
    Event::Error {
        rid,
        message: format!("holder refused op {op}: {e}"),
    }
}

/// The `rid` a request carries (0 for those that carry none).
fn req_rid(req: &Request) -> u64 {
    match req {
        Request::Spawn { rid, .. }
        | Request::SpawnPipe { rid, .. }
        | Request::List { rid }
        | Request::Attach { rid, .. }
        | Request::Kill { rid, .. }
        | Request::Remove { rid, .. }
        | Request::PaneOf { rid, .. }
        | Request::Reexec { rid, .. } => *rid,
        Request::Hello { .. } | Request::Detach { .. } | Request::Resize { .. } => 0,
    }
}

/// One line on the holder's stderr (its log under the service).
fn log_line(msg: &str) {
    eprintln!("holder (pid {}): {msg}", std::process::id());
}

fn handle(shared: &Arc<Shared>, conn: &Arc<Conn>, req: Request) {
    match req {
        Request::Hello { .. } => {}
        // Taken in serve_conn, before ops are counted.
        Request::Reexec { .. } => {}
        Request::Spawn { rid, spec } => match spawn(shared, spec) {
            Ok(pid) => {
                conn.event(&Event::Ok {
                    rid,
                    data: json!({ "pid": pid }),
                });
            }
            Err(e) => {
                conn.event(&Event::Error {
                    rid,
                    message: e.to_string(),
                });
            }
        },
        Request::SpawnPipe { rid, spec, stderr } => match spawn_pipe(shared, spec, stderr) {
            Ok(pid) => {
                conn.event(&Event::Ok {
                    rid,
                    data: json!({ "pid": pid, "pipe": true }),
                });
            }
            Err(e) => {
                conn.event(&Event::Error {
                    rid,
                    message: e.to_string(),
                });
            }
        },
        Request::List { rid } => {
            let mut panes: Vec<PaneInfo> = shared.panes.lock().unwrap().values().map(|p| p.info()).collect();
            panes.sort_by(|a, b| a.id.cmp(&b.id));
            conn.event(&Event::Ok {
                rid,
                data: json!({ "panes": panes }),
            });
        }
        Request::Attach { rid, id, from } => {
            let pane = shared.panes.lock().unwrap().get(&id).cloned();
            let Some(pane) = pane else {
                conn.event(&Event::Error {
                    rid,
                    message: format!("no pane {id}"),
                });
                return;
            };
            let (pos, gap, end) = {
                let r = pane.ring.lock().unwrap();
                if from < r.start() {
                    (r.start(), true, r.end)
                } else {
                    (from.min(r.end), false, r.end)
                }
            };
            // Replace any previous attachment of this pane on this connection.
            let cancel = Arc::new(AtomicBool::new(false));
            if let Some(old) = conn.attachments.lock().unwrap().insert(id.clone(), cancel.clone()) {
                old.store(true, Ordering::Relaxed);
                pane.cv.notify_all();
            }
            conn.event(&Event::Attached {
                rid,
                id,
                from: pos,
                gap,
                end,
            });
            let conn = conn.clone();
            thread::spawn(move || stream_pane(pane, conn, pos, cancel));
        }
        Request::Detach { id } => {
            if let Some(flag) = conn.attachments.lock().unwrap().remove(&id) {
                flag.store(true, Ordering::Relaxed);
                if let Some(p) = shared.panes.lock().unwrap().get(&id) {
                    p.cv.notify_all();
                }
            }
        }
        Request::Resize { id, cols, rows } => {
            if let Some(p) = shared.panes.lock().unwrap().get(&id) {
                let (cols, rows) = clamp_size(cols, rows);
                if !p.pipe {
                    *p.size.lock().unwrap() = (cols, rows);
                    let _ = p.control.resize(cols, rows);
                }
            }
        }
        Request::Kill { rid, id, signal } => {
            let pane = shared.panes.lock().unwrap().get(&id).cloned();
            let res = match pane {
                Some(p) => p.signal(signal).map_err(|e| e.to_string()),
                None => Err(format!("no pane {id}")),
            };
            conn.event(&match res {
                Ok(()) => Event::Ok { rid, data: json!({}) },
                Err(message) => Event::Error { rid, message },
            });
        }
        Request::PaneOf { rid, pid } => {
            let panes = shared.panes.lock().unwrap().clone();
            conn.event(&Event::Ok {
                rid,
                data: json!({ "id": pane_of(panes.values().map(|p| p.as_ref()), pid) }),
            });
        }
        Request::Remove { rid, id } => {
            let mut panes = shared.panes.lock().unwrap();
            let ev = match panes.get(&id) {
                Some(p) if p.exited.lock().unwrap().is_none() => Event::Error {
                    rid,
                    message: format!("pane {id} is still running"),
                },
                Some(_) => {
                    if let Some(p) = panes.remove(&id) {
                        p.ring.lock().unwrap().closed = true;
                        p.cv.notify_all();
                    }
                    Event::Ok { rid, data: json!({}) }
                }
                None => Event::Ok { rid, data: json!({}) },
            };
            drop(panes);
            conn.event(&ev);
        }
    }
}

/// The live pane `pid` belongs to. The pane's own process counts at once;
/// otherwise its group (job or session) decides. Exited panes never match:
/// their pid may already belong to someone else.
fn pane_of<'a>(panes: impl Iterator<Item = &'a Pane>, pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let live: Vec<&Pane> = panes.filter(|p| p.exited.lock().unwrap().is_none()).collect();
    live.iter()
        .find(|p| p.pid == pid)
        .or_else(|| live.iter().find(|p| p.control.contains(pid)))
        .map(|p| p.id.clone())
}

fn stream_pane(pane: Arc<Pane>, conn: Arc<Conn>, mut pos: u64, cancel: Arc<AtomicBool>) {
    loop {
        let (offset, chunk) = {
            let mut r = pane.ring.lock().unwrap();
            loop {
                if cancel.load(Ordering::Relaxed) || conn.dead.load(Ordering::Relaxed) {
                    return;
                }
                if r.end > pos {
                    break;
                }
                if r.closed {
                    return;
                }
                r = pane.cv.wait_timeout(r, Duration::from_millis(500)).unwrap().0;
            }
            // Fell behind the ring: skip ahead. The jump in offsets tells the
            // client bytes were lost.
            if pos < r.start() {
                pos = r.start();
            }
            let skip = (pos - r.start()) as usize;
            let n = ((r.end - pos) as usize).min(SEND_CHUNK);
            let (a, b) = r.buf.as_slices();
            let mut chunk = Vec::with_capacity(n);
            if skip < a.len() {
                let take = n.min(a.len() - skip);
                chunk.extend_from_slice(&a[skip..skip + take]);
                chunk.extend_from_slice(&b[..n - take]);
            } else {
                let s = skip - a.len();
                chunk.extend_from_slice(&b[s..s + n]);
            }
            (pos, chunk)
        };
        if !conn.send(&wire::encode_data(&pane.id, offset, &chunk)) {
            return;
        }
        pos = offset + chunk.len() as u64;
    }
}

fn check_free(shared: &Arc<Shared>, spec: &SpawnSpec) -> io::Result<()> {
    let panes = shared.panes.lock().unwrap();
    if let Some(p) = panes.get(&spec.id) {
        if p.exited.lock().unwrap().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("pane {} is running", spec.id),
            ));
        }
    }
    if spec.argv.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty argv"));
    }
    Ok(())
}

/// The child's environment: ours plus the spec's, minus the scrubbed names,
/// except the spec's own `keep_env` names (set only from the spec, never inherited).
fn child_env(spec: &SpawnSpec) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = std::env::vars().collect();
    env.extend(spec.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    env.retain(|(k, _)| !scrubbed_env_key(k));
    for k in &spec.keep_env {
        if let Some(v) = spec.env.get(k) {
            env.retain(|(x, _)| x != k);
            env.push((k.clone(), v.clone()));
        }
    }
    env
}

/// A pane's size as the PTY (or pseudoconsole) gets it: 1 to 1000 each way.
fn clamp_size(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(1, 1000), rows.clamp(1, 1000))
}

/// A pipe child (see [`wire::Request::SpawnPipe`]).
fn spawn_pipe(shared: &Arc<Shared>, spec: SpawnSpec, stderr: Option<String>) -> io::Result<u32> {
    check_free(shared, &spec)?;
    let env = child_env(&spec);
    let child = platform::spawn_pipe(
        &ChildSpec {
            argv: &spec.argv,
            env: &env,
            cwd: spec.cwd.as_deref(),
        },
        stderr.as_deref().map(Path::new),
    )?;
    let size = clamp_size(spec.cols, spec.rows);
    Ok(start(shared, spec, size, child, true))
}

/// A terminal pane (see [`wire::Request::Spawn`]).
fn spawn(shared: &Arc<Shared>, spec: SpawnSpec) -> io::Result<u32> {
    check_free(shared, &spec)?;
    let (cols, rows) = clamp_size(spec.cols, spec.rows);
    let mut env = child_env(&spec);
    if !spec.env.contains_key("TERM") {
        env.push(("TERM".into(), "xterm-256color".into()));
    }
    if !spec.env.contains_key("COLORTERM") {
        env.push(("COLORTERM".into(), "truecolor".into()));
    }
    let child = platform::spawn_pane(
        &ChildSpec {
            argv: &spec.argv,
            env: &env,
            cwd: spec.cwd.as_deref(),
        },
        cols,
        rows,
    )?;
    Ok(start(shared, spec, (cols, rows), child, false))
}

/// Register a started child as a pane and run its threads: input, output
/// into the ring (a terminal's queries answered), and the exit broadcast.
fn start(shared: &Arc<Shared>, spec: SpawnSpec, size: (u16, u16), child: Spawned, pipe: bool) -> u32 {
    let meta = Meta {
        id: spec.id,
        argv: spec.argv,
        cwd: spec.cwd,
        keep_env: spec.keep_env,
        size,
        pipe,
    };
    let ring = Ring {
        buf: VecDeque::with_capacity(64 * 1024),
        end: 0,
        closed: false,
    };
    start_with(shared, meta, child, ring)
}

/// What a pane is, apart from its child and its ring.
struct Meta {
    id: String,
    argv: Vec<String>,
    cwd: Option<String>,
    keep_env: Vec<String>,
    size: (u16, u16),
    pipe: bool,
}

/// [`start`] with a ring that may already hold output (a resumed pane).
fn start_with(shared: &Arc<Shared>, meta: Meta, child: Spawned, ring: Ring) -> u32 {
    let Spawned {
        pid,
        mut reader,
        mut writer,
        control,
        wait,
    } = child;
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
    let pipe = meta.pipe;
    let queued = Arc::new(AtomicUsize::new(0));
    // The fd the reader waits on (Linux: so a re-exec can park it between
    // reads): the PTY master, or the pipe child's stdout.
    let read_fd = {
        let f = control.handoff_fds();
        if pipe {
            f.stdout
        } else {
            f.master
        }
    };

    let pane = Arc::new(Pane {
        id: meta.id.clone(),
        pid,
        argv: meta.argv,
        cwd: meta.cwd,
        size: Mutex::new(meta.size),
        ring: Mutex::new(ring),
        cv: Condvar::new(),
        input: Mutex::new(in_tx.clone()),
        queued: queued.clone(),
        control,
        pipe,
        keep_env: meta.keep_env,
        exited: Mutex::new(None),
    });

    // Input: its own thread, so a child that is not reading stdin can never
    // block the output reader (which also writes query answers).
    {
        let queued = queued.clone();
        thread::spawn(move || {
            while let Ok(bytes) = in_rx.recv() {
                let ok = writer.write_all(&bytes).is_ok();
                let _ = writer.flush();
                queued.fetch_sub(1, Ordering::SeqCst);
                if !ok {
                    return;
                }
            }
        });
    }

    // Output: drain continuously into the ring.
    {
        let pane = pane.clone();
        let cap = shared.ring_capacity;
        let shared = shared.clone();
        thread::spawn(move || {
            let _in = shared.gate.reader();
            let mut q = (!pipe).then(QueryAnswerer::default);
            let mut chunk = vec![0u8; READ_CHUNK];
            loop {
                shared.gate.before_read(read_fd);
                let n = match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => 0,
                    Ok(n) => n,
                };
                let mut r = pane.ring.lock().unwrap();
                if n == 0 {
                    r.closed = true;
                    pane.cv.notify_all();
                    return;
                }
                r.buf.extend(&chunk[..n]);
                r.end += n as u64;
                let over = r.buf.len().saturating_sub(cap);
                if over > 0 {
                    r.buf.drain(..over);
                }
                drop(r);
                pane.cv.notify_all();
                if let Some(q) = q.as_mut() {
                    let answer = q.scan(&chunk[..n]);
                    if !answer.is_empty() {
                        queued.fetch_add(1, Ordering::SeqCst);
                        if in_tx.send(answer).is_err() {
                            queued.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                }
            }
        });
    }

    // Exit: reap and tell every connection.
    {
        let pane = pane.clone();
        let shared = shared.clone();
        thread::spawn(move || {
            // Linux: see the exit first without reaping, so a re-exec under
            // way leaves the child for the next binary to reap.
            #[cfg(target_os = "linux")]
            platform::linux::await_exit(pane.pid);
            let info = shared.gate.reap(|| {
                let info = wait();
                *pane.exited.lock().unwrap() = Some(info.clone());
                info
            });
            let ev = wire::encode_json(&Event::Exit {
                id: pane.id.clone(),
                info,
            });
            let conns = shared.conns.lock().unwrap().clone();
            for c in conns {
                c.send(&ev);
            }
        });
    }

    shared.panes.lock().unwrap().insert(meta.id, pane);
    pid
}

// ---- hand-off: the state a re-exec carries (crate::state) ----

/// The control of a pane that had exited before a hand-off: nothing to
/// resize, signal or contain.
struct Gone;

impl Control for Gone {
    fn resize(&self, _cols: u16, _rows: u16) -> io::Result<()> {
        Ok(())
    }
    fn signal(&self, _sig: i32) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::NotFound, "the pane has exited"))
    }
    fn contains(&self, _pid: u32) -> bool {
        false
    }
}

/// The holder's tables as a hand-off state: every pane with its ring, its
/// child's pid and group, and the fd numbers a re-exec must keep open (each
/// running pane's PTY master or pipes, the listening socket and the lock).
/// An exited pane hands over no fds. The caller stops new ops first (rx-linux).
#[cfg(unix)]
pub fn snapshot(bound: &Bound) -> crate::state::HolderState {
    let (listener_fd, lock_fd) = platform::handoff_fds(&bound.listener, &bound._lock);
    snapshot_of(&bound.shared, listener_fd, lock_fd)
}

#[cfg(unix)]
fn snapshot_of(shared: &Shared, listener_fd: i32, lock_fd: i32) -> crate::state::HolderState {
    use crate::state::{HolderState, PaneFds, PaneState};
    let mut panes: Vec<PaneState> = shared
        .panes
        .lock()
        .unwrap()
        .values()
        .map(|p| {
            let exited = p.exited.lock().unwrap().clone();
            let (cols, rows) = *p.size.lock().unwrap();
            let r = p.ring.lock().unwrap();
            let ring: Vec<u8> = r.buf.iter().copied().collect();
            PaneState {
                id: p.id.clone(),
                pid: p.pid,
                pgid: if exited.is_some() {
                    0
                } else {
                    platform::process_group(p.pid)
                },
                argv: p.argv.clone(),
                cwd: p.cwd.clone(),
                cols,
                rows,
                pipe: p.pipe,
                keep_env: p.keep_env.clone(),
                start: r.start(),
                end: r.end,
                closed: r.closed || exited.is_some(),
                fds: if exited.is_some() {
                    PaneFds::default()
                } else {
                    p.control.handoff_fds()
                },
                exited,
                ring,
            }
        })
        .collect();
    panes.sort_by(|a, b| a.id.cmp(&b.id));
    HolderState {
        proto: HOLDER_PROTO,
        build: crate::BUILD.into(),
        ring_capacity: shared.ring_capacity as u64,
        listener_fd,
        lock_fd,
        panes,
    }
}

/// The [`Request::Reexec`] op: become `exe` in place. Returns only when it
/// did not happen, saying why; by then everything paused is going again and
/// the holder carries on as it was.
#[cfg(target_os = "linux")]
fn reexec(shared: &Arc<Shared>, exe: &Path) -> String {
    use platform::linux;
    use std::time::Instant;
    // 1. The new binary must read our state: ask it before stopping anything.
    if let Err(e) = linux::check_binary(exe, crate::state::STATE_VERSION) {
        return e;
    }
    let Some((listener_fd, lock_fd)) = *shared.handoff.lock().unwrap() else {
        return "the holder is not serving yet".into();
    };
    // 2. No new ops; let the running ones finish.
    {
        let mut o = shared.ops.lock().unwrap();
        if o.updating {
            return "a re-exec is already under way".into();
        }
        o.updating = true;
        let until = Instant::now() + Duration::from_secs(10);
        while o.running > 0 {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                o.updating = false;
                return format!("{} op(s) still running after 10 s", o.running);
            }
            o = shared.ops_cv.wait_timeout(o, left).unwrap().0;
        }
    }
    let undo_ops = || {
        shared.ops.lock().unwrap().updating = false;
    };
    // 3. Every pane's reader parks between reads and nobody reaps.
    if let Err(e) = shared.gate.pause(Duration::from_secs(5)) {
        undo_ops();
        return e;
    }
    let fail = |e: String| {
        shared.gate.resume();
        undo_ops();
        e
    };
    // 4. Input already sent reaches the children.
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let stuck: Vec<String> = shared
            .panes
            .lock()
            .unwrap()
            .values()
            .filter(|p| p.exited.lock().unwrap().is_none() && p.queued.load(Ordering::SeqCst) > 0)
            .map(|p| p.id.clone())
            .collect();
        if stuck.is_empty() {
            break;
        }
        if Instant::now() >= until {
            return fail(format!("input to {} is not being read", stuck.join(", ")));
        }
        thread::sleep(Duration::from_millis(10));
    }
    // 5. The state, into a memfd; every fd it names survives the exec.
    let state = snapshot_of(shared, listener_fd, lock_fd);
    let memfd = match linux::memfd_with(&crate::state::encode(&state)) {
        Ok(f) => f,
        Err(e) => return fail(format!("cannot write the state: {e}")),
    };
    use std::os::fd::AsRawFd;
    let mut keep = vec![listener_fd, lock_fd, memfd.as_raw_fd()];
    for p in &state.panes {
        keep.extend([p.fds.master, p.fds.stdin, p.fds.stdout].into_iter().flatten());
    }
    let mut cleared = vec![];
    let mut err = None;
    for fd in &keep {
        match linux::set_cloexec(*fd, false) {
            Ok(()) => cleared.push(*fd),
            Err(e) => {
                err = Some(format!("cannot keep fd {fd} open across exec: {e}"));
                break;
            }
        }
    }
    // 6. Become the new binary.
    if err.is_none() {
        log_line(&format!(
            "re-exec into {} with {} pane(s), state fd {}",
            exe.display(),
            state.panes.len(),
            memfd.as_raw_fd()
        ));
        let e = linux::exec(
            exe,
            &["holder".into(), "--resume-state".into(), memfd.as_raw_fd().to_string()],
        );
        err = Some(format!("execve {}: {e}", exe.display()));
    }
    for fd in cleared {
        let _ = linux::set_cloexec(fd, true);
    }
    drop(memfd);
    fail(err.unwrap_or_default())
}

#[cfg(not(target_os = "linux"))]
fn reexec(_shared: &Arc<Shared>, _exe: &Path) -> String {
    "re-exec is not supported on this OS yet: restart the holder instead".into()
}

/// `holder --resume-state <fd>`: read the state from `fd` and [`resume`].
#[cfg(unix)]
pub fn resume_fd(fd: i32) -> Result<Bound, crate::state::ResumeError> {
    let bytes = crate::state::read_fd(fd)?;
    resume(crate::state::decode(&bytes)?)
}

/// Rebuild a holder from a hand-off state and the fds it names, which this
/// process inherited: the listening socket and its lock, and per running
/// pane its PTY master or pipes. Each running pane gets its reader, writer
/// and waiter threads back and its ring as it was; an exited pane comes back
/// exited. Then [`run`] serves as before. Every fd is checked to be open
/// before any is taken, so a bad state takes nothing.
#[cfg(unix)]
pub fn resume(state: crate::state::HolderState) -> Result<Bound, crate::state::ResumeError> {
    use crate::state::ResumeError;
    let mut want = vec![state.listener_fd, state.lock_fd];
    for p in state.panes.iter().filter(|p| p.exited.is_none()) {
        want.extend([p.fds.master, p.fds.stdin, p.fds.stdout].into_iter().flatten());
    }
    if let Some(fd) = want.iter().find(|fd| !platform::fd_open(**fd)) {
        return Err(ResumeError::Io(io::Error::other(format!(
            "fd {fd} named in the state is not open"
        ))));
    }
    let (listener, lock) = platform::restore_listener(state.listener_fd, state.lock_fd)?;
    let shared = Arc::new(Shared::new(state.ring_capacity as usize));
    for p in state.panes {
        let ring = Ring {
            buf: VecDeque::from(p.ring),
            end: p.end,
            closed: p.closed,
        };
        let meta = Meta {
            id: p.id,
            argv: p.argv,
            cwd: p.cwd,
            keep_env: p.keep_env,
            size: (p.cols, p.rows),
            pipe: p.pipe,
        };
        match p.exited {
            None => {
                let child = platform::restore_child(p.pid, p.fds, p.pipe)?;
                start_with(&shared, meta, child, ring);
            }
            Some(info) => {
                let (in_tx, _) = mpsc::channel::<Vec<u8>>();
                let pane = Arc::new(Pane {
                    id: meta.id.clone(),
                    pid: p.pid,
                    argv: meta.argv,
                    cwd: meta.cwd,
                    size: Mutex::new(meta.size),
                    ring: Mutex::new(ring),
                    cv: Condvar::new(),
                    input: Mutex::new(in_tx),
                    queued: Arc::new(AtomicUsize::new(0)),
                    control: Box::new(Gone),
                    pipe: meta.pipe,
                    keep_env: meta.keep_env,
                    exited: Mutex::new(Some(info)),
                });
                shared.panes.lock().unwrap().insert(meta.id, pane);
            }
        }
    }
    Ok(Bound {
        listener,
        _lock: lock,
        shared,
    })
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_spawn_keeps_only_the_names_it_asks_for_proof_chat_start_env_cse_runner() {
        let mut env = std::collections::BTreeMap::new();
        env.insert("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "kept".to_string());
        env.insert("CLAUDE_CODE_ENTRYPOINT".to_string(), "scrubbed".to_string());
        env.insert("X_PROBE".to_string(), "plain".to_string());
        let spec = super::SpawnSpec {
            id: "t".into(),
            argv: vec![],
            cwd: None,
            env,
            keep_env: vec!["CLAUDE_CODE_OAUTH_TOKEN".into(), "NOT_IN_ENV".into()],
            cols: 80,
            rows: 24,
        };
        let got: std::collections::BTreeMap<String, String> = super::child_env(&spec).into_iter().collect();
        assert_eq!(got.get("CLAUDE_CODE_OAUTH_TOKEN").map(String::as_str), Some("kept"));
        assert_eq!(got.get("X_PROBE").map(String::as_str), Some("plain"));
        assert!(
            !got.contains_key("CLAUDE_CODE_ENTRYPOINT"),
            "a name not asked for is still scrubbed"
        );
        assert!(!got.contains_key("NOT_IN_ENV"));
        // Without keep_env (a pane's spawn), the scrub is as before.
        let spec = super::SpawnSpec {
            keep_env: vec![],
            ..spec
        };
        assert!(!super::child_env(&spec)
            .iter()
            .any(|(k, _)| k == "CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(crate::wire::HOLDER_FEATURES.contains(&crate::wire::FEATURE_KEEP_ENV));
    }
    #[test]
    fn sizes_are_clamped_to_what_a_terminal_takes() {
        assert_eq!(super::clamp_size(0, 0), (1, 1));
        assert_eq!(super::clamp_size(80, 24), (80, 24));
        assert_eq!(super::clamp_size(u16::MAX, 1001), (1000, 1000));
    }
}
