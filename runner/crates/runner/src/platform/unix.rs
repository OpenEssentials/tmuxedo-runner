//! Unix: today's behaviour, moved here from the modules that used it.

use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

/// The Windows known-folder layout; never on Unix (the XDG paths apply).
pub fn known_dirs() -> Option<super::paths::WindowsDirs> {
    None
}

/// The runner's endpoint when none is configured: on Unix the socket path
/// comes from the runtime folder instead.
pub fn default_runner_endpoint() -> Option<std::path::PathBuf> {
    None
}

/// Filesystem extension traits and flags.
pub mod fs {
    pub use std::os::unix::ffi::OsStrExt;
    pub use std::os::unix::fs::{symlink, DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    pub const O_NOFOLLOW: i32 = libc::O_NOFOLLOW;
    pub const O_NONBLOCK: i32 = libc::O_NONBLOCK;
    /// "Disk quota exceeded", reported like "no space".
    pub const EDQUOT: i32 = libc::EDQUOT;

    /// A symlink whose target is raw bytes (as stored in a checkpoint).
    pub fn symlink_bytes(target: &[u8], link: &std::path::Path) -> std::io::Result<()> {
        symlink(std::ffi::OsStr::from_bytes(target), link)
    }
}

pub use std::os::unix::process::CommandExt;

/// A blocking client connection to a local endpoint (the runner socket).
pub type LocalStream = std::os::unix::net::UnixStream;

pub fn connect_local(path: impl AsRef<Path>) -> io::Result<LocalStream> {
    LocalStream::connect(path)
}

/// `chmod`.
pub fn set_mode(path: impl AsRef<Path>, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// `fchmod`.
pub fn set_file_mode(f: &File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    f.set_permissions(std::fs::Permissions::from_mode(mode))
}

/// Any execute bit set.
pub fn is_executable(m: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o111 != 0
}

/// One of the runner's own folders (state, config): created if missing.
/// Unix leaves its mode to the umask and the callers' own `set_mode`, as
/// before; Windows gives it a private DACL.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// A regular file this user could run: one with an execute bit.
pub fn executable_file(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && is_executable(&m))
}

/// The file names a bare program name is looked up by on PATH: itself.
pub fn program_file_names(name: &str) -> Vec<String> {
    vec![name.to_string()]
}

/// `chown path :gid`.
/// Who a socket is shared with: a Unix group id.
pub type Group = u32;

/// `TMUXEDO_RUNNER_SOCKET_GROUP`'s value: a group id.
pub fn parse_group(s: &str) -> Option<Group> {
    s.trim().parse().ok()
}

pub fn chown_group(path: &Path, gid: &Group) -> io::Result<()> {
    std::os::unix::fs::chown(path, None, Some(*gid))
}

/// `kill(pid, sig) == 0`; a negative pid is a process group.
pub fn signal(pid: i32, sig: i32) -> bool {
    // SAFETY: plain syscall with integer arguments.
    unsafe { libc::kill(pid, sig) == 0 }
}

pub fn uid() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

/// The session id of `pid` (its session leader's pid), if it has one.
pub fn session_of(pid: i32) -> Option<i32> {
    // SAFETY: getsid only reads.
    let sid = unsafe { libc::getsid(pid) };
    (sid > 0).then_some(sid)
}

pub fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: buf is valid for its length.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let s = String::from_utf8_lossy(&buf[..end]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// The passwd entry's login shell.
pub fn passwd_shell() -> Option<String> {
    // SAFETY: getpwuid returns a pointer to static storage or null; read immediately.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_shell.is_null() {
            let s = std::ffi::CStr::from_ptr((*pw).pw_shell).to_string_lossy().into_owned();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

pub fn page_size() -> Option<u64> {
    // SAFETY: sysconf is always safe to call.
    let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    (p > 0).then_some(p as u64)
}

/// Local time of a Unix time (s).
pub fn local_tm(at_s: u64) -> Option<libc::tm> {
    // `time_t` inferred: the named alias is deprecated on musl.
    let t = at_s as _;
    // SAFETY: `tm` is plain data that localtime_r fills; both pointers are valid for the call.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&t, &mut tm).is_null() };
    ok.then_some(tm)
}

/// (free bytes for an unprivileged user, total bytes) of the filesystem holding `p`.
pub fn disk_space(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid C string and s a valid out-pointer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let frsize = if s.f_frsize > 0 {
        s.f_frsize as u64
    } else {
        s.f_bsize as u64
    };
    Some((s.f_bavail as u64 * frsize, s.f_blocks as u64 * frsize))
}

/// Start `cmd` in its own session (the holder, detached from the runner).
pub fn new_session(cmd: &mut std::process::Command) -> io::Result<()> {
    tmuxedo_holder::platform::new_session(cmd)
}

/// A signal stream: SIGTERM, SIGINT, SIGWINCH.
pub struct Signal(tokio::signal::unix::Signal);

impl Signal {
    fn of(kind: tokio::signal::unix::SignalKind) -> io::Result<Signal> {
        tokio::signal::unix::signal(kind).map(Signal)
    }
    pub fn terminate() -> io::Result<Signal> {
        Signal::of(tokio::signal::unix::SignalKind::terminate())
    }
    pub fn interrupt() -> io::Result<Signal> {
        Signal::of(tokio::signal::unix::SignalKind::interrupt())
    }
    pub fn window_change() -> io::Result<Signal> {
        Signal::of(tokio::signal::unix::SignalKind::window_change())
    }
    pub async fn recv(&mut self) -> Option<()> {
        self.0.recv().await
    }
}

/// The terminal on stdin in raw mode for the life of the value (only when
/// stdin is a terminal).
pub struct RawMode(Option<libc::termios>);

impl RawMode {
    pub fn enable() -> RawMode {
        // SAFETY: termios calls on fd 0 with a zeroed struct filled by tcgetattr.
        unsafe {
            if libc::isatty(0) != 1 {
                return RawMode(None);
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return RawMode(None);
            }
            let orig = t;
            libc::cfmakeraw(&mut t);
            libc::tcsetattr(0, libc::TCSANOW, &t);
            RawMode(Some(orig))
        }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        if let Some(t) = self.0 {
            // SAFETY: restoring the attributes read in enable().
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &t);
            }
        }
    }
}

/// (cols, rows) of the terminal on stdout.
pub fn term_size() -> Option<(u16, u16)> {
    // SAFETY: TIOCGWINSZ fills a winsize struct.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            return Some((ws.ws_col, ws.ws_row));
        }
    }
    None
}

/// A blocking local listener (the secret-exec, ssh-agent and live sockets).
pub type LocalListener = std::os::unix::net::UnixListener;

pub fn bind_local(path: impl AsRef<Path>) -> io::Result<LocalListener> {
    LocalListener::bind(path)
}

/// The socket beside the runner socket called `file_name` (`ep` names the
/// same endpoint on Windows).
pub fn sibling_endpoint(runner_socket: &Path, file_name: &str, _ep: super::pipe::Endpoint) -> std::path::PathBuf {
    runner_socket.with_file_name(file_name)
}

/// The pid at the other end of a unix socket.
pub fn peer_pid(s: &impl std::os::fd::AsRawFd) -> Option<i32> {
    let fd = s.as_raw_fd();
    #[cfg(target_os = "linux")]
    {
        let mut c = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: getsockopt writes at most `len` bytes into `c`.
        let r = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut c as *mut libc::ucred).cast(),
                &mut len,
            )
        };
        (r == 0 && c.pid > 0).then_some(c.pid)
    }
    #[cfg(target_os = "macos")]
    {
        const SOL_LOCAL: libc::c_int = 0;
        const LOCAL_PEERPID: libc::c_int = 2;
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: as above.
        let r = unsafe {
            libc::getsockopt(
                fd,
                SOL_LOCAL,
                LOCAL_PEERPID,
                (&mut pid as *mut libc::pid_t).cast(),
                &mut len,
            )
        };
        (r == 0 && pid > 0).then_some(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = fd;
        None
    }
}

/// Take ownership of an inherited stream socket and make it close-on-exec.
///
/// # Safety
/// `fd` must be an open unix stream socket this process owns and nothing else uses.
pub unsafe fn inherited_stream(fd: i32, what: &str) -> Result<LocalStream, String> {
    use std::os::fd::FromRawFd;
    if fd < 0 || libc::fcntl(fd, libc::F_GETFD) < 0 {
        return Err(format!("{what} {fd} is not an open descriptor"));
    }
    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
    Ok(LocalStream::from_raw_fd(fd))
}

pub use std::os::fd::OwnedFd;

/// Hand `fd` to the child as its fd 3.
pub fn pass_fd_as_3(cmd: &mut std::process::Command, fd: &OwnedFd) {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::process::CommandExt as _;
    let raw = fd.as_raw_fd();
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if raw == 3 {
                let flags = libc::fcntl(3, libc::F_GETFD);
                if flags < 0 || libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(raw, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// The runner's local API listener: a 0600 socket in a 0700 folder, or
/// 0660/0750 shared with `group` (crate::local::socket_group).
pub struct AsyncListener(tokio::net::UnixListener);

pub type AsyncLocalRead = tokio::net::unix::OwnedReadHalf;
pub type AsyncLocalWrite = tokio::net::unix::OwnedWriteHalf;

fn share_with(path: &Path, gid: u32, mode: u32) -> io::Result<()> {
    chown_group(path, &gid)?;
    set_mode(path, mode)
}

impl AsyncListener {
    pub async fn bind(path: &Path, group: Option<Group>) -> io::Result<AsyncListener> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
            match group {
                Some(gid) => share_with(dir, gid, 0o750)?,
                None => set_mode(dir, 0o700)?,
            }
        }
        // A live runner answers; a dead one leaves a stale file to replace.
        if tokio::net::UnixStream::connect(path).await.is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another runner is serving this socket",
            ));
        }
        let _ = std::fs::remove_file(path);
        let listener = tokio::net::UnixListener::bind(path)?;
        match group {
            Some(gid) => share_with(path, gid, 0o660)?,
            None => set_mode(path, 0o600)?,
        }
        Ok(AsyncListener(listener))
    }

    /// The next caller: its halves and its pid, when the OS says.
    pub async fn accept(&mut self) -> io::Result<(AsyncLocalRead, AsyncLocalWrite, Option<i32>)> {
        let (s, _) = self.0.accept().await?;
        let peer = peer_pid(&s);
        let (rd, wr) = s.into_split();
        Ok((rd, wr, peer))
    }
}
