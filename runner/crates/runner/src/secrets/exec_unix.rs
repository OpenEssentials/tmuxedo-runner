//! The Unix transport of `secret exec`: the request and the caller's three
//! descriptors over a 0600 unix socket (SCM_RIGHTS). See the parent module.

use super::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};

// ── server (in the runner) ───────────────────────────────────────────────

/// Serve the socket on a thread; each request goes to `ask`.
pub fn serve(path: &Path, ask: tokio::sync::mpsc::UnboundedSender<ExecAsk>) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path)?;
    crate::platform::set_mode(path, 0o600)?;
    std::thread::Builder::new().name("secret-exec".into()).spawn(move || {
        for s in l.incoming().flatten() {
            let ask = ask.clone();
            let _ = std::thread::Builder::new()
                .name("secret-exec-run".into())
                .spawn(move || handle(s, ask));
        }
    })?;
    Ok(())
}

fn reply(s: &mut UnixStream, v: Value) {
    let _ = s.write_all(format!("{v}\n").as_bytes());
}

fn handle(mut s: UnixStream, ask: tokio::sync::mpsc::UnboundedSender<ExecAsk>) {
    let Some(pid) = crate::platform::peer_pid(&s) else {
        return reply(
            &mut s,
            json!({"error": {"code": "forbidden", "message": "unknown caller"}}),
        );
    };
    let (line, fds) = match recv_with_fds(&s) {
        Ok(x) => x,
        Err(e) => return reply(&mut s, json!({"error": {"code": "invalid_request", "message": e}})),
    };
    let req: Value = match serde_json::from_slice(&line) {
        Ok(v) => v,
        Err(_) => {
            return reply(
                &mut s,
                json!({"error": {"code": "invalid_request", "message": "not JSON"}}),
            )
        }
    };
    if fds.len() != 3 {
        return reply(
            &mut s,
            json!({"error": {"code": "invalid_request", "message": "stdio not passed"}}),
        );
    }
    let Asked {
        names,
        drops,
        file,
        argv,
    } = match parse_asked(&req) {
        Ok(a) => a,
        Err((code, message)) => return reply(&mut s, json!({"error": {"code": code, "message": message}})),
    };
    let cwd = PathBuf::from(req["cwd"].as_str().unwrap_or("/"));
    let path = req["path"].as_str().unwrap_or("/usr/bin:/bin");
    let Some(program) = resolve_program(&argv[0], path, &cwd) else {
        return reply(
            &mut s,
            json!({"error": {"code": "not_found", "message": format!("{}: command not found", argv[0])}}),
        );
    };
    let mcp = match (req["mcp"]["plugin"].as_str(), req["mcp"]["server"].as_str()) {
        (Some(p), Some(sv)) => Some((p.to_string(), sv.to_string())),
        _ => None,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = ask.send(ExecAsk {
        pid,
        names,
        drops,
        file,
        program: program.display().to_string(),
        mcp,
        reply: tx,
    });
    let values = match rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(Ok(v)) => v,
        Ok(Err((code, message))) => return reply(&mut s, json!({"error": {"code": code, "message": message}})),
        Err(_) => {
            return reply(
                &mut s,
                json!({"error": {"code": "timeout", "message": "the runner did not answer"}}),
            )
        }
    };
    // `--file` (§9.3): each key on its own pipe, written and closed before
    // the program starts; only the read end reaches it, as `/dev/fd/N`.
    let mut pipes: Vec<OwnedFd> = vec![];
    let mut paths: Vec<(String, String)> = vec![];
    if file {
        for (k, v) in &values {
            match value_pipe(v) {
                Ok(r) => {
                    paths.push((k.clone(), fd_path(r.as_raw_fd())));
                    pipes.push(r);
                }
                Err(e) => {
                    return reply(
                        &mut s,
                        json!({"error": {"code": "spawn_failed", "message": format!("{k} as a file: {e}")}}),
                    )
                }
            }
        }
    }
    let argv = if file { rewrite_drop_args(&argv, &paths) } else { argv };
    let mut fds = fds.into_iter();
    let (i, o, e) = (fds.next().unwrap(), fds.next().unwrap(), fds.next().unwrap());
    let mut cmd = std::process::Command::new(&program);
    cmd.arg0(&argv[0]).args(&argv[1..]).current_dir(&cwd);
    cmd.stdin(std::process::Stdio::from(i))
        .stdout(std::process::Stdio::from(o))
        .stderr(std::process::Stdio::from(e));
    if let Some(env) = req["env"].as_object() {
        cmd.env_clear();
        for (k, v) in env {
            if let Some(v) = v.as_str() {
                cmd.env(k, v);
            }
        }
    }
    if file {
        // NAME_FILE, not NAME: a program that needs the file does not also get the value.
        for (k, p) in &paths {
            cmd.env(format!("{k}_FILE"), p);
        }
        let keep: Vec<RawFd> = pipes.iter().map(|p| p.as_raw_fd()).collect();
        // SAFETY: only fcntl, async-signal-safe, between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                for &fd in &keep {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    } else {
        for (k, v) in &values {
            cmd.env(k, std::ffi::OsStr::from_bytes(v));
        }
    }
    drop(values);
    // Its own process group, so a forwarded signal reaches what it starts too.
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return reply(
                &mut s,
                json!({"error": {"code": "spawn_failed", "message": format!("{}: {e}", argv[0])}}),
            )
        }
    };
    // The runner's copies of the read ends: only the program holds them now.
    drop(pipes);
    let cpid = child.id() as i32;
    reply(&mut s, json!({"started": cpid}));
    // Forward signals the caller relays.
    if let Ok(r) = s.try_clone() {
        let _ = std::thread::Builder::new()
            .name("secret-exec-sig".into())
            .spawn(move || {
                let mut r = BufReader::new(r);
                let mut line = String::new();
                while r.read_line(&mut line).unwrap_or(0) > 0 {
                    if let Some(n) = line.trim().strip_prefix("signal ").and_then(|n| n.parse::<i32>().ok()) {
                        if [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT].contains(&n) {
                            // SAFETY: plain syscall on the child's group.
                            unsafe { libc::kill(-cpid, n) };
                        }
                    }
                    line.clear();
                }
            });
    }
    use std::os::unix::process::ExitStatusExt;
    match child.wait() {
        Ok(st) => match (st.code(), st.signal()) {
            (Some(c), _) => reply(&mut s, json!({"exit": c})),
            (None, Some(sig)) => reply(&mut s, json!({"signal": sig})),
            _ => reply(&mut s, json!({"exit": 1})),
        },
        Err(_) => reply(&mut s, json!({"exit": 1})),
    }
}

/// A pipe holding `value`, its write end closed: the read end (close-on-exec,
/// numbered 3 or above so the program's stdio cannot replace it). A value
/// fits a pipe's buffer on every platform (at most 8 KiB), so the write never
/// waits for a reader.
pub(super) fn value_pipe(value: &[u8]) -> std::io::Result<OwnedFd> {
    use std::io::Write as _;
    if value.len() > tmuxedo_protocol::drop::MAX_VALUE_BYTES {
        return Err(std::io::Error::other("too large for a pipe"));
    }
    let mut p = [0 as RawFd; 2];
    // SAFETY: pipe(2) into a local array. Linux makes both ends
    // close-on-exec atomically; macOS (no pipe2) right after.
    #[cfg(target_os = "linux")]
    let rc = unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(not(target_os = "linux"))]
    let rc = unsafe { libc::pipe(p.as_mut_ptr()) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the kernel just gave us these two descriptors.
    let (mut r, w) = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
    for fd in [r.as_raw_fd(), w.as_raw_fd()] {
        // SAFETY: plain fcntl on our own descriptors.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    if r.as_raw_fd() < 3 {
        // SAFETY: F_DUPFD_CLOEXEC gives a new descriptor we own.
        let d = unsafe { libc::fcntl(r.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
        if d < 0 {
            return Err(std::io::Error::last_os_error());
        }
        r = unsafe { OwnedFd::from_raw_fd(d) };
    }
    let mut w = std::fs::File::from(w);
    w.write_all(value)?;
    drop(w);
    Ok(r)
}

use crate::platform::fs::OsStrExt;
use crate::platform::CommandExt;

/// Read one message (up to 64 KiB of JSON) and any descriptors passed with it.
pub(super) fn recv_with_fds(s: &UnixStream) -> Result<(Vec<u8>, Vec<OwnedFd>), String> {
    let mut buf = vec![0u8; 64 * 1024];
    let mut cmsg = vec![0u8; unsafe { libc::CMSG_SPACE((std::mem::size_of::<RawFd>() * 3) as u32) } as usize];
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: msghdr points at our buffers for the call's duration.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg.as_mut_ptr().cast();
    msg.msg_controllen = cmsg.len() as _;
    let n = unsafe { libc::recvmsg(s.as_raw_fd(), &mut msg, 0) };
    if n <= 0 {
        return Err("nothing received".into());
    }
    let mut fds = vec![];
    // SAFETY: walking the control messages the kernel wrote.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(c) as *const RawFd;
                let count = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / std::mem::size_of::<RawFd>();
                for i in 0..count {
                    let fd = std::ptr::read_unaligned(data.add(i));
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err("too many descriptors".into());
    }
    // A stream socket can split the message (macOS's local socket buffer is
    // 8 KiB and the caller's environment is often larger): read to the newline.
    let mut have = n as usize;
    // Bounded, and cleared after: the same socket later waits on the caller's signals.
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    while !buf[..have].contains(&b'\n') && have < buf.len() {
        match (&*s).read(&mut buf[have..]) {
            Ok(0) => break,
            Ok(k) => have += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    let _ = s.set_read_timeout(None);
    buf.truncate(have);
    if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
        buf.truncate(nl);
    }
    Ok((buf, fds))
}

// ── client (the CLI in a pane) ───────────────────────────────────────────

/// Send `data` with `fds` attached to its first bytes. Only a short first part
/// goes with the descriptors (a stream socket may take less, and a small send
/// buffer refuses a large message with them); the rest follows as plain bytes.
pub(super) fn send_with_fds(mut s: &UnixStream, data: &[u8], fds: &[RawFd]) -> std::io::Result<()> {
    let first = &data[..data.len().min(1024)];
    let sent = sendmsg_fds(s, first, fds)?;
    s.write_all(&data[sent..])
}

fn sendmsg_fds(s: &UnixStream, data: &[u8], fds: &[RawFd]) -> std::io::Result<usize> {
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) } as usize;
    let mut cmsg = vec![0u8; space];
    let mut iov = libc::iovec {
        iov_base: data.as_ptr() as *mut _,
        iov_len: data.len(),
    };
    // SAFETY: msghdr and the control buffer live for the call.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c) as *mut RawFd, fds.len());
        loop {
            let n = libc::sendmsg(s.as_raw_fd(), &msg, 0);
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

/// Run `argv` with secrets `names` through the runner; returns the exit code
/// to exit with (128+n for a signal, as a shell reports it).
/// `drops`: `names` are dropped keys (`--drop`), sent as `drops`.
pub fn client(
    socket: &Path,
    names: &[String],
    drops: bool,
    file: bool,
    argv: &[String],
    mcp: Option<(&str, &str)>,
) -> Result<i32, String> {
    let s = UnixStream::connect(socket).map_err(|e| {
        format!(
            "the runner is not reachable at {} ({e}); run this in a tmuxedo pane",
            socket.display()
        )
    })?;
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "/".into());
    let env: serde_json::Map<String, Value> = std::env::vars().map(|(k, v)| (k, Value::String(v))).collect();
    let mut req = json!({
        "argv": argv, "cwd": cwd,
        "path": std::env::var("PATH").unwrap_or_default(), "env": env,
    });
    req[if drops { "drops" } else { "names" }] = json!(names);
    if file {
        req["file"] = json!(true);
    }
    if let Some((p, sv)) = mcp {
        req["mcp"] = json!({"plugin": p, "server": sv});
    }
    let mut line = req.to_string().into_bytes();
    line.push(b'\n');
    // Signals go to the runner, which relays them to the program's group.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: sigset manipulation on a local.
    unsafe {
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            libc::sigaddset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    send_with_fds(&s, &line, &[0, 1, 2]).map_err(|e| format!("talking to the runner: {e}"))?;
    let mut r = BufReader::new(s.try_clone().map_err(|e| e.to_string())?);
    let mut first = String::new();
    r.read_line(&mut first).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&first).map_err(|_| "the runner closed the connection".to_string())?;
    if let Some(e) = v.get("error") {
        return Err(format!(
            "{}: {}",
            e["code"].as_str().unwrap_or("error"),
            e["message"].as_str().unwrap_or("")
        ));
    }
    let mut w = s;
    std::thread::spawn(move || loop {
        let mut sig: libc::c_int = 0;
        // SAFETY: sigwait on the set blocked above.
        if unsafe { libc::sigwait(&set, &mut sig) } == 0 && w.write_all(format!("signal {sig}\n").as_bytes()).is_err() {
            return;
        }
    });
    let mut last = String::new();
    r.read_line(&mut last).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&last).map_err(|_| "the runner went away".to_string())?;
    Ok(match (v["exit"].as_i64(), v["signal"].as_i64()) {
        (Some(c), _) => c as i32,
        (None, Some(s)) => 128 + s as i32,
        _ => 1,
    })
}
