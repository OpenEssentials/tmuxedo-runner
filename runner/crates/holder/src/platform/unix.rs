//! Unix: sockets, flock, process groups and modes. Today's behaviour, moved
//! here from `server.rs`, `client.rs` and `lib.rs` unchanged (starting a
//! pane or a pipe child included).

use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

/// The holder's listening endpoint and one accepted connection.
pub type Listener = std::os::unix::net::UnixListener;
pub type Stream = std::os::unix::net::UnixStream;
/// The runner side of a holder connection.
pub type AsyncStream = tokio::net::UnixStream;

/// The home folder: `$HOME`, else `/tmp`.
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// Try for an exclusive lock on `f` without waiting; released when `f` drops.
pub fn try_lock(f: &std::fs::File) -> bool {
    // SAFETY: flock on a valid fd.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// True while a holder holds the lock beside `socket`.
pub fn holder_alive(socket: &Path) -> bool {
    let Ok(f) = std::fs::OpenOptions::new()
        .write(true)
        .open(socket.with_extension("lock"))
    else {
        return false;
    };
    !try_lock(&f)
}

/// Descriptors the holder asks for. It keeps a few per pane, so the usual soft
/// limit of 1024 is full at about 330 panes and every new one fails.
const FD_LIMIT: libc::rlim_t = 65_536;

/// Raise the soft descriptor limit to [`FD_LIMIT`], or to the hard limit where
/// that is lower; never lower it. Panes inherit it.
pub fn raise_fd_limit() {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit writes the struct it is given; setrlimit reads it.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) != 0 {
            return;
        }
        let want = FD_LIMIT.min(l.rlim_max);
        if l.rlim_cur >= want {
            return;
        }
        l.rlim_cur = want;
        if libc::setrlimit(libc::RLIMIT_NOFILE, &l) != 0 {
            eprintln!(
                "holder: cannot raise the open file limit to {want}: {}",
                io::Error::last_os_error()
            );
        }
    }
}

/// Create `dir` (and parents), mode 0700.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

/// Take an exclusive lock so two holders never share a socket path. The
/// returned file must stay open for the life of the process.
fn lock_file(path: &Path) -> io::Result<std::fs::File> {
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    if !try_lock(&f) {
        return Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("another holder holds {}", path.display()),
        ));
    }
    Ok(f)
}

/// What keeps the endpoint ours while the holder runs (the lock file).
pub type BindGuard = std::fs::File;

/// Bind the holder socket (0600, dir 0700) under an exclusive lock.
pub fn bind_holder(socket: &Path) -> io::Result<(Listener, BindGuard)> {
    let dir = socket
        .parent()
        .ok_or_else(|| io::Error::other("socket path has no parent"))?;
    private_dir(dir)?;
    let lock = lock_file(&socket.with_extension("lock"))?;
    // We hold the lock, so any socket file left behind is stale.
    let _ = std::fs::remove_file(socket);
    let listener = Listener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, lock))
}

/// Close both directions of a connection (a dead client).
pub fn shutdown(s: &Stream) {
    let _ = s.shutdown(std::net::Shutdown::Both);
}

/// Connect to the holder (the runner side).
pub async fn connect_async(socket: &Path) -> io::Result<AsyncStream> {
    AsyncStream::connect(socket).await
}

/// Split a connection into owned read and write halves.
pub fn split_async(
    s: AsyncStream,
) -> (
    impl tokio::io::AsyncRead + Unpin + Send + 'static,
    impl tokio::io::AsyncWrite + Unpin + Send + 'static,
) {
    s.into_split()
}

/// Whether `pid` is in the session `leader` started (each child is a
/// session leader).
fn in_session(leader: u32, pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: getsid only reads.
    let sid = unsafe { libc::getsid(pid) };
    sid > 0 && sid as u32 == leader
}

/// Signal `pid`'s process group (it is a session leader), else `pid` alone.
pub fn signal_group(pid: u32, sig: i32) -> io::Result<()> {
    let pid = pid as libc::pid_t;
    // SAFETY: plain syscall with integer arguments.
    if unsafe { libc::kill(-pid, sig) } == 0 {
        return Ok(());
    }
    if unsafe { libc::kill(pid, sig) } == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

/// Start `cmd` in its own session (and process group), so a signal to the
/// group reaches the tools it starts too.
pub fn new_session(cmd: &mut Command) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

/// The signal that ended a child, if one did.
pub fn exit_signal(s: &ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    s.signal()
}

/// Open `path` for appending, created 0600.
pub fn open_private_append(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

// ---- children: PTY panes and pipe children ----

use super::{signal_name, ChildSpec, Control, Spawned};
use crate::state::PaneFds;
use crate::wire::ExitInfo;
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use std::sync::Mutex;

/// A pane's PTY master (kept open for the pane's life) and its child's
/// session, which a signal reaches as a group.
struct PtyControl {
    pid: u32,
    master: Mutex<Box<dyn MasterPty + Send>>,
}

impl Control for PtyControl {
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        self.master
            .lock()
            .unwrap()
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| io::Error::other(e.to_string()))
    }
    fn signal(&self, sig: i32) -> io::Result<()> {
        // The child is a session (and so process-group) leader: signal the group.
        signal_group(self.pid, sig)
    }
    fn contains(&self, pid: u32) -> bool {
        in_session(self.pid, pid)
    }
    fn handoff_fds(&self) -> PaneFds {
        PaneFds {
            master: self.master.lock().unwrap().as_raw_fd(),
            ..Default::default()
        }
    }
}

/// A pipe child: its own session, so a signal reaches what it started too.
/// Its stdin and stdout fds are noted (not owned: the writer and reader own
/// them) for a hand-off.
struct GroupControl {
    pid: u32,
    stdin: Option<i32>,
    stdout: Option<i32>,
}

impl Control for GroupControl {
    fn resize(&self, _cols: u16, _rows: u16) -> io::Result<()> {
        Ok(())
    }
    fn signal(&self, sig: i32) -> io::Result<()> {
        signal_group(self.pid, sig)
    }
    fn contains(&self, pid: u32) -> bool {
        in_session(self.pid, pid)
    }
    fn handoff_fds(&self) -> PaneFds {
        PaneFds {
            master: None,
            stdin: self.stdin,
            stdout: self.stdout,
        }
    }
}

/// Start a terminal pane: a PTY of `cols` x `rows`, the child in its own
/// session on the slave side.
pub fn spawn_pane(spec: &ChildSpec, cols: u16, rows: u16) -> io::Result<Spawned> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| io::Error::other(e.to_string()))?;

    let mut cmd = CommandBuilder::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..]);
    cmd.env_clear();
    for (k, v) in spec.env {
        cmd.env(k, v);
    }
    if let Some(cwd) = spec.cwd {
        cmd.cwd(cwd);
    }
    let mut child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| io::Error::other(e.to_string()))?;
    drop(pair.slave);
    let pid = child.process_id().unwrap_or(0);
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| io::Error::other(e.to_string()))?;
    let writer = pair.master.take_writer().map_err(|e| io::Error::other(e.to_string()))?;
    Ok(Spawned {
        pid,
        reader,
        writer,
        control: Box::new(PtyControl {
            pid,
            master: Mutex::new(pair.master),
        }),
        wait: Box::new(move || match child.wait() {
            Ok(s) => ExitInfo {
                code: if s.signal().is_some() {
                    None
                } else {
                    Some(s.exit_code() as i32)
                },
                signal: s.signal().map(str::to_owned),
            },
            Err(_) => ExitInfo {
                code: None,
                signal: None,
            },
        }),
    })
}

/// Start a pipe child: stdin and stdout piped, stderr appended to
/// `stderr` (created 0600) or discarded.
pub fn spawn_pipe(spec: &ChildSpec, stderr: Option<&Path>) -> io::Result<Spawned> {
    use std::process::Stdio;
    let mut cmd = Command::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..]);
    cmd.env_clear();
    for (k, v) in spec.env {
        cmd.env(k, v);
    }
    if let Some(cwd) = spec.cwd {
        cmd.current_dir(cwd);
    }
    let err = match stderr {
        Some(path) => Stdio::from(open_private_append(path)?),
        None => Stdio::null(),
    };
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(err);
    // Its own session (and process group), like a pane's child: a signal
    // to the group reaches the tools it started too.
    new_session(&mut cmd)?;
    let mut child = cmd.spawn()?;
    let pid = child.id();
    let reader = child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?;
    let writer = child.stdin.take().ok_or_else(|| io::Error::other("no stdin"))?;
    let (stdin, stdout) = (Some(writer.as_raw_fd()), Some(reader.as_raw_fd()));
    Ok(Spawned {
        pid,
        reader: Box::new(reader),
        writer: Box::new(writer),
        control: Box::new(GroupControl { pid, stdin, stdout }),
        wait: Box::new(move || match child.wait() {
            Ok(s) => ExitInfo {
                code: s.code(),
                signal: exit_signal(&s).map(signal_name),
            },
            Err(_) => ExitInfo {
                code: None,
                signal: None,
            },
        }),
    })
}

// ---- hand-off (crate::state): fds a re-exec keeps, and children rebuilt from them ----

use std::os::fd::{FromRawFd, OwnedFd, RawFd};

/// Whether `fd` is open in this process.
pub fn fd_open(fd: RawFd) -> bool {
    // SAFETY: F_GETFD only reads the fd's flags.
    fd >= 0 && unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1
}

/// The process group `pid` is in, 0 if it has gone.
pub fn process_group(pid: u32) -> u32 {
    // SAFETY: getpgid only reads.
    let g = unsafe { libc::getpgid(pid as libc::pid_t) };
    if g > 0 {
        g as u32
    } else {
        0
    }
}

/// The listening socket's and the lock's fd numbers.
pub fn handoff_fds(listener: &Listener, lock: &BindGuard) -> (RawFd, RawFd) {
    (listener.as_raw_fd(), lock.as_raw_fd())
}

/// Take the inherited listening socket and lock back. The caller has
/// checked both are open; from here on this process owns them.
pub fn restore_listener(listener_fd: RawFd, lock_fd: RawFd) -> io::Result<(Listener, BindGuard)> {
    if !fd_open(listener_fd) || !fd_open(lock_fd) {
        return Err(io::Error::other("listener or lock fd is not open"));
    }
    // SAFETY: both fds were handed over by the old holder and nothing else owns them.
    unsafe { Ok((Listener::from_raw_fd(listener_fd), std::fs::File::from_raw_fd(lock_fd))) }
}

/// A PTY master taken over from an earlier holder: resized with
/// TIOCSWINSZ, its child signalled as a group.
struct RestoredPty {
    pid: u32,
    master: OwnedFd,
}

impl Control for RestoredPty {
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ reads a winsize from a valid pointer.
        if unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    fn signal(&self, sig: i32) -> io::Result<()> {
        signal_group(self.pid, sig)
    }
    fn contains(&self, pid: u32) -> bool {
        in_session(self.pid, pid)
    }
    fn handoff_fds(&self) -> PaneFds {
        PaneFds {
            master: Some(self.master.as_raw_fd()),
            ..Default::default()
        }
    }
}

fn take_fd(fd: Option<RawFd>, what: &str) -> io::Result<OwnedFd> {
    match fd {
        Some(fd) if fd_open(fd) => {
            // SAFETY: an inherited fd named in the state; nothing else owns it.
            Ok(unsafe { OwnedFd::from_raw_fd(fd) })
        }
        Some(fd) => Err(io::Error::other(format!("{what} fd {fd} is not open"))),
        None => Err(io::Error::other(format!("no {what} fd in the state"))),
    }
}

/// Reap `pid` (a child of this process: a re-exec keeps the pid, so the
/// children started before it are still ours).
fn wait_pid(pid: u32) -> ExitInfo {
    let mut status = 0;
    loop {
        // SAFETY: waitpid writes the status into a valid int.
        let r = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, 0) };
        if r == pid as libc::pid_t {
            break;
        }
        if r == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return ExitInfo {
            code: None,
            signal: None,
        };
    }
    if libc::WIFEXITED(status) {
        ExitInfo {
            code: Some(libc::WEXITSTATUS(status)),
            signal: None,
        }
    } else if libc::WIFSIGNALED(status) {
        ExitInfo {
            code: None,
            signal: Some(signal_name(libc::WTERMSIG(status))),
        }
    } else {
        ExitInfo {
            code: None,
            signal: None,
        }
    }
}

/// A running child rebuilt from the fds an earlier holder handed over: a
/// terminal pane from its PTY master, a pipe child from its stdin and stdout.
pub fn restore_child(pid: u32, fds: PaneFds, pipe: bool) -> io::Result<Spawned> {
    let (reader, writer, control): (std::fs::File, std::fs::File, Box<dyn Control>) = if pipe {
        let stdout = take_fd(fds.stdout, "stdout")?;
        let stdin = take_fd(fds.stdin, "stdin")?;
        let control = GroupControl {
            pid,
            stdin: Some(stdin.as_raw_fd()),
            stdout: Some(stdout.as_raw_fd()),
        };
        (stdout.into(), stdin.into(), Box::new(control))
    } else {
        let master = take_fd(fds.master, "PTY master")?;
        let reader = master.try_clone()?;
        let writer = master.try_clone()?;
        (reader.into(), writer.into(), Box::new(RestoredPty { pid, master }))
    };
    Ok(Spawned {
        pid,
        reader: Box::new(reader),
        writer: Box::new(writer),
        control,
        wait: Box::new(move || wait_pid(pid)),
    })
}
