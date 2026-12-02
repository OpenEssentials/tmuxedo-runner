//! The holder's conformance suite on Windows (docs/design/windows.md §3,
//! §19.11): the same behaviour `tests/holder.rs` checks on Unix, against a
//! real server on a temporary pipe, with ConPTY panes, job objects and
//! PowerShell in place of `sh`.
//!
//! Left out on purpose: the DA1 test (ConPTY answers some queries itself,
//! so which side replies is the §3.1 conformance table's question, not this
//! suite's), and Unix process groups (`getpgid`; a job stands in for them).
//!
//! Written and cross-checked on Linux; it runs on a Windows machine or
//! `windows-latest` (§19.4).
#![cfg(windows)]

use std::collections::BTreeMap;
use std::io::BufReader;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tmuxedo_holder::platform::sig;
use tmuxedo_holder::platform::Stream;
use tmuxedo_holder::server::{self, Config};
use tmuxedo_holder::wire::{self, Event, Msg, Request, SpawnSpec, HOLDER_PROTO};

/// A pipe name of this test's own.
fn pipe_name() -> PathBuf {
    let mut b = [0u8; 8];
    getrandom(&mut b);
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    PathBuf::from(format!(r"\\.\pipe\tmuxedo-test-{hex}-holder"))
}

/// Random bytes without a dev-dependency: the clock and a counter, mixed.
fn getrandom(out: &mut [u8]) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
        ^ (u64::from(std::process::id()) << 32)
        ^ N.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    for b in out {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x as u8;
    }
}

fn start(ring: usize) -> PathBuf {
    let sock = pipe_name();
    let bound = server::bind(&Config {
        socket: sock.clone(),
        ring_capacity: ring,
    })
    .unwrap();
    std::thread::spawn(move || server::run(bound));
    sock
}

fn ps(script: &str) -> Vec<String> {
    [
        "powershell.exe",
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        script,
    ]
    .map(String::from)
    .to_vec()
}

fn temp() -> String {
    std::env::temp_dir().display().to_string()
}

struct C {
    w: Stream,
    r: std::sync::mpsc::Receiver<Msg>,
    rid: u64,
    data: Vec<(String, u64, Vec<u8>)>,
    events: Vec<Event>,
}

impl C {
    fn new(sock: &PathBuf) -> C {
        let s = Stream::connect(sock).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut rd = BufReader::new(s.try_clone().unwrap());
        std::thread::spawn(move || {
            while let Ok(m) = wire::read_msg(&mut rd) {
                if tx.send(m).is_err() {
                    return;
                }
            }
        });
        let mut c = C {
            w: s,
            r: rx,
            rid: 0,
            data: vec![],
            events: vec![],
        };
        c.send(&Request::Hello {
            proto: HOLDER_PROTO,
            client: "test".into(),
        });
        let ev = c.next_event(Duration::from_secs(5)).unwrap();
        assert!(matches!(ev, Event::Hello { proto: 1, .. }), "{ev:?}");
        c
    }
    fn send(&mut self, r: &Request) {
        wire::write_all(&mut self.w, &wire::encode_json(r)).unwrap();
    }
    fn input(&mut self, id: &str, b: &[u8]) {
        wire::write_all(&mut self.w, &wire::encode_data(id, 0, b)).unwrap();
    }
    fn pump(&mut self) -> Option<()> {
        match self.r.recv_timeout(Duration::from_millis(100)) {
            Ok(Msg::Json(j)) => {
                self.events.push(serde_json::from_slice(&j).unwrap());
                Some(())
            }
            Ok(Msg::Data { id, offset, bytes }) => {
                self.data.push((id, offset, bytes));
                Some(())
            }
            Err(_) => None,
        }
    }
    fn next_event(&mut self, t: Duration) -> Option<Event> {
        let deadline = Instant::now() + t;
        while Instant::now() < deadline {
            if !self.events.is_empty() {
                return Some(self.events.remove(0));
            }
            self.pump();
        }
        None
    }
    fn call(&mut self, make: impl FnOnce(u64) -> Request) -> Event {
        self.rid += 1;
        let rid = self.rid;
        self.send(&make(rid));
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Some(i) = self.events.iter().position(|e| match e {
                Event::Ok { rid: r, .. } | Event::Error { rid: r, .. } | Event::Attached { rid: r, .. } => *r == rid,
                _ => false,
            }) {
                return self.events.remove(i);
            }
            self.pump();
        }
        panic!("no response to rid {rid}");
    }
    fn spawn_argv(&mut self, id: &str, argv: Vec<String>, env: &[(&str, &str)]) -> u32 {
        let spec = SpawnSpec {
            id: id.into(),
            argv,
            cwd: Some(temp()),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<BTreeMap<_, _>>(),
            keep_env: vec![],
            cols: 80,
            rows: 24,
        };
        match self.call(|rid| Request::Spawn { rid, spec }) {
            Event::Ok { data, .. } => data["pid"].as_u64().unwrap() as u32,
            e => panic!("spawn failed: {e:?}"),
        }
    }
    fn spawn(&mut self, id: &str, script: &str, env: &[(&str, &str)]) -> u32 {
        self.spawn_argv(id, ps(script), env)
    }
    fn bytes(&self, id: &str) -> Vec<u8> {
        self.data
            .iter()
            .filter(|d| d.0 == id)
            .flat_map(|d| d.2.clone())
            .collect()
    }
    fn wait_for(&mut self, id: &str, needle: &str, t: Duration) -> String {
        let deadline = Instant::now() + t;
        loop {
            let s = String::from_utf8_lossy(&self.bytes(id)).into_owned();
            if s.contains(needle) {
                return s;
            }
            if Instant::now() > deadline {
                panic!("timed out waiting for {needle:?}; got {s:?}");
            }
            self.pump();
        }
    }
    fn list_end(&mut self, id: &str) -> (u64, u64) {
        match self.call(|rid| Request::List { rid }) {
            Event::Ok { data, .. } => {
                let p = data["panes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|p| p["id"] == id)
                    .unwrap()
                    .clone();
                (p["start"].as_u64().unwrap(), p["end"].as_u64().unwrap())
            }
            e => panic!("{e:?}"),
        }
    }
    fn wait_exit(&mut self, id: &str) -> tmuxedo_holder::wire::ExitInfo {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(i) = self
                .events
                .iter()
                .position(|e| matches!(e, Event::Exit { id: x, .. } if x == id))
            {
                if let Event::Exit { info, .. } = self.events.remove(i) {
                    return info;
                }
            }
            assert!(Instant::now() < deadline, "no exit event for {id}: {:?}", self.events);
            self.pump();
        }
    }
}

fn attach(c: &mut C, id: &str, from: u64) -> (u64, bool) {
    match c.call(|rid| Request::Attach {
        rid,
        id: id.into(),
        from,
    }) {
        Event::Attached { from, gap, .. } => (from, gap),
        e => panic!("{e:?}"),
    }
}

/// A process exists and has not exited.
fn alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: plain calls; the handle is closed at once.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        ok && code == STILL_ACTIVE as u32
    }
}

/// The number after `BG=` in a pane's output.
fn bg_pid(out: &str) -> u32 {
    out.split("BG=")
        .nth(1)
        .unwrap()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

/// A background process the pane starts, and its pid printed.
const WITH_CHILD: &str =
    "$p = Start-Process -PassThru -NoNewWindow -FilePath ping.exe -ArgumentList '-n','300','127.0.0.1'; \
                          Write-Output \"BG=$($p.Id)\"; Start-Sleep -Seconds 300";

#[test]
fn scrubs_claude_env_and_passes_the_rest() {
    std::env::set_var("CLAUDECODE", "1");
    std::env::set_var("CLAUDE_CODE_ENTRYPOINT", "cli");
    std::env::set_var("CLAUDE_PID", "123");
    std::env::set_var("AI_AGENT", "claude-code");
    let sock = start(1 << 20);
    let mut c = C::new(&sock);
    c.spawn(
        "e",
        "Get-ChildItem env: | ForEach-Object { \"$($_.Name)=$($_.Value)\" }; 'ENV-END'; Start-Sleep 5",
        &[("FOO_TMUXEDO", "bar"), ("CLAUDE_CODE_SSE_PORT", "9")],
    );
    attach(&mut c, "e", 0);
    let out = c.wait_for("e", "ENV-END", Duration::from_secs(20));
    assert!(out.contains("FOO_TMUXEDO=bar"), "{out}");
    assert!(out.contains("TERM=xterm-256color"), "{out}");
    assert!(!out.contains("CLAUDE") && !out.contains("AI_AGENT"), "{out}");
}

#[test]
fn kill_ends_the_whole_job() {
    let sock = start(1 << 20);
    let mut c = C::new(&sock);
    let pid = c.spawn("k", WITH_CHILD, &[]);
    attach(&mut c, "k", 0);
    let out = c.wait_for("k", "BG=", Duration::from_secs(20));
    let bg = bg_pid(&out);
    assert!(alive(pid) && alive(bg));
    assert!(matches!(
        c.call(|rid| Request::Kill {
            rid,
            id: "k".into(),
            signal: sig::SIGTERM,
        }),
        Event::Ok { .. }
    ));
    let info = c.wait_exit("k");
    assert_eq!(info.code, None, "ended by the holder: {info:?}");
    assert_eq!(info.signal.as_deref(), Some("SIGTERM"));
    let deadline = Instant::now() + Duration::from_secs(10);
    while (alive(pid) || alive(bg)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!alive(pid), "the pane's program survived");
    assert!(!alive(bg), "a process the pane started survived its job");
    assert!(matches!(
        c.call(|rid| Request::Remove { rid, id: "k".into() }),
        Event::Ok { .. }
    ));
    c.spawn("k", "'again'; Start-Sleep 1", &[]);
}

#[test]
fn signals_without_a_meaning_are_refused() {
    let sock = start(1 << 20);
    let mut c = C::new(&sock);
    c.spawn("s", "Start-Sleep 30", &[]);
    assert!(matches!(
        c.call(|rid| Request::Kill {
            rid,
            id: "s".into(),
            signal: 10,
        }),
        Event::Error { .. }
    ));
    c.call(|rid| Request::Kill {
        rid,
        id: "s".into(),
        signal: sig::SIGKILL,
    });
    assert_eq!(c.wait_exit("s").signal.as_deref(), Some("SIGKILL"));
}

#[test]
fn an_exit_code_is_reported() {
    let sock = start(1 << 20);
    let mut c = C::new(&sock);
    c.spawn_argv("x", ["cmd.exe", "/d", "/c", "exit 7"].map(String::from).to_vec(), &[]);
    let info = c.wait_exit("x");
    assert_eq!((info.code, info.signal), (Some(7), None));
}

#[test]
fn pane_of_names_the_pane_a_process_is_in() {
    let sock = start(1 << 20);
    let mut c = C::new(&sock);
    let pid = c.spawn("w", WITH_CHILD, &[]);
    attach(&mut c, "w", 0);
    let out = c.wait_for("w", "BG=", Duration::from_secs(20));
    let bg = bg_pid(&out);
    let ask = |c: &mut C, pid: u32| match c.call(|rid| Request::PaneOf { rid, pid }) {
        Event::Ok { data, .. } => tmuxedo_holder::client::pane_of_answer(&data),
        e => panic!("{e:?}"),
    };
    assert_eq!(ask(&mut c, pid).as_deref(), Some("w"));
    assert_eq!(ask(&mut c, bg).as_deref(), Some("w"), "a process in the pane's job");
    assert_eq!(ask(&mut c, std::process::id()), None, "outside every pane");
    assert_eq!(ask(&mut c, 0), None);
    let t = Duration::from_secs(5);
    assert_eq!(
        tmuxedo_holder::client::pane_of_blocking(&sock, bg, t)
            .unwrap()
            .as_deref(),
        Some("w")
    );
    assert_eq!(
        tmuxedo_holder::client::pane_of_blocking(&sock, std::process::id(), t).unwrap(),
        None
    );
    c.call(|rid| Request::Kill {
        rid,
        id: "w".into(),
        signal: sig::SIGKILL,
    });
}

#[test]
fn ring_wrap_is_reported_as_gap() {
    let sock = start(4096);
    let mut c = C::new(&sock);
    c.spawn(
        "g",
        "1..3000 | ForEach-Object { \"line-$_\" }; 'DONE'; Start-Sleep 30",
        &[],
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = 0;
    loop {
        let (start, end) = c.list_end("g");
        if end > 20_000 && start > 0 && end == last {
            assert_eq!(end - start, 4096);
            break;
        }
        last = end;
        assert!(Instant::now() < deadline, "ring never wrapped");
        std::thread::sleep(Duration::from_millis(300));
    }
    let (from, gap) = attach(&mut c, "g", 0);
    assert!(gap);
    assert!(from > 0);
    c.wait_for("g", "DONE", Duration::from_secs(5));
    assert_eq!(c.data[0].1, from, "first data frame starts where attached said");
    let (start, _) = c.list_end("g");
    let mut c2 = C::new(&sock);
    assert_eq!(attach(&mut c2, "g", start + 10), (start + 10, false));
}

/// Offsets are the holder's own, so reattaching from where a client
/// stopped repeats and skips nothing. ConPTY renders the screen rather than
/// passing bytes through, so a line may be redrawn or merged with another;
/// the check is that the numbers only ever rise across the reattach.
#[test]
fn reattach_from_offset_has_no_gap_or_duplicate_after_client_vanishes() {
    let sock = start(1 << 20);
    let mut c = C::new(&sock);
    c.spawn(
        "s",
        "$i = 0; while ($true) { \"line $i\"; $i++; Start-Sleep -Milliseconds 5 }",
        &[],
    );
    attach(&mut c, "s", 0);
    let t = Instant::now();
    while (t.elapsed() < Duration::from_millis(800) || c.data.is_empty()) && t.elapsed() < Duration::from_secs(20) {
        c.pump();
    }
    let first = c.bytes("s");
    let end1 = c.data.iter().map(|d| d.1 + d.2.len() as u64).max().unwrap();
    assert_eq!(end1, first.len() as u64);
    drop(c);
    std::thread::sleep(Duration::from_millis(700));
    let mut c2 = C::new(&sock);
    assert_eq!(attach(&mut c2, "s", end1), (end1, false));
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(800) || (c2.data.is_empty() && t.elapsed() < Duration::from_secs(10)) {
        c2.pump();
    }
    assert_eq!(c2.data[0].1, end1);
    let mut all = first;
    all.extend(c2.bytes("s"));
    let text = String::from_utf8_lossy(&all);
    let mut prev: Option<u64> = None;
    let mut checked = 0;
    for part in text.split("line ").skip(1) {
        let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
        let Ok(n) = digits.parse::<u64>() else { continue };
        if let Some(p) = prev {
            assert!(n > p, "{n} after {p}");
        }
        prev = Some(n);
        checked += 1;
    }
    assert!(checked > 50, "only {checked} lines");
}

#[test]
fn input_and_resize_reach_the_program() {
    let sock = start(1 << 20);
    let mut c = C::new(&sock);
    c.spawn(
        "i",
        "while ($true) { $l = [Console]::ReadLine(); \"got:$l\"; \"size:$([Console]::WindowWidth)x$([Console]::WindowHeight)\" }",
        &[],
    );
    attach(&mut c, "i", 0);
    c.input("i", b"hello\r");
    c.wait_for("i", "got:hello", Duration::from_secs(20));
    c.wait_for("i", "size:80x24", Duration::from_secs(5));
    c.send(&Request::Resize {
        id: "i".into(),
        cols: 77,
        rows: 33,
    });
    std::thread::sleep(Duration::from_millis(300));
    c.input("i", b"again\r");
    c.wait_for("i", "size:77x33", Duration::from_secs(5));
}

#[test]
fn refuses_wrong_protocol_version() {
    let sock = start(1 << 20);
    let mut s = Stream::connect(&sock).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    wire::write_all(
        &mut s,
        &wire::encode_json(&Request::Hello {
            proto: 99,
            client: "x".into(),
        }),
    )
    .unwrap();
    let Msg::Json(j) = wire::read_msg(&mut s).unwrap() else {
        panic!()
    };
    assert!(matches!(
        serde_json::from_slice::<Event>(&j).unwrap(),
        Event::Error { .. }
    ));
}

#[test]
fn second_holder_on_same_pipe_is_refused() {
    let sock = start(1 << 20);
    let err = server::bind(&Config {
        socket: sock.clone(),
        ring_capacity: 1024,
    });
    assert!(err.is_err());
    let _ = C::new(&sock);
    // Not a pipe name: refused before anything is created.
    assert!(server::bind(&Config {
        socket: std::env::temp_dir().join("h.sock"),
        ring_capacity: 1024,
    })
    .is_err());
}

/// A pipe child: pipes, no console (no echo), stderr to its file, the same
/// ring and offsets as a pane, reattach without a gap, `list` marks it
/// `pipe`, and stopping it names the signal.
#[test]
fn pipe_child_has_pipes_a_ring_and_survives_its_client() {
    let sock = start(1 << 20);
    let dir = tempfile::tempdir().unwrap();
    let err = dir.path().join("child.err");
    let mut c = C::new(&sock);
    let spec = SpawnSpec {
        id: "chat-abcdefgh".into(),
        argv: ps("[Console]::Error.WriteLine('oops'); \
                  while (($l = [Console]::In.ReadLine()) -ne $null) { [Console]::Out.Write(\"got:$l`n\"); [Console]::Out.Flush() }; 'bye'"),
        cwd: Some(temp()),
        env: BTreeMap::new(),
        keep_env: vec![],
        cols: 80,
        rows: 24,
    };
    match c.call(|rid| Request::SpawnPipe {
        rid,
        spec,
        stderr: Some(err.display().to_string()),
    }) {
        Event::Ok { data, .. } => assert_eq!(data["pipe"], true),
        e => panic!("spawn_pipe failed: {e:?}"),
    }
    attach(&mut c, "chat-abcdefgh", 0);
    c.input("chat-abcdefgh", b"one\n");
    let out = c.wait_for("chat-abcdefgh", "got:one\n", Duration::from_secs(20));
    assert!(!out.contains("one\ngot"), "no echo: {out:?}");
    assert!(!out.contains('\x1b'), "no console rendering: {out:?}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&err).unwrap_or_default().contains("oops") {
        assert!(Instant::now() < deadline, "stderr never reached its file");
        std::thread::sleep(Duration::from_millis(50));
    }
    match c.call(|rid| Request::List { rid }) {
        Event::Ok { data, .. } => {
            let p = data["panes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == "chat-abcdefgh")
                .unwrap()
                .clone();
            assert_eq!(p["pipe"], true);
        }
        e => panic!("{e:?}"),
    }
    let (_, end) = c.list_end("chat-abcdefgh");
    drop(c);
    let mut c2 = C::new(&sock);
    c2.input("chat-abcdefgh", b"two\n");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(attach(&mut c2, "chat-abcdefgh", end), (end, false));
    let out = c2.wait_for("chat-abcdefgh", "got:two\n", Duration::from_secs(10));
    assert_eq!(out, "got:two\n");
    c2.call(|rid| Request::Kill {
        rid,
        id: "chat-abcdefgh".into(),
        signal: sig::SIGTERM,
    });
    assert_eq!(c2.wait_exit("chat-abcdefgh").signal.as_deref(), Some("SIGTERM"));
}
