//! Linux only: what an in-place re-exec needs (plan holder-reexec, rx-linux).
//! Readers that can be parked without losing a byte (poll before read, with a
//! wake pipe), waiters that see an exit without reaping it, the state in a
//! memfd, FD_CLOEXEC, and execve.

use std::ffi::CString;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

/// A pipe whose read end every parked-able reader polls beside its own fd.
/// One byte in it wakes them all (nobody reads it until the pause ends).
pub fn wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes two fds into a valid array.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both fds are new and ours.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

pub fn wake(w: &OwnedFd) {
    // SAFETY: a one-byte write from a valid buffer; a full pipe is already awake.
    unsafe { libc::write(w.as_raw_fd(), b"w".as_ptr().cast(), 1) };
}

pub fn drain(r: &OwnedFd) {
    let mut buf = [0u8; 64];
    // SAFETY: reads into a valid buffer; the fd is non-blocking.
    while unsafe { libc::read(r.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

/// Block until `fd` has something to read (or hung up: the read then says
/// so), true; or until `wake` is readable, false.
pub fn wait_readable(fd: RawFd, wake: RawFd) -> bool {
    let mut p = [
        libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        // SAFETY: poll on a valid array of two pollfds.
        let r = unsafe { libc::poll(p.as_mut_ptr(), 2, -1) };
        if r == -1 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            // Let the read find out what is wrong.
            return true;
        }
        if p[1].revents != 0 {
            return false;
        }
        if p[0].revents != 0 {
            return true;
        }
    }
}

/// Block until child `pid` has exited, without reaping it: the caller reaps
/// only once a re-exec is not in the middle of handing it over.
pub fn await_exit(pid: u32) {
    loop {
        // SAFETY: waitid writes into a zeroed siginfo_t.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if r == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return;
    }
}

pub fn set_cloexec(fd: RawFd, on: bool) -> io::Result<()> {
    // SAFETY: F_GETFD/F_SETFD only change the fd's flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    let want = if on {
        flags | libc::FD_CLOEXEC
    } else {
        flags & !libc::FD_CLOEXEC
    };
    // SAFETY: as above.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, want) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The hand-off state in an anonymous memory file, read from the start.
/// Close-on-exec until the caller clears it with the others.
pub fn memfd_with(bytes: &[u8]) -> io::Result<OwnedFd> {
    let name = CString::new("tmuxedo-holder-state").unwrap();
    // SAFETY: memfd_create with a valid name.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new fd that is ours.
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    f.write_all(bytes)?;
    // SAFETY: lseek on our own fd.
    if unsafe { libc::lseek(fd, 0, libc::SEEK_SET) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(f.into())
}

/// Replace this process with `exe args…` (same environment). Returns only
/// on failure.
pub fn exec(exe: &Path, args: &[String]) -> io::Error {
    let Ok(path) = CString::new(exe.as_os_str().as_bytes()) else {
        return io::Error::other("the binary's path has a NUL in it");
    };
    let mut argv: Vec<CString> = vec![path.clone()];
    for a in args {
        match CString::new(a.as_bytes()) {
            Ok(c) => argv.push(c),
            Err(_) => return io::Error::other("an argument has a NUL in it"),
        }
    }
    let mut ptrs: Vec<*const libc::c_char> = argv.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // SAFETY: a NUL-terminated argv of valid C strings; execv keeps environ.
    unsafe { libc::execv(path.as_ptr(), ptrs.as_ptr()) };
    io::Error::last_os_error()
}

/// Whether `exe` can take over this holder: its `version --json` lists the
/// `resume_state` feature and reads `state_version`. Err says why not.
pub fn check_binary(exe: &Path, state_version: u32) -> Result<(), String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new(exe)
        .args(["version", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e} (missing or not executable)", exe.display()))?;
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} version --json did not answer", exe.display()));
            }
        }
    }
    let mut out = Vec::new();
    if let Some(mut so) = child.stdout.take() {
        use std::io::Read;
        let _ = so.read_to_end(&mut out);
    }
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
    let features: Vec<&str> = v["holderFeatures"]
        .as_array()
        .map(|a| a.iter().filter_map(|f| f.as_str()).collect())
        .unwrap_or_default();
    if !features.contains(&crate::wire::FEATURE_RESUME_STATE) {
        return Err(format!(
            "{} does not take over a holder (no {} in its version --json)",
            exe.display(),
            crate::wire::FEATURE_RESUME_STATE
        ));
    }
    match v["holderStateVersion"].as_u64() {
        Some(n) if n == u64::from(state_version) => Ok(()),
        other => Err(format!(
            "{} reads hand-off state version {other:?}, this holder writes {state_version}",
            exe.display()
        )),
    }
}
