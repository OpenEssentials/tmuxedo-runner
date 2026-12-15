//! Holder in-place re-exec on Linux (plan holder-reexec, items rx-linux and
//! rx-chat).
//!
//! WORKER SAFETY: every test starts its OWN holder from the built binary on a
//! socket in a temp dir. Nothing here signals, restarts or replaces the
//! machine's installed holder (a worker may be running inside one of its panes).
//!
//! The "second build" is a copy of the test binary with its holder build
//! fingerprint (`tmuxedo_holder::BUILD`, 17 ASCII bytes) patched to another
//! value of the same length: a real binary that reports another holderBuild,
//! without a second cargo build.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::io::BufReader;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tmuxedo_holder::wire::{self, Event, Msg, Request, SpawnSpec, HOLDER_PROTO};

const BIN: &str = env!("CARGO_BIN_EXE_tmuxedo-runner");

struct Holder {
    child: Child,
    pane_pid: Option<u32>,
}

impl Drop for Holder {
    fn drop(&mut self) {
        if let Some(p) = self.pane_pid {
            // SAFETY: kill(2) on the test's own pane's process group.
            unsafe { libc::kill(-(p as i32), libc::SIGKILL) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_holder(dir: &Path) -> Holder {
    let sock = dir.join("h.sock");
    let child = Command::new(BIN)
        .args(["holder", "--ring", "67108864", "--socket"])
        .arg(&sock)
        .env_remove("TMUXEDO_HOLDER_SOCKET")
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(dir.join("holder.log")).unwrap())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while UnixStream::connect(&sock).is_err() {
        assert!(Instant::now() < until, "holder did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    Holder { child, pane_pid: None }
}

/// A copy of the binary whose holder build reads `new_build`.
fn second_build(dir: &Path, new_build: &str) -> PathBuf {
    let old = tmuxedo_holder::BUILD.as_bytes();
    assert_eq!(old.len(), new_build.len());
    let mut bytes = std::fs::read(BIN).unwrap();
    let mut n = 0;
    let mut i = 0;
    while i + old.len() <= bytes.len() {
        if &bytes[i..i + old.len()] == old {
            bytes[i..i + old.len()].copy_from_slice(new_build.as_bytes());
            n += 1;
            i += old.len();
        } else {
            i += 1;
        }
    }
    assert!(n > 0, "the build fingerprint is not in the binary");
    let p = dir.join("tmuxedo-runner-next");
    std::fs::write(&p, bytes).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

struct C {
    w: UnixStream,
    r: mpsc::Receiver<Option<Msg>>,
    rid: u64,
    hello: Event,
    data: Vec<(u64, Vec<u8>)>,
    events: Vec<Event>,
    closed: bool,
}

impl C {
    fn connect(sock: &Path) -> C {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(s) = UnixStream::connect(sock) {
                if let Some(c) = C::hello(s) {
                    return c;
                }
            }
            assert!(Instant::now() < until, "could not reach the holder");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn hello(s: UnixStream) -> Option<C> {
        let (tx, rx) = mpsc::channel();
        let mut rd = BufReader::new(s.try_clone().ok()?);
        std::thread::spawn(move || {
            while let Ok(m) = wire::read_msg(&mut rd) {
                if tx.send(Some(m)).is_err() {
                    return;
                }
            }
            let _ = tx.send(None);
        });
        let mut w = s;
        wire::write_all(
            &mut w,
            &wire::encode_json(&Request::Hello {
                proto: HOLDER_PROTO,
                client: "test".into(),
            }),
        )
        .ok()?;
        let Ok(Some(Msg::Json(j))) = rx.recv_timeout(Duration::from_secs(5)) else {
            return None;
        };
        let hello: Event = serde_json::from_slice(&j).ok()?;
        Some(C {
            w,
            r: rx,
            rid: 0,
            hello,
            data: vec![],
            events: vec![],
            closed: false,
        })
    }
    fn hello_pid_build(&self) -> (u32, String, Vec<String>) {
        match &self.hello {
            Event::Hello {
                pid, build, features, ..
            } => (*pid, build.clone().unwrap_or_default(), features.clone()),
            e => panic!("{e:?}"),
        }
    }
    fn pump(&mut self, t: Duration) {
        match self.r.recv_timeout(t) {
            Ok(Some(Msg::Json(j))) => self.events.push(serde_json::from_slice(&j).unwrap()),
            Ok(Some(Msg::Data { offset, bytes, .. })) => self.data.push((offset, bytes)),
            Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => self.closed = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    fn send(&mut self, r: &Request) {
        wire::write_all(&mut self.w, &wire::encode_json(r)).unwrap();
    }
    fn call(&mut self, make: impl FnOnce(u64) -> Request) -> Event {
        self.rid += 1;
        let rid = self.rid;
        self.send(&make(rid));
        let until = Instant::now() + Duration::from_secs(30);
        while Instant::now() < until && !self.closed {
            if let Some(i) = self.events.iter().position(|e| match e {
                Event::Ok { rid: r, .. } | Event::Error { rid: r, .. } | Event::Attached { rid: r, .. } => *r == rid,
                _ => false,
            }) {
                return self.events.remove(i);
            }
            self.pump(Duration::from_millis(100));
        }
        panic!("no answer to rid {rid} (closed: {})", self.closed);
    }
    /// Pump until the connection closes (the holder became another binary).
    fn until_closed(&mut self, t: Duration) {
        let until = Instant::now() + t;
        while !self.closed {
            assert!(Instant::now() < until, "the connection stayed open");
            self.pump(Duration::from_millis(100));
        }
    }
    /// The stream so far as one run of bytes, checking the offsets join up.
    fn stream_end(&self, from: u64) -> u64 {
        let mut at = from;
        for (o, b) in &self.data {
            assert_eq!(*o, at, "offsets jump: a gap or a repeat in the stream");
            at += b.len() as u64;
        }
        at
    }
    /// Input frames to a pane or pipe child (its stdin).
    fn send_input(&mut self, id: &str, bytes: &[u8]) {
        wire::write_all(&mut self.w, &wire::encode_data(id, 0, bytes)).unwrap();
    }
    fn bytes(&self) -> Vec<u8> {
        self.data.iter().flat_map(|d| d.1.clone()).collect()
    }
}

/// A shell that prints 1, 2, 3, … as fast as the PTY lets it, pausing a
/// little every 200 lines so the test's ring is never outrun.
const COUNTER: &str = "i=0; while :; do i=$((i+1)); echo $i; if [ $((i % 200)) = 0 ]; then sleep 0.02; fi; done";

fn spawn_counter(c: &mut C) -> u32 {
    let spec = SpawnSpec {
        id: "counter".into(),
        argv: vec!["sh".into(), "-c".into(), COUNTER.into()],
        cwd: Some("/".into()),
        env: BTreeMap::new(),
        keep_env: vec![],
        cols: 80,
        rows: 24,
    };
    match c.call(|rid| Request::Spawn { rid, spec }) {
        Event::Ok { data, .. } => data["pid"].as_u64().unwrap() as u32,
        e => panic!("spawn: {e:?}"),
    }
}

fn attach(c: &mut C, from: u64) -> u64 {
    attach_id(c, "counter", from)
}

fn attach_id(c: &mut C, id: &str, from: u64) -> u64 {
    match c.call(|rid| Request::Attach {
        rid,
        id: id.into(),
        from,
    }) {
        Event::Attached { from: f, gap, .. } => {
            assert!(!gap, "the ring lost bytes the client had not read");
            assert_eq!(f, from);
            f
        }
        e => panic!("attach: {e:?}"),
    }
}

/// Pump until the stream holds at least `n` full lines.
fn read_lines(c: &mut C, n: usize) {
    let until = Instant::now() + Duration::from_secs(30);
    while c.bytes().iter().filter(|b| **b == b'\n').count() < n {
        assert!(Instant::now() < until, "the counter stopped");
        c.pump(Duration::from_millis(100));
    }
}

/// Every line is the one before plus one, starting at 1.
fn assert_consecutive(bytes: &[u8]) -> u64 {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<&str> = text.split('\n').collect();
    lines.pop(); // after the last newline: cut mid-number, or empty
    let mut want = 1u64;
    for line in lines {
        let l = line.trim_end_matches('\r');
        assert_eq!(
            l.parse::<u64>().ok(),
            Some(want),
            "after {} came {l:?}: a gap or a duplicate",
            want - 1
        );
        want += 1;
    }
    want - 1
}

fn reexec(c: &mut C, exe: &Path) -> Option<Event> {
    c.rid += 1;
    let rid = c.rid;
    c.send(&Request::Reexec {
        rid,
        exe: exe.to_string_lossy().into_owned(),
    });
    // On success the holder answers nothing: it becomes the new binary,
    // and every connection ends. On failure it answers an error.
    let until = Instant::now() + Duration::from_secs(60);
    while Instant::now() < until && !c.closed {
        if let Some(i) = c
            .events
            .iter()
            .position(|e| matches!(e, Event::Error { rid: r, .. } | Event::Ok { rid: r, .. } if *r == rid))
        {
            return Some(c.events.remove(i));
        }
        c.pump(Duration::from_millis(100));
    }
    assert!(c.closed, "re-exec neither answered nor ended the connection");
    None
}

#[test]
fn reexec_keeps_the_holder_pid_the_pane_and_every_byte_proof_holder_reexec_rx_linux() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("h.sock");
    let mut h = start_holder(dir.path());
    let next_build = "hfeedfacecafebeef";
    assert_ne!(tmuxedo_holder::BUILD, next_build);
    let next = second_build(dir.path(), next_build);

    let mut c = C::connect(&sock);
    let (holder_pid, build, features) = c.hello_pid_build();
    assert_eq!(holder_pid, h.child.id());
    assert_eq!(build, tmuxedo_holder::BUILD);
    assert!(
        features.iter().any(|f| f == "reexec"),
        "hello lists reexec: {features:?}"
    );
    let shell_pid = spawn_counter(&mut c);
    h.pane_pid = Some(shell_pid);
    attach(&mut c, 0);
    read_lines(&mut c, 3000);

    // Re-exec while the counter is writing.
    if let Some(e) = reexec(&mut c, &next) {
        let log = std::fs::read_to_string(dir.path().join("holder.log")).unwrap_or_default();
        panic!("re-exec refused: {e:?}\n{log}");
    }
    c.until_closed(Duration::from_secs(30));
    let before = c.bytes();
    let end_before = c.stream_end(0);

    // A client reconnects and sees the same pid with the new build.
    let mut c2 = C::connect(&sock);
    let (pid2, build2, _) = c2.hello_pid_build();
    assert_eq!(pid2, holder_pid, "the holder kept its pid");
    assert_eq!(build2, next_build, "hello reports the new holderBuild");
    match c2.call(|rid| Request::List { rid }) {
        Event::Ok { data, .. } => {
            let panes = data["panes"].as_array().unwrap();
            let p = panes.iter().find(|p| p["id"] == "counter").expect("the pane survived");
            assert_eq!(p["pid"].as_u64().unwrap() as u32, shell_pid, "same shell pid");
            assert!(p["exited"].is_null(), "the shell is still running: {p}");
        }
        e => panic!("list: {e:?}"),
    }
    // Pick up exactly where the old connection stopped.
    attach(&mut c2, end_before);
    read_lines(&mut c2, 3000);
    c2.stream_end(end_before);
    let mut all = before;
    all.extend(c2.bytes());
    let last = assert_consecutive(&all);
    assert!(last >= 6000, "counted to {last}");
    assert!(
        h.child.try_wait().unwrap().is_none(),
        "the holder process is still ours and running"
    );
}

#[test]
fn a_failure_before_exec_keeps_the_old_holder_serving_proof_holder_reexec_rx_linux() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("h.sock");
    let mut h = start_holder(dir.path());
    let mut c = C::connect(&sock);
    let shell_pid = spawn_counter(&mut c);
    h.pane_pid = Some(shell_pid);
    attach(&mut c, 0);
    read_lines(&mut c, 1000);

    // A binary that is not a holder: refused before anything stops.
    for (exe, why) in [
        (PathBuf::from("/bin/true"), "resume_state"),
        (dir.path().join("missing"), "missing"),
    ] {
        match reexec(&mut c, &exe) {
            Some(Event::Error { message, .. }) => {
                assert!(message.contains(why), "the error says why: {message}");
            }
            other => panic!("expected a refusal for {}: {other:?}", exe.display()),
        }
    }
    // Still the same holder, still serving, the counter still running
    // with nothing lost.
    match c.call(|rid| Request::List { rid }) {
        Event::Ok { data, .. } => {
            assert_eq!(data["panes"][0]["pid"].as_u64().unwrap() as u32, shell_pid);
        }
        e => panic!("list: {e:?}"),
    }
    let n = c.bytes().iter().filter(|b| **b == b'\n').count();
    read_lines(&mut c, n + 1000);
    c.stream_end(0);
    assert_consecutive(&c.bytes());
    // New ops work again after the refusal.
    let mut c2 = C::connect(&sock);
    assert_eq!(c2.hello_pid_build().0, h.child.id());
    assert!(matches!(c2.call(|rid| Request::List { rid }), Event::Ok { .. }));
}

/// A scripted chat agent on pipes: each stdin line is a prompt, and its turn
/// streams `<prompt> 1`, `<prompt> 2`, … until the file `$1` exists, then
/// says `end <prompt>` and reads the next prompt. The test holds the turn
/// open (no file) across the re-exec, so the re-exec is mid-turn for sure.
const AGENT: &str = "while IFS= read -r p; do echo \"start $p\"; i=0; while :; do i=$((i+1)); echo \"$p $i\"; [ -e \"$1\" ] && break; if [ $((i % 200)) = 0 ]; then sleep 0.02; fi; done; echo \"end $p\"; done";

/// The agent's whole output is: for each prompt in order, `start p`,
/// `p 1` … `p n` with no gap or repeat, `end p`. Returns the prompts whose
/// turn ended.
fn assert_turns(bytes: &[u8], prompts: &[&str]) -> Vec<String> {
    let text = String::from_utf8(bytes.to_vec()).expect("utf-8 from the agent");
    let mut lines: Vec<&str> = text.split('\n').collect();
    lines.pop(); // after the last newline
    let mut ended = vec![];
    let mut it = lines.into_iter();
    for p in prompts {
        let Some(first) = it.next() else { break };
        assert_eq!(first, format!("start {p}"), "turn {p} starts");
        for (want, l) in (1u64..).zip(it.by_ref()) {
            if l == format!("end {p}") {
                ended.push(p.to_string());
                break;
            }
            assert_eq!(
                l,
                format!("{p} {want}"),
                "turn {p}: a gap or a duplicate after {}",
                want - 1
            );
        }
    }
    assert!(it.next().is_none(), "output after the last expected turn");
    ended
}

#[test]
fn a_chat_mid_turn_survives_a_reexec_proof_holder_reexec_rx_chat() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("h.sock");
    let finish = dir.path().join("finish");
    let mut h = start_holder(dir.path());
    let next_build = "hfeedfacecafebeef";
    let next = second_build(dir.path(), next_build);

    let mut c = C::connect(&sock);
    let (holder_pid, _, features) = c.hello_pid_build();
    assert!(
        features.iter().any(|f| f == "reexec"),
        "hello lists reexec: {features:?}"
    );
    let spec = SpawnSpec {
        id: "chat".into(),
        argv: vec![
            "sh".into(),
            "-c".into(),
            AGENT.into(),
            "agent".into(),
            finish.to_string_lossy().into_owned(),
        ],
        cwd: Some("/".into()),
        env: BTreeMap::new(),
        keep_env: vec![],
        cols: 80,
        rows: 24,
    };
    let agent_pid = match c.call(|rid| Request::SpawnPipe {
        rid,
        spec,
        stderr: Some(dir.path().join("agent.stderr").to_string_lossy().into_owned()),
    }) {
        Event::Ok { data, .. } => data["pid"].as_u64().unwrap() as u32,
        e => panic!("spawn_pipe: {e:?}"),
    };
    h.pane_pid = Some(agent_pid);
    attach_id(&mut c, "chat", 0);
    // The first prompt starts a turn; the second is queued behind it, as a
    // message the user sends while the agent is still answering.
    c.send_input("chat", b"one\n");
    read_lines(&mut c, 3000);
    c.send_input("chat", b"two\n");
    read_lines(&mut c, 6000);

    // Re-exec mid-turn.
    if let Some(e) = reexec(&mut c, &next) {
        let log = std::fs::read_to_string(dir.path().join("holder.log")).unwrap_or_default();
        panic!("re-exec refused: {e:?}\n{log}");
    }
    c.until_closed(Duration::from_secs(30));
    let before = c.bytes();
    let end_before = c.stream_end(0);
    assert!(
        assert_turns(&before, &["one"]).is_empty(),
        "the turn was still running at the re-exec"
    );

    let mut c2 = C::connect(&sock);
    let (pid2, build2, _) = c2.hello_pid_build();
    assert_eq!(pid2, holder_pid, "the holder kept its pid");
    assert_eq!(build2, next_build, "hello reports the new holderBuild");
    match c2.call(|rid| Request::List { rid }) {
        Event::Ok { data, .. } => {
            let panes = data["panes"].as_array().unwrap();
            let p = panes.iter().find(|p| p["id"] == "chat").expect("the chat survived");
            assert_eq!(p["pid"].as_u64().unwrap() as u32, agent_pid, "same agent pid");
            assert_eq!(p["pipe"], true, "still a pipe child: {p}");
            assert!(p["exited"].is_null(), "the agent is still running: {p}");
        }
        e => panic!("list: {e:?}"),
    }
    // Pick up where the old connection stopped, let the turn finish, and
    // the queued prompt is answered after it.
    attach_id(&mut c2, "chat", end_before);
    // The turn goes on streaming under the new binary.
    read_lines(&mut c2, 1000);
    std::fs::write(&finish, b"").unwrap();
    // A third prompt sent to the new binary reaches the same stdin.
    c2.send_input("chat", b"three\n");
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let mut all = before.clone();
        all.extend(c2.bytes());
        c2.stream_end(end_before);
        if assert_turns(&all, &["one", "two", "three"]).len() == 3 {
            break;
        }
        assert!(Instant::now() < until, "the turns did not all end");
        c2.pump(Duration::from_millis(100));
    }
    assert!(
        h.child.try_wait().unwrap().is_none(),
        "the holder is still ours and running"
    );
}
