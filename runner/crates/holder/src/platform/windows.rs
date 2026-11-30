//! Windows: named pipes with explicit DACLs (docs/design/windows.md §4),
//! known folders (§6), file locks. Panes (ConPTY, job objects, §3) are in
//! `conpty.rs`.

use super::paths::WindowsDirs;
use super::pipe::{dir_sddl, pipe_sddl, Sid};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    GetLastError, LocalFree, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
    ERROR_SEM_TIMEOUT, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, SetFileSecurityW, TokenUser, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, LockFileEx, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED,
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcess, OpenProcessToken, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, FOLDERID_Profile, SHGetKnownFolderPath};

const PIPE_BUFFER: u32 = 64 * 1024;

pub(super) fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// A NUL-terminated wide string from the OS.
///
/// # Safety
/// `p` is null or points at a NUL-terminated UTF-16 string.
unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
}

/// Take ownership of a handle the OS returned, or the last error.
pub(super) fn owned(h: HANDLE) -> io::Result<OwnedHandle> {
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle nobody else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(h as RawHandle) })
}

pub(super) fn raw(h: &impl AsRawHandle) -> HANDLE {
    h.as_raw_handle() as HANDLE
}

// ---- known folders (§6) ----

fn known_folder(id: &windows_sys::core::GUID) -> io::Result<String> {
    let mut p: *mut u16 = null_mut();
    // SAFETY: out-pointer; the buffer is freed with CoTaskMemFree either way.
    let hr = unsafe { SHGetKnownFolderPath(id, 0, null_mut(), &mut p) };
    // SAFETY: on success `p` is a NUL-terminated string.
    let s = unsafe { from_wide(p) };
    unsafe { CoTaskMemFree(p as *const _) };
    if hr < 0 {
        return Err(io::Error::other(format!("SHGetKnownFolderPath failed: {hr:#x}")));
    }
    Ok(s)
}

/// The runner's folders on this account, from the known folders (never `HOME`).
pub fn windows_dirs() -> io::Result<WindowsDirs> {
    WindowsDirs::new(
        &known_folder(&FOLDERID_Profile)?,
        &known_folder(&FOLDERID_LocalAppData)?,
    )
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The profile folder (`FOLDERID_Profile`); `%USERPROFILE%` only if the
/// known-folder call fails. Never `HOME`, which Windows does not set.
pub fn home_dir() -> PathBuf {
    known_folder(&FOLDERID_Profile)
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default())
}

// ---- users ----

fn token_user_sid(token: &OwnedHandle) -> io::Result<Sid> {
    let mut len = 0u32;
    // SAFETY: a size query with a null buffer.
    unsafe { GetTokenInformation(raw(token), TokenUser, null_mut(), 0, &mut len) };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    // u64 cells: TOKEN_USER holds pointers and needs their alignment.
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: the buffer is `len` bytes, as the size query asked.
    if unsafe { GetTokenInformation(raw(token), TokenUser, buf.as_mut_ptr().cast(), len, &mut len) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetTokenInformation(TokenUser) filled a TOKEN_USER at the start.
    let psid = unsafe { (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid };
    let mut s: *mut u16 = null_mut();
    // SAFETY: psid points into `buf`, alive here; `s` is LocalFree'd below.
    if unsafe { ConvertSidToStringSidW(psid, &mut s) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let text = unsafe { from_wide(s) };
    unsafe { LocalFree(s.cast()) };
    Sid::parse(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// The SID of the account this process runs as.
pub fn current_user_sid() -> io::Result<Sid> {
    let mut tok: HANDLE = null_mut();
    // SAFETY: the pseudo-handle of this process; `tok` is owned below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) } == 0 {
        return Err(io::Error::last_os_error());
    }
    token_user_sid(&owned(tok)?)
}

/// The SID of the account process `pid` runs as.
pub fn process_user_sid(pid: u32) -> io::Result<Sid> {
    // SAFETY: plain call; the handle is owned below.
    let proc = owned(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
    let mut tok: HANDLE = null_mut();
    if unsafe { OpenProcessToken(raw(&proc), TOKEN_QUERY, &mut tok) } == 0 {
        return Err(io::Error::last_os_error());
    }
    token_user_sid(&owned(tok)?)
}

// ---- security descriptors ----

/// A self-relative security descriptor parsed from SDDL, freed on drop.
pub struct SecurityDescriptor(*mut core::ffi::c_void);

// SAFETY: an immutable heap block owned by this value.
unsafe impl Send for SecurityDescriptor {}
unsafe impl Sync for SecurityDescriptor {}

impl SecurityDescriptor {
    pub fn from_sddl(sddl: &str) -> io::Result<Self> {
        let w = wide(OsStr::new(sddl));
        let mut sd = null_mut();
        // SAFETY: NUL-terminated input; `sd` is LocalFree'd on drop.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(w.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut())
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(SecurityDescriptor(sd))
    }

    /// SECURITY_ATTRIBUTES pointing at this descriptor (not inheritable).
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.0) };
    }
}

/// Create `dir` (and parents) and give it the protected user-and-SYSTEM DACL
/// (§6, the equivalent of 0700).
pub fn private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let sd = SecurityDescriptor::from_sddl(&dir_sddl(&current_user_sid()?))?;
    let w = wide(dir.as_os_str());
    // SAFETY: NUL-terminated path, a valid descriptor.
    if unsafe {
        SetFileSecurityW(
            w.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd.0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// ---- locks ----

/// Try for an exclusive lock on `f` without waiting; released when `f` closes.
pub fn try_lock(f: &std::fs::File) -> bool {
    // SAFETY: zeroed OVERLAPPED = offset 0; a synchronous handle.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    unsafe {
        LockFileEx(
            raw(f),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut ov,
        ) != 0
    }
}

// ---- named pipes, blocking (the holder) ----

/// Run one overlapped operation on `h` and wait for it, at most `timeout`
/// (then it is cancelled and the result is `TimedOut`, as a socket timeout).
fn overlapped(h: HANDLE, timeout: Option<Duration>, op: impl FnOnce(*mut OVERLAPPED) -> i32) -> io::Result<u32> {
    // SAFETY: a manual-reset, unnamed event, owned below.
    let event = owned(unsafe { CreateEventW(null(), 1, 0, null()) })?;
    // SAFETY: a zeroed OVERLAPPED is valid; it outlives the wait below.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = raw(&event);
    if op(&mut ov) == 0 {
        let e = unsafe { GetLastError() };
        if e != ERROR_IO_PENDING {
            return Err(io::Error::from_raw_os_error(e as i32));
        }
    }
    let mut timed_out = false;
    if let Some(t) = timeout {
        let ms = u32::try_from(t.as_millis()).unwrap_or(u32::MAX - 1).max(1);
        // SAFETY: a valid event handle.
        if unsafe { WaitForSingleObject(raw(&event), ms) } == WAIT_TIMEOUT {
            timed_out = true;
            // SAFETY: cancels only this operation; it still completes below.
            unsafe { CancelIoEx(h, &ov) };
        }
    }
    let mut n = 0u32;
    // SAFETY: waits for the operation that uses `ov` (cancelled or not).
    let ok = unsafe { GetOverlappedResult(h, &ov, &mut n, 1) } != 0;
    if timed_out && (!ok || n == 0) {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "pipe operation timed out"));
    }
    if !ok {
        return Err(io::Error::last_os_error());
    }
    Ok(n)
}

/// One connected pipe instance. Opened overlapped, so a reader thread and a
/// writer thread never serialise on the handle (they would with synchronous
/// I/O on a shared file object).
pub struct Stream {
    h: Arc<OwnedHandle>,
    /// Read and write timeouts in ms (0: none), shared by clones as a
    /// socket's are.
    timeouts: Arc<[AtomicU64; 2]>,
}

impl Stream {
    fn new(h: OwnedHandle) -> Stream {
        Stream {
            h: Arc::new(h),
            timeouts: Arc::new([AtomicU64::new(0), AtomicU64::new(0)]),
        }
    }

    /// Connect to the pipe `path` (a client: the runner's CLI, hooks) at
    /// identification level, and check its server runs as this user (§4.1,
    /// §4.2). Waits up to 2 s while every instance is busy.
    pub fn connect(path: impl AsRef<Path>) -> io::Result<Stream> {
        let w = wide(path.as_ref().as_os_str());
        let mut waited = false;
        let h = loop {
            // SAFETY: NUL-terminated name; the handle is owned below.
            let h = unsafe {
                CreateFileW(
                    w.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    null_mut(),
                )
            };
            match owned(h) {
                Ok(h) => break h,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && !waited => {
                    waited = true;
                    // SAFETY: NUL-terminated name.
                    unsafe { WaitNamedPipeW(w.as_ptr(), 2000) };
                }
                Err(e) => return Err(e),
            }
        };
        verify_server(&h, &current_user_sid()?)?;
        Ok(Stream::new(h))
    }

    /// A connected pipe handle this process inherited (the app's signer,
    /// `TMUXEDO_SIGNER_HANDLE`: the Windows form of an inherited descriptor).
    /// It is made non-inheritable at once, so no child of ours gets it, and
    /// must be a pipe. Opened overlapped by the app, the read and write
    /// timeouts apply; a synchronous handle still works, without them.
    ///
    /// # Safety
    /// `h` must be an open handle this process owns and nothing else uses.
    pub unsafe fn from_inherited(h: RawHandle) -> io::Result<Stream> {
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT};
        use windows_sys::Win32::Storage::FileSystem::{GetFileType, FILE_TYPE_PIPE};
        if h.is_null() || GetFileType(h as HANDLE) != FILE_TYPE_PIPE {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a pipe handle"));
        }
        if SetHandleInformation(h as HANDLE, HANDLE_FLAG_INHERIT, 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Stream::new(OwnedHandle::from_raw_handle(h)))
    }

    pub fn try_clone(&self) -> io::Result<Stream> {
        Ok(Stream {
            h: self.h.clone(),
            timeouts: self.timeouts.clone(),
        })
    }

    fn timeout(&self, i: usize) -> Option<Duration> {
        match self.timeouts[i].load(Ordering::Relaxed) {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }

    fn set_timeout(&self, i: usize, t: Option<Duration>) -> io::Result<()> {
        if t == Some(Duration::ZERO) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "zero timeout"));
        }
        let ms = t.map_or(0, |t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX).max(1));
        self.timeouts[i].store(ms, Ordering::Relaxed);
        Ok(())
    }

    /// Close the connection (as `UnixStream::shutdown`; `how` is ignored:
    /// a pipe closes both ways). Server side only; a client drops its stream.
    pub fn shutdown(&self, _how: std::net::Shutdown) -> io::Result<()> {
        // SAFETY: a pipe handle.
        if unsafe { DisconnectNamedPipe(raw(&*self.h)) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.set_timeout(0, t)
    }

    pub fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.set_timeout(1, t)
    }

    /// The connected client's pid (§4.3: replaces `SO_PEERCRED`).
    pub fn client_pid(&self) -> io::Result<u32> {
        pipe_client_pid(&*self.h)
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let h = raw(&*self.h);
        let len = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: `buf` outlives the wait inside `overlapped`.
        match overlapped(h, self.timeout(0), |ov| unsafe {
            ReadFile(h, buf.as_mut_ptr(), len, null_mut(), ov)
        }) {
            Ok(n) => Ok(n as usize),
            Err(e) if e.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => Ok(0),
            Err(e) => Err(e),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let h = raw(&*self.h);
        let len = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: `buf` outlives the wait inside `overlapped`.
        overlapped(h, self.timeout(1), |ov| unsafe {
            WriteFile(h, buf.as_ptr(), len, null_mut(), ov)
        })
        .map(|n| n as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Close a connection from the server side (a dead client).
pub fn shutdown(s: &Stream) {
    let _ = s.shutdown(std::net::Shutdown::Both);
}

/// A named pipe server: `\\.\pipe\…`, an explicit DACL, the first instance
/// created with `FILE_FLAG_FIRST_PIPE_INSTANCE` (fail rather than share a
/// name someone else created), remote clients rejected (§4.1). One instance
/// is always waiting, so a client rarely sees `ERROR_PIPE_BUSY`.
pub struct Listener {
    name: Vec<u16>,
    sd: SecurityDescriptor,
    pending: Mutex<Option<OwnedHandle>>,
}

impl Listener {
    pub fn bind(name: &str, sddl: &str) -> io::Result<Listener> {
        let l = Listener {
            name: wide(OsStr::new(name)),
            sd: SecurityDescriptor::from_sddl(sddl)?,
            pending: Mutex::new(None),
        };
        let first = l.instance(true).map_err(|e| {
            if e.kind() == io::ErrorKind::PermissionDenied {
                io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("another process already serves {name}"),
                )
            } else {
                e
            }
        })?;
        *l.pending.lock().unwrap() = Some(first);
        Ok(l)
    }

    fn instance(&self, first: bool) -> io::Result<OwnedHandle> {
        let sa = self.sd.attributes();
        let mut open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        // SAFETY: NUL-terminated name, a descriptor alive for the call.
        owned(unsafe {
            CreateNamedPipeW(
                self.name.as_ptr(),
                open,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUFFER,
                PIPE_BUFFER,
                0,
                &sa,
            )
        })
    }

    /// Wait for the next client.
    pub fn accept(&self) -> io::Result<Stream> {
        let h = match self.pending.lock().unwrap().take() {
            Some(h) => h,
            None => self.instance(false)?,
        };
        let hr = raw(&h);
        // SAFETY: a fresh server instance.
        match overlapped(hr, None, |ov| unsafe { ConnectNamedPipe(hr, ov) }) {
            Ok(_) => {}
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) => {}
            Err(e) => return Err(e),
        }
        if let Ok(next) = self.instance(false) {
            *self.pending.lock().unwrap() = Some(next);
        }
        Ok(Stream::new(h))
    }

    pub fn incoming(&self) -> impl Iterator<Item = io::Result<Stream>> + '_ {
        std::iter::repeat_with(move || self.accept())
    }
}

/// Nothing to hold: the first-instance rule is the lock on Windows.
pub type BindGuard = ();

/// Serve the holder pipe, DACL = this user only (§4.1).
pub fn bind_holder(socket: &Path) -> io::Result<(Listener, BindGuard)> {
    let name = socket
        .to_str()
        .filter(|s| super::pipe::is_pipe_name(s))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a pipe name: {}", socket.display()),
            )
        })?;
    let me = current_user_sid()?;
    let sddl = pipe_sddl(&[&me]).expect("one SID");
    Ok((Listener::bind(name, &sddl)?, ()))
}

/// True while some process serves the holder pipe.
pub fn holder_alive(socket: &Path) -> bool {
    let w = wide(socket.as_os_str());
    // SAFETY: NUL-terminated name.
    if unsafe { WaitNamedPipeW(w.as_ptr(), 1) } != 0 {
        return true;
    }
    // Every instance busy still means served; no such pipe means nobody.
    let e = unsafe { GetLastError() };
    e == ERROR_SEM_TIMEOUT || e == ERROR_PIPE_BUSY
}

/// The pid of a pipe's client (server side).
pub fn pipe_client_pid(h: &impl AsRawHandle) -> io::Result<u32> {
    let mut pid = 0u32;
    // SAFETY: a pipe handle and an out-pointer.
    if unsafe { GetNamedPipeClientProcessId(raw(h), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

/// The pid of a pipe's server (client side).
pub fn pipe_server_pid(h: &impl AsRawHandle) -> io::Result<u32> {
    let mut pid = 0u32;
    // SAFETY: a pipe handle and an out-pointer.
    if unsafe { GetNamedPipeServerProcessId(raw(h), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

/// A client's check of the server (§4.1): the process serving the pipe must
/// run as `expected`, so a pipe planted under our name by another account is
/// refused.
pub fn verify_server(h: &impl AsRawHandle, expected: &Sid) -> io::Result<()> {
    let pid = pipe_server_pid(h)?;
    let got = process_user_sid(pid)?;
    if &got != expected {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("pipe server pid {pid} runs as {got}, expected {expected}"),
        ));
    }
    Ok(())
}

// ---- named pipes, async (the runner) ----

pub type AsyncStream = tokio::net::windows::named_pipe::NamedPipeClient;

/// Connect to the holder pipe at identification level (a planted server
/// cannot impersonate us, §4.2) and check it runs as this user.
pub async fn connect_async(socket: &Path) -> io::Result<AsyncStream> {
    connect_pipe(socket.as_os_str(), &current_user_sid()?).await
}

/// Connect to `name`, retrying while every instance is busy (up to ~5 s),
/// and check the server runs as `expected`.
pub async fn connect_pipe(name: &OsStr, expected: &Sid) -> io::Result<AsyncStream> {
    let mut tries = 0;
    let client = loop {
        match tokio::net::windows::named_pipe::ClientOptions::new()
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(name)
        {
            Ok(c) => break c,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && tries < 100 => tries += 1,
            Err(e) => return Err(e),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    verify_server(&client, expected)?;
    Ok(client)
}

/// An async server instance (the runner's local API, W3) with the given
/// DACL; `first` sets `FILE_FLAG_FIRST_PIPE_INSTANCE`.
pub fn async_server(
    name: &str,
    sddl: &str,
    first: bool,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    let sd = SecurityDescriptor::from_sddl(sddl)?;
    let mut sa = sd.attributes();
    let mut opts = tokio::net::windows::named_pipe::ServerOptions::new();
    opts.first_pipe_instance(first).reject_remote_clients(true);
    // SAFETY: `sa` and the descriptor it points at outlive the call.
    unsafe { opts.create_with_security_attributes_raw(name, (&mut sa as *mut SECURITY_ATTRIBUTES).cast()) }
}

/// Split a connection into owned read and write halves.
pub fn split_async(
    s: AsyncStream,
) -> (
    impl tokio::io::AsyncRead + Unpin + Send + 'static,
    impl tokio::io::AsyncWrite + Unpin + Send + 'static,
) {
    tokio::io::split(s)
}

// ---- processes (§3) ----
// Panes and pipe children (ConPTY, job objects) are in `conpty.rs`.

const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Detach `cmd` from us, as `setsid` does on Unix: no console of ours (so
/// closing the runner's console does not end it) and its own Ctrl+C group.
/// The runner uses it to start the holder by hand; the logon task of §5
/// replaces that.
pub fn new_session(cmd: &mut Command) -> io::Result<()> {
    std::os::windows::process::CommandExt::creation_flags(cmd, DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    Ok(())
}

/// Open `path` for appending. Its folder's DACL ([`private_dir`]) is
/// inherited, which is what 0600 is on Unix.
pub fn open_private_append(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new().create(true).append(true).open(path)
}
