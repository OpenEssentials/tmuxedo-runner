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
}

/// A pipe child: its own session, so a signal reaches what it started too.
struct GroupControl {
    pid: u32,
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
    Ok(Spawned {
        pid,
        reader: Box::new(reader),
        writer: Box::new(writer),
        control: Box::new(GroupControl { pid }),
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
