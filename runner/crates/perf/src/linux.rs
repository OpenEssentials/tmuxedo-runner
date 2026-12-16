//! The harness itself (Linux: the daemon thread's numbers come from /proc).

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};
use tmuxedo_protocol::{DataFrame, DataKind};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

// ── allocations on the daemon thread ────────────────────────────────────

struct Counting;
static ALLOCS: AtomicU64 = AtomicU64::new(0);
static ALLOC_BYTES: AtomicU64 = AtomicU64::new(0);
thread_local! {
    static COUNTED: Cell<bool> = const { Cell::new(false) };
}

fn note(size: usize) {
    if COUNTED.try_with(|c| c.get()).unwrap_or(false) {
        ALLOCS.fetch_add(1, Relaxed);
        ALLOC_BYTES.fetch_add(size as u64, Relaxed);
    }
}

// SAFETY: forwards every call to the system allocator unchanged; counting
// touches only atomics and a const-initialised thread local (no allocation).
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        note(l.size());
        System.alloc(l)
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        note(l.size());
        System.alloc_zeroed(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        note(new);
        System.realloc(p, l, new)
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

// ── the daemon thread, from /proc ───────────────────────────────────────

#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    at: Option<Instant>,
    cpu_ticks: u64,
    voluntary: u64,
    involuntary: u64,
    syscr: u64,
    allocs: u64,
    alloc_bytes: u64,
    counts: tmuxedo_runner::perf::Counts,
}

fn field(text: &str, key: &str) -> u64 {
    text.lines()
        .find_map(|l| l.strip_prefix(key))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

fn sample(tid: &str) -> Sample {
    let dir = format!("/proc/self/task/{tid}");
    let stat = std::fs::read_to_string(format!("{dir}/stat")).unwrap_or_default();
    let rest = stat.rfind(')').map(|i| &stat[i + 2..]).unwrap_or("");
    let f: Vec<&str> = rest.split_whitespace().collect();
    let num = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let status = std::fs::read_to_string(format!("{dir}/status")).unwrap_or_default();
    let io = std::fs::read_to_string(format!("{dir}/io")).unwrap_or_default();
    Sample {
        at: Some(Instant::now()),
        // utime and stime: fields 14 and 15 of stat, 11 and 12 after the comm.
        cpu_ticks: num(11) + num(12),
        voluntary: field(&status, "voluntary_ctxt_switches:"),
        involuntary: field(&status, "nonvoluntary_ctxt_switches:"),
        syscr: field(&io, "syscr:"),
        allocs: ALLOCS.load(Relaxed),
        alloc_bytes: ALLOC_BYTES.load(Relaxed),
        counts: tmuxedo_runner::perf::snapshot(),
    }
}

/// USER_HZ: 100 on every Linux architecture the runner ships for.
const TICKS_PER_S: f64 = 100.0;

struct Window {
    secs: f64,
    cpu_s: f64,
    voluntary: f64,
    involuntary: f64,
    syscr: f64,
    allocs: f64,
    alloc_bytes: f64,
    c: tmuxedo_runner::perf::Counts,
}

fn window(a: &Sample, b: &Sample) -> Window {
    Window {
        secs: b.at.unwrap().duration_since(a.at.unwrap()).as_secs_f64(),
        cpu_s: (b.cpu_ticks - a.cpu_ticks) as f64 / TICKS_PER_S,
        voluntary: (b.voluntary - a.voluntary) as f64,
        involuntary: (b.involuntary - a.involuntary) as f64,
        syscr: (b.syscr - a.syscr) as f64,
        allocs: (b.allocs - a.allocs) as f64,
        alloc_bytes: (b.alloc_bytes - a.alloc_bytes) as f64,
        c: b.counts.since(&a.counts),
    }
}

// ── holder + daemon + fake gateway ──────────────────────────────────────

const TOKEN: &str = "amr.perfharnessperf.perfharnessperfharnessperfharnessperfharness";

struct Rig {
    tid: String,
    sock: PathBuf,
    dir: tempfile::TempDir,
    gw_out: mpsc::UnboundedSender<Message>,
    snapshots: mpsc::UnboundedReceiver<(u32, usize, Instant)>,
    req: u32,
}

// The handshake callback's error type is tungstenite's, not ours.
#[allow(clippy::result_large_err)]
async fn start(cols: u16, rows: u16) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let holder = dir.path().join("holder.sock");
    let bound = tmuxedo_holder::server::bind(&tmuxedo_holder::Config {
        socket: holder.clone(),
        ring_capacity: tmuxedo_holder::DEFAULT_RING,
    })
    .unwrap();
    std::thread::spawn(move || tmuxedo_holder::server::run(bound));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://127.0.0.1:{}/gw/runner", listener.local_addr().unwrap().port());
    let mut o = tmuxedo_runner::daemon::RunOptions::new(url, TOKEN.into());
    let d = dir.path();
    o.state_dir = d.join("state");
    o.recordings_dir = d.join("recordings");
    o.holder_socket = holder;
    o.legacy_holder_socket = None;
    o.runner_socket = d.join("runner.sock");
    o.legacy_runner_socket = None;
    o.start_holder = false;
    o.shell = Some(vec!["sh".into(), "-i".into()]);
    std::fs::create_dir_all(d.join("home")).unwrap();
    o.home = d.join("home").display().to_string();
    o.default_work_dir = "~".into();
    o.cols = cols;
    o.rows = rows;
    o.inject_hooks = false;
    o.auto_update = false;
    o.worktree_dir = d.join("worktrees");
    o.files_root = Some(d.join("files"));
    o.checkpoints_root = Some(d.join("checkpoints"));
    let sock = o.runner_socket.clone();

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("daemon".into())
        .spawn(move || {
            let me = std::fs::read_link("/proc/thread-self").unwrap();
            tx.send(me.file_name().unwrap().to_string_lossy().to_string()).unwrap();
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            COUNTED.with(|c| c.set(true));
            let _ = rt.block_on(tmuxedo_runner::daemon::run(o));
        })
        .unwrap();
    let tid = rx.recv().unwrap();

    let (gw_out, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let (snap_tx, snapshots) = mpsc::unbounded_channel();
    let (tcp, _) = tokio::time::timeout(Duration::from_secs(20), listener.accept())
        .await
        .expect("the runner dials the gateway")
        .unwrap();
    let ws = tokio_tungstenite::accept_hdr_async(tcp, |_: &Request, mut resp: Response| {
        resp.headers_mut()
            .insert("sec-websocket-protocol", HeaderValue::from_static("tmuxedo.v1"));
        Ok(resp)
    })
    .await
    .unwrap();
    let (mut wr, mut rd) = ws.split();
    tokio::spawn(async move {
        while let Some(m) = out_rx.recv().await {
            if wr.send(m).await.is_err() {
                return;
            }
        }
    });
    let welcome = gw_out.clone();
    tokio::spawn(async move {
        while let Some(Ok(m)) = rd.next().await {
            match m {
                Message::Text(t) => {
                    if t.contains("\"hello\"") {
                        let w = json!({"t":"welcome","machineId":"m1","userId":"u1"});
                        let _ = welcome.send(Message::Text(w.to_string().into()));
                    }
                }
                Message::Binary(b) => {
                    if let Some(f) = DataFrame::decode(&b) {
                        if f.kind == DataKind::Snapshot && f.req != 0 {
                            let _ = snap_tx.send((f.req, f.payload.len(), Instant::now()));
                        }
                    }
                }
                _ => {}
            }
        }
    });
    let rig = Rig {
        tid,
        sock,
        dir,
        gw_out,
        snapshots,
        req: 100,
    };
    rig.wait_alive("w1:p1").await;
    rig
}

impl Rig {
    async fn call(&self, method: &str, params: Value) -> Value {
        let until = Instant::now() + Duration::from_secs(20);
        let s = loop {
            match tokio::net::UnixStream::connect(&self.sock).await {
                Ok(s) => break s,
                Err(e) if Instant::now() > until => panic!("runner socket: {e}"),
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        let (rd, mut wr) = s.into_split();
        let req = json!({"id": "perf", "method": method, "params": params});
        wr.write_all(format!("{req}\n").as_bytes()).await.unwrap();
        let mut lines = BufReader::new(rd).lines();
        let l = tokio::time::timeout(Duration::from_secs(30), lines.next_line())
            .await
            .expect("a reply in time")
            .unwrap()
            .unwrap_or_default();
        serde_json::from_str(&l).unwrap_or(Value::Null)
    }

    async fn wait_alive(&self, pane: &str) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let r = self
                .call("pane.read", json!({"pane_id": pane, "source": "visible"}))
                .await;
            if r.get("result").is_some() {
                return;
            }
            assert!(Instant::now() < until, "pane {pane} never came up: {r}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// `n` panes, split evenly (each about log2(n) times, alternating).
    async fn panes(&self, n: usize) -> Vec<String> {
        let mut ids = vec!["w1:p1".to_string()];
        for k in 1..n {
            let depth = usize::BITS - 1 - k.leading_zeros();
            let target = ids[k - (1 << depth)].clone();
            let direction = if depth % 2 == 0 { "right" } else { "down" };
            let r = self
                .call("pane.split", json!({"target_pane_id": target, "direction": direction}))
                .await;
            let id = r["result"]["pane"]["pane_id"]
                .as_str()
                .unwrap_or_else(|| panic!("pane.split: {r}"))
                .to_string();
            ids.push(id);
        }
        for id in &ids {
            self.wait_alive(id).await;
        }
        ids
    }

    async fn run_in(&self, pane: &str, cmd: &str) {
        let r = self
            .call("pane.send_text", json!({"pane_id": pane, "text": format!("{cmd}\n")}))
            .await;
        assert!(r.get("result").is_some(), "pane.send_text: {r}");
    }

    /// A stand-in Claude (`claude` is python3 by another name, so detection
    /// identifies it): working (spinner repaints) or idle at its prompt.
    async fn claude(&self, pane: &str, working: bool) {
        let claude = self.dir.path().join("claude");
        if !claude.exists() {
            std::os::unix::fs::symlink(python(), &claude).unwrap();
        }
        let script = fixture("fake_claude.py");
        let arg = if working { "" } else { " idle" };
        self.run_in(pane, &format!("exec {} {}{arg}", claude.display(), script.display()))
            .await;
    }

    fn attach(&mut self, pane: &str) -> u32 {
        self.req += 1;
        let m = json!({"t":"attach","req": self.req,"paneId": pane});
        self.gw_out.send(Message::Text(m.to_string().into())).unwrap();
        self.req
    }

    fn sample(&self) -> Sample {
        sample(&self.tid)
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name)
}

fn python() -> PathBuf {
    for d in std::env::var("PATH").unwrap_or_default().split(':') {
        let p = Path::new(d).join("python3");
        if p.exists() {
            return std::fs::canonicalize(p).unwrap();
        }
    }
    panic!("python3 not on PATH (the stand-in agents are Python)");
}

/// Wait until the daemon has taken `bytes` more output than at `from`, then
/// for it to go quiet (no new output for 300 ms); at most `limit`.
async fn drain(rig: &Rig, from: &Sample, bytes: u64, limit: Duration) -> Sample {
    let until = Instant::now() + limit;
    let mut last = rig.sample();
    let mut quiet_since = Instant::now();
    loop {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let now = rig.sample();
        if now.counts.holder_bytes != last.counts.holder_bytes {
            quiet_since = Instant::now();
        }
        let got = now.counts.holder_bytes - from.counts.holder_bytes;
        if (got >= bytes && quiet_since.elapsed() > Duration::from_millis(300)) || Instant::now() > until {
            return now;
        }
        last = now;
    }
}

// ── scenarios ───────────────────────────────────────────────────────────

type Metrics = Vec<(String, f64)>;

/// A scenario's result, or why its load never ran. A per-KiB or per-MiB
/// ratio over output that did not happen measures the host (a stalled
/// daemon, starved stand-ins), not the code: run 46087486507 saw 0 bytes and
/// 0 loop wakeups in the spinners window on an overloaded node, and
/// `allocs / max(kib, 1)` reported its raw 7,209 allocations as 7,209 per KiB.
/// Such a run is thrown away and the scenario run again (`ATTEMPTS`).
type Outcome = Result<Metrics, String>;

/// The spinners load writes ~29 KiB/s (4 stand-ins x 10 repaints/s; 29-37 on
/// every host measured). A window under a third of that is not the load.
const SPINNER_MIN_KIB_PER_S: f64 = 10.0;

/// Wait until the panes write at least `kib_per_s` (over 1 s), at most `limit`.
async fn flowing(rig: &Rig, kib_per_s: f64, limit: Duration) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        let a = rig.sample();
        tokio::time::sleep(Duration::from_secs(1)).await;
        let b = rig.sample();
        let w = window(&a, &b);
        if w.c.holder_bytes as f64 / 1024.0 / w.secs >= kib_per_s {
            return true;
        }
    }
    false
}

fn per_s(v: f64, w: &Window) -> f64 {
    v / w.secs
}

fn common(w: &Window, m: &mut Metrics) {
    m.push(("loop_wakeups_per_s".into(), per_s(w.c.loop_wakeups as f64, w)));
    m.push(("ticks_per_s".into(), per_s(w.c.ticks as f64, w)));
    m.push(("read_syscalls_per_s".into(), per_s(w.syscr, w)));
    m.push(("ctx_switches_per_s".into(), per_s(w.voluntary, w)));
    m.push(("preempted_per_s".into(), per_s(w.involuntary, w)));
    m.push(("cpu_pct".into(), 100.0 * w.cpu_s / w.secs));
}

/// 11 shells at their prompt; nobody watching.
async fn idle() -> Outcome {
    let rig = start(200, 60).await;
    rig.panes(11).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let a = rig.sample();
    tokio::time::sleep(Duration::from_secs(6)).await;
    let w = window(&a, &rig.sample());
    let mut m = vec![];
    common(&w, &mut m);
    m.push(("detects_per_s".into(), per_s(w.c.detects as f64, &w)));
    m.push(("allocs_per_s".into(), per_s(w.allocs, &w)));
    Ok(m)
}

/// 11 panes as on a busy workstation: 4 Claudes working (spinner repaints
/// 10x a second), 2 at their prompt, 5 shells; one working pane watched.
async fn spinners() -> Outcome {
    let mut rig = start(200, 60).await;
    let ids = rig.panes(11).await;
    for (n, id) in ids.iter().enumerate().take(6) {
        rig.claude(id, n < 4).await;
    }
    rig.attach(&ids[0]);
    // Warm-up, excluded: the stand-ins start (python3 on a loaded host can
    // take seconds) and the watched pane's first snapshot goes out.
    if !flowing(&rig, SPINNER_MIN_KIB_PER_S, Duration::from_secs(30)).await {
        return Err(format!(
            "the stand-ins never wrote {SPINNER_MIN_KIB_PER_S} KiB/s in 30 s"
        ));
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    let a = rig.sample();
    tokio::time::sleep(Duration::from_secs(10)).await;
    spinner_metrics(&window(&a, &rig.sample()))
}

fn spinner_metrics(w: &Window) -> Outcome {
    let kib = w.c.holder_bytes as f64 / 1024.0;
    let mut m = vec![];
    common(w, &mut m);
    if per_s(kib, &w) < SPINNER_MIN_KIB_PER_S {
        return Err(format!(
            "{:.1} KiB/s in the window ({} loop wakeups in {:.1} s), want >= {SPINNER_MIN_KIB_PER_S}",
            per_s(kib, w),
            w.c.loop_wakeups,
            w.secs
        ));
    }
    m.push(("allocs_per_kib".into(), w.allocs / kib));
    m.push(("output_kib_per_s".into(), per_s(kib, w)));
    Ok(m)
}

/// One watched pane prints 8 MiB as fast as it can.
async fn burst() -> Outcome {
    let mut rig = start(200, 60).await;
    rig.attach("w1:p1");
    tokio::time::sleep(Duration::from_secs(2)).await;
    const BYTES: u64 = 8 << 20;
    let a = rig.sample();
    let cmd = format!(
        "{} -c 'import sys; [sys.stdout.write(\"%07d \" % i + \"burst output \" * 7 + \"\\n\") for i in range({})]'",
        python().display(),
        BYTES / 100
    );
    rig.run_in("w1:p1", &cmd).await;
    let b = drain(&rig, &a, BYTES, Duration::from_secs(90)).await;
    let w = window(&a, &b);
    if w.c.holder_bytes < BYTES * 9 / 10 {
        return Err(format!("{} of {BYTES} bytes in {:.0} s", w.c.holder_bytes, w.secs));
    }
    let mib = w.c.holder_bytes as f64 / (1024.0 * 1024.0);
    Ok(vec![
        ("allocs_per_kib".into(), w.allocs / (mib * 1024.0).max(1.0)),
        ("loop_wakeups_per_mib".into(), w.c.loop_wakeups as f64 / mib.max(0.001)),
        ("cpu_ms_per_mib".into(), 1000.0 * w.cpu_s / mib.max(0.001)),
        ("drain_s".into(), w.secs),
    ])
}

/// A pane with 3000 lines of history; the web switches to it 10 times.
async fn snapshot() -> Outcome {
    let mut rig = start(200, 60).await;
    let a = rig.sample();
    let cmd = format!(
        "{} -c 'for i in range(3000): print(\"\\x1b[3%dm%05d\\x1b[0m \" % (i % 7 + 1, i) + \"history line \" * 10)'",
        python().display()
    );
    rig.run_in("w1:p1", &cmd).await;
    drain(&rig, &a, 3000 * 140, Duration::from_secs(60)).await;
    const N: u32 = 10;
    let a = rig.sample();
    let (mut ms, mut kib) = (0.0, 0.0);
    for _ in 0..N {
        let t0 = Instant::now();
        let req = rig.attach("w1:p1");
        loop {
            let got = tokio::time::timeout(Duration::from_secs(20), rig.snapshots.recv())
                .await
                .expect("a snapshot in time")
                .unwrap();
            if got.0 == req {
                ms += got.2.duration_since(t0).as_secs_f64() * 1000.0;
                kib += got.1 as f64 / 1024.0;
                break;
            }
        }
    }
    let w = window(&a, &rig.sample());
    let n = N as f64;
    Ok(vec![
        ("allocs_per_snapshot".into(), w.allocs / n),
        ("alloc_kib_per_snapshot".into(), w.alloc_bytes / 1024.0 / n),
        ("snapshot_kib".into(), kib / n),
        ("snapshot_ms".into(), ms / n),
    ])
}

const SCENARIOS: &[&str] = &["idle", "spinners", "burst", "snapshot"];

/// The child: one scenario, its metrics as one JSON line on stdout.
fn child(name: &str) -> i32 {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let m = rt.block_on(async {
        match name {
            "idle" => idle().await,
            "spinners" => spinners().await,
            "burst" => burst().await,
            "snapshot" => snapshot().await,
            _ => panic!("no scenario {name}"),
        }
    });
    match m {
        Ok(m) => {
            let obj: serde_json::Map<String, Value> = m.into_iter().map(|(k, v)| (k, json!(v))).collect();
            println!("PERF {}", Value::Object(obj));
        }
        Err(why) => println!("PERF-INVALID {why}"),
    }
    // The panes' shells go with this process (their terminals close).
    std::process::exit(0);
}

// ── budgets and the report ──────────────────────────────────────────────

#[derive(serde::Deserialize)]
struct Budget {
    max: f64,
    #[serde(default)]
    gate: bool,
}

type Budgets = BTreeMap<String, BTreeMap<String, Budget>>;

/// Runs of a scenario whose load did not run before it counts as failed.
const ATTEMPTS: usize = 3;

enum Run {
    Done(BTreeMap<String, f64>),
    /// The load never ran (see `Outcome`): nothing was measured.
    Invalid(String),
}

fn run_scenario(name: &str) -> Result<BTreeMap<String, f64>, String> {
    for attempt in 1..=ATTEMPTS {
        match run_once(name)? {
            Run::Done(m) => return Ok(m),
            Run::Invalid(why) if attempt < ATTEMPTS => {
                eprintln!(
                    "{name}: the load did not run ({why}); discarded, run {}/{ATTEMPTS}",
                    attempt + 1
                )
            }
            Run::Invalid(why) => {
                return Err(format!(
                    "{name}: the load did not run in {ATTEMPTS} runs ({why}): the host is too loaded to measure on"
                ))
            }
        }
    }
    unreachable!()
}

fn run_once(name: &str) -> Result<Run, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let out = std::process::Command::new(exe)
        .args(["--child", name])
        .stderr(std::process::Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    if let Some(why) = text.lines().find_map(|l| l.strip_prefix("PERF-INVALID ")) {
        return Ok(Run::Invalid(why.to_string()));
    }
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix("PERF "))
        .ok_or_else(|| format!("{name}: no result (exit {:?})", out.status.code()))?;
    serde_json::from_str(line).map(Run::Done).map_err(|e| e.to_string())
}

fn usage() -> i32 {
    eprintln!("usage: tmuxedo-perf [--check] [--budgets <file>] [--only a,b] [--json <file>]");
    eprintln!("scenarios: {}", SCENARIOS.join(", "));
    2
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [flag, name] = args.as_slice() {
        if flag == "--child" {
            return child(name);
        }
    }
    let mut check = false;
    let mut budgets_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../perf-budgets.toml");
    let mut only: Vec<String> = SCENARIOS.iter().map(|s| s.to_string()).collect();
    let mut json_out = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--check" => check = true,
            "--budgets" => budgets_path = it.next().map(PathBuf::from).unwrap_or(budgets_path),
            "--only" => only = it.next().unwrap_or_default().split(',').map(String::from).collect(),
            "--json" => json_out = it.next().map(PathBuf::from),
            _ => return usage(),
        }
    }
    let budgets: Budgets = match std::fs::read_to_string(&budgets_path)
        .map_err(|e| e.to_string())
        .and_then(|t| toml::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(b) => b,
        Err(e) if check => {
            eprintln!("{}: {e}", budgets_path.display());
            return 2;
        }
        Err(_) => Budgets::new(),
    };
    let mut results: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
    let mut failed = false;
    for name in &only {
        if !SCENARIOS.contains(&name.as_str()) {
            return usage();
        }
        eprintln!("scenario {name}…");
        match run_scenario(name) {
            Ok(m) => {
                results.insert(name.clone(), m);
            }
            Err(e) => {
                eprintln!("{e}");
                failed = true;
            }
        }
    }
    let mut rows = vec![];
    let mut over = vec![];
    for (scenario, metrics) in &results {
        for (metric, actual) in metrics {
            let b = budgets.get(scenario).and_then(|s| s.get(metric));
            let (budget, delta, verdict) = match b {
                Some(b) => {
                    let delta = if b.max > 0.0 {
                        100.0 * (actual - b.max) / b.max
                    } else {
                        0.0
                    };
                    let verdict = match (actual > &b.max, b.gate) {
                        (true, true) => "OVER",
                        (true, false) => "over (not gated)",
                        (false, true) => "ok",
                        (false, false) => "ok (not gated)",
                    };
                    if actual > &b.max && b.gate {
                        over.push(format!(
                            "{scenario}.{metric}: {actual:.2} > budget {:.2} ({delta:+.0}%)",
                            b.max
                        ));
                    }
                    (format!("{:.2}", b.max), format!("{delta:+.0}%"), verdict)
                }
                None => ("-".into(), "-".into(), "no budget"),
            };
            rows.push((
                format!("{scenario}.{metric}"),
                budget,
                format!("{actual:.2}"),
                delta,
                verdict,
            ));
        }
    }
    println!(
        "{:44} {:>10} {:>10} {:>7}  result",
        "metric", "budget", "actual", "delta"
    );
    for (m, b, a, d, v) in &rows {
        println!("{m:44} {b:>10} {a:>10} {d:>7}  {v}");
    }
    if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
        let mut md = String::from(
            "### Runner perf gate\n\n| metric | budget | actual | delta | result |\n|---|---:|---:|---:|---|\n",
        );
        for (m, b, a, d, v) in &rows {
            md.push_str(&format!("| `{m}` | {b} | {a} | {d} | {v} |\n"));
        }
        md.push_str(if over.is_empty() && !failed {
            "\nAll gated metrics within budget.\n"
        } else {
            "\n**Over budget** (or a scenario failed): see the log.\n"
        });
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(path) {
            let _ = f.write_all(md.as_bytes());
        }
    }
    if let Some(p) = json_out {
        let _ = std::fs::write(p, serde_json::to_vec_pretty(&results).unwrap());
    }
    for o in &over {
        eprintln!("OVER BUDGET {o}");
    }
    if failed {
        return 1;
    }
    if check && !over.is_empty() {
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(secs: f64, allocs: f64, holder_bytes: u64, loop_wakeups: u64) -> Window {
        Window {
            secs,
            cpu_s: 0.0,
            voluntary: 0.0,
            involuntary: 0.0,
            syscr: 0.0,
            allocs,
            alloc_bytes: 0.0,
            c: tmuxedo_runner::perf::Counts {
                holder_bytes,
                loop_wakeups,
                ..Default::default()
            },
        }
    }

    #[test]
    fn spinners_window_without_output_is_not_a_measurement_proof_agent_events_perf_gate_red() {
        // proof:agent-events/perf-gate-red. Run 46087486507: 0 bytes, 0 loop
        // wakeups, 7,209 allocations in 10 s. Before, that was reported as
        // 7,209 allocs per KiB (over budget); now it is discarded and rerun.
        let stalled = spinner_metrics(&win(10.0, 7209.0, 0, 0));
        assert!(stalled.is_err(), "{stalled:?}");
        // A third of the load is still not the load.
        assert!(spinner_metrics(&win(10.0, 7209.0, 90 * 1024, 300)).is_err());
        // A real window (29 KiB/s, ~1,730 allocs per KiB as on hangar and hosted).
        let m = spinner_metrics(&win(10.0, 1730.0 * 290.0, 290 * 1024, 600)).unwrap();
        let get = |k: &str| m.iter().find(|(n, _)| n == k).unwrap().1;
        assert!((get("allocs_per_kib") - 1730.0).abs() < 0.01);
        assert!((get("output_kib_per_s") - 29.0).abs() < 0.01);
    }
}
