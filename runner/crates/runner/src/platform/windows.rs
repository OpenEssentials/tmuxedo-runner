//! Windows: what exists in slice W0, and stubs for the rest. Every stub
//! either returns [`unsupported`] or is a documented no-op; the list is in
//! docs/design/windows.md, "Progress".

use super::unsupported;
use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

/// The runner's folders from the known folders (§6); None if they cannot
/// be read, and the callers fall back to the profile folder.
pub fn known_dirs() -> Option<super::paths::WindowsDirs> {
    tmuxedo_holder::platform::windows_dirs().ok()
}

/// `\\.\pipe\tmuxedo-<user SID>-runner` (§4.1).
pub fn default_runner_endpoint() -> Option<std::path::PathBuf> {
    use super::pipe::{pipe_name, Endpoint};
    let sid = tmuxedo_holder::platform::current_user_sid().ok()?;
    Some(std::path::PathBuf::from(pipe_name(&sid, Endpoint::Runner)))
}

/// Filesystem extension traits with the Unix method names.
pub mod fs {
    use std::fs::{DirBuilder, File, Metadata, OpenOptions, Permissions};
    use std::io;
    use std::path::Path;
    use std::time::UNIX_EPOCH;

    /// `FILE_FLAG_OPEN_REPARSE_POINT`: open a link itself, never its target.
    pub const O_NOFOLLOW: i32 = 0x0020_0000;
    /// Opens never block on Windows files.
    pub const O_NONBLOCK: i32 = 0;
    /// `ERROR_DISK_QUOTA_EXCEEDED`.
    pub const EDQUOT: i32 = 1295;

    /// `mode` is a no-op: a file gets its folder's inherited DACL (the
    /// runner's folders are user-and-SYSTEM only, §6). `custom_flags` sets
    /// `dwFlagsAndAttributes` ([`O_NOFOLLOW`]).
    pub trait OpenOptionsExt {
        fn mode(&mut self, mode: u32) -> &mut Self;
        fn custom_flags(&mut self, flags: i32) -> &mut Self;
    }

    impl OpenOptionsExt for OpenOptions {
        fn mode(&mut self, _mode: u32) -> &mut Self {
            self
        }
        fn custom_flags(&mut self, flags: i32) -> &mut Self {
            std::os::windows::fs::OpenOptionsExt::custom_flags(self, flags as u32)
        }
    }

    /// `mode` is a no-op, as for files.
    pub trait DirBuilderExt {
        fn mode(&mut self, mode: u32) -> &mut Self;
    }

    impl DirBuilderExt for DirBuilder {
        fn mode(&mut self, _mode: u32) -> &mut Self {
            self
        }
    }

    /// Read-only maps to 0o444, anything else to 0o666.
    pub trait PermissionsExt {
        fn mode(&self) -> u32;
    }

    impl PermissionsExt for Permissions {
        fn mode(&self) -> u32 {
            if self.readonly() {
                0o444
            } else {
                0o666
            }
        }
    }

    fn split(t: std::io::Result<std::time::SystemTime>) -> (i64, i64) {
        match t.ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()) {
            Some(d) => (d.as_secs() as i64, i64::from(d.subsec_nanos())),
            None => (0, 0),
        }
    }

    /// The `stat` fields the runner reads. `dev` and `ino` are 0 until W4
    /// (stable Rust has no volume serial or file index on `Metadata`; the
    /// Windows jail reads them from the handle). `ctime` is the
    /// modification time (Windows' change time needs the handle too).
    pub trait MetadataExt {
        fn mode(&self) -> u32;
        fn mtime(&self) -> i64;
        fn mtime_nsec(&self) -> i64;
        fn ctime(&self) -> i64;
        fn ctime_nsec(&self) -> i64;
        fn dev(&self) -> u64;
        fn ino(&self) -> u64;
        fn nlink(&self) -> u64;
    }

    impl MetadataExt for Metadata {
        fn mode(&self) -> u32 {
            let ft = self.file_type();
            let kind = if ft.is_symlink() {
                0o120000
            } else if ft.is_dir() {
                0o040000
            } else {
                0o100000
            };
            let perm = match (ft.is_dir(), self.permissions().readonly()) {
                (true, _) => 0o755,
                (false, true) => 0o444,
                (false, false) => 0o644,
            };
            kind | perm
        }
        fn mtime(&self) -> i64 {
            split(self.modified()).0
        }
        fn mtime_nsec(&self) -> i64 {
            split(self.modified()).1
        }
        fn ctime(&self) -> i64 {
            self.mtime()
        }
        fn ctime_nsec(&self) -> i64 {
            self.mtime_nsec()
        }
        fn dev(&self) -> u64 {
            0
        }
        fn ino(&self) -> u64 {
            0
        }
        fn nlink(&self) -> u64 {
            1
        }
    }

    /// Positional I/O. Unlike `pread`, Windows moves the file cursor.
    pub trait FileExt {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize>;
        fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()>;
    }

    impl FileExt for File {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            std::os::windows::fs::FileExt::seek_read(self, buf, offset)
        }
        fn write_all_at(&self, mut buf: &[u8], mut offset: u64) -> io::Result<()> {
            while !buf.is_empty() {
                match std::os::windows::fs::FileExt::seek_write(self, buf, offset) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(n) => {
                        buf = &buf[n..];
                        offset += n as u64;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }

    /// The OS string's bytes (WTF-8 on Windows).
    pub trait OsStrExt {
        fn as_bytes(&self) -> &[u8];
    }

    impl OsStrExt for std::ffi::OsStr {
        fn as_bytes(&self) -> &[u8] {
            self.as_encoded_bytes()
        }
    }

    /// A symbolic link to a file or, when the target is a folder, to a
    /// folder (Windows has two kinds). Making one needs developer mode or
    /// the "Create symbolic links" privilege: without either the system
    /// refuses it and so does this (std asks for the unprivileged form first).
    pub fn symlink(original: impl AsRef<Path>, link: impl AsRef<Path>) -> io::Result<()> {
        let (original, link) = (original.as_ref(), link.as_ref());
        let base = link.parent().unwrap_or(Path::new("."));
        if base.join(original).is_dir() {
            std::os::windows::fs::symlink_dir(original, link)
        } else {
            std::os::windows::fs::symlink_file(original, link)
        }
    }

    /// As [`symlink`], from a target's stored bytes (a checkpoint's).
    pub fn symlink_bytes(target: &[u8], link: &Path) -> io::Result<()> {
        symlink(crate::platform::link::windows_target(target)?, link)
    }
}

const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// `process_group` and `exec` with the Unix names.
pub trait CommandExt {
    /// Its own console process group (Ctrl+C to the runner does not reach it).
    fn process_group(&mut self, pgroup: i32) -> &mut Self;
    /// There is no `exec` on Windows; the supervisor restarts the runner (§5).
    fn exec(&mut self) -> io::Error;
}

impl CommandExt for std::process::Command {
    fn process_group(&mut self, _pgroup: i32) -> &mut Self {
        std::os::windows::process::CommandExt::creation_flags(self, CREATE_NEW_PROCESS_GROUP)
    }
    fn exec(&mut self) -> io::Error {
        unsupported("replacing the running process (exec)")
    }
}

/// A blocking client connection to a local endpoint: a named pipe, checked
/// to be served by this user (§4.1).
pub type LocalStream = tmuxedo_holder::platform::Stream;

pub fn connect_local(path: impl AsRef<Path>) -> io::Result<LocalStream> {
    LocalStream::connect(path)
}

/// Windows has no mode bits; a file takes its folder's DACL (§6). The one
/// mode that means something is a private folder (0700, no group or other
/// bits): the folder gets the protected user-and-SYSTEM DACL, as
/// [`private_dir`] gives it. Anything else is a no-op.
pub fn set_mode(path: impl AsRef<Path>, mode: u32) -> io::Result<()> {
    let path = path.as_ref();
    if mode & 0o077 == 0 && mode & 0o700 != 0 && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        return private_dir(path);
    }
    Ok(())
}

/// One of the runner's own folders (state, config): created if missing and
/// given the protected user-and-SYSTEM DACL (§6, the 0700 equivalent).
/// Files and folders made in it later inherit that DACL.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    tmuxedo_holder::platform::private_dir(dir)
}

/// No-op, as [`set_mode`].
pub fn set_file_mode(_f: &File, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Any regular file: whether Windows runs it depends on its name, not its
/// metadata, so callers that have the path use [`executable_file`].
pub fn is_executable(m: &Metadata) -> bool {
    m.is_file()
}

fn pathext() -> Vec<String> {
    super::exe::pathext_list(std::env::var("PATHEXT").ok().as_deref())
}

/// A regular file Windows would run by its name: its extension is in
/// `PATHEXT` (§9.3).
pub fn executable_file(p: &Path) -> bool {
    let named = p
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| super::exe::has_pathext(n, &pathext()));
    named && std::fs::metadata(p).is_ok_and(|m| m.is_file())
}

/// The file names a bare program name is looked up by on PATH: the name
/// with each `PATHEXT` extension, unless it already has one.
pub fn program_file_names(name: &str) -> Vec<String> {
    super::exe::candidates(name, &pathext())
}

/// Who the runner's pipe is shared with: a group's (or a user's) SID
/// (windows.md §4.1; W1's SDDL names it beside the user's own).
pub type Group = tmuxedo_holder::platform::pipe::Sid;

/// `TMUXEDO_RUNNER_SOCKET_GROUP`'s value: a SID (`S-1-5-21-…`), checked so
/// nothing can be injected into the SDDL.
pub fn parse_group(s: &str) -> Option<Group> {
    Group::parse(s.trim()).ok()
}

/// A pipe has no file to give a group; the runner's pipe is shared through
/// its SDDL ([`AsyncListener::bind`]). Other sockets are not shared on Windows.
pub fn chown_group(_path: &Path, _group: &Group) -> io::Result<()> {
    Err(unsupported("sharing a socket with a group"))
}

/// `SIGKILL` and `SIGTERM` end a process (`TerminateProcess`); `0` asks
/// whether it exists. A negative pid is "the group" a Unix caller means:
/// the process and everything below it (`tree::descendants`). Other signals
/// have no meaning here: false. Panes are signalled through the holder's
/// `Kill`, which ends their job objects.
pub fn signal(pid: i32, sig: i32) -> bool {
    if !matches!(sig, 0 | super::sig::SIGKILL | super::sig::SIGTERM) {
        return false;
    }
    if pid < 0 {
        let Some(root) = pid.checked_neg().and_then(|p| u32::try_from(p).ok()) else {
            return false;
        };
        let pids = super::tree::descendants(root, &process_list());
        if sig == 0 {
            return !pids.is_empty();
        }
        // Parents first, so a parent cannot start a replacement for a child
        // already ended. True if any of them was ended.
        let mut any = false;
        for p in pids {
            any |= terminate(p);
        }
        return any;
    }
    let Ok(pid) = u32::try_from(pid) else { return false };
    if sig == 0 {
        return open_process(
            pid,
            windows_sys::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION,
        )
        .is_some();
    }
    terminate(pid)
}

struct Handle(windows_sys::Win32::Foundation::HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle this module opened and still owns.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

fn open_process(pid: u32, access: u32) -> Option<Handle> {
    // SAFETY: plain call; a null handle is checked.
    let h = unsafe { windows_sys::Win32::System::Threading::OpenProcess(access, 0, pid) };
    (!h.is_null()).then_some(Handle(h))
}

fn terminate(pid: u32) -> bool {
    use windows_sys::Win32::System::Threading::{TerminateProcess, PROCESS_TERMINATE};
    let Some(h) = open_process(pid, PROCESS_TERMINATE) else {
        return false;
    };
    // SAFETY: a valid process handle.
    unsafe { TerminateProcess(h.0, 1) != 0 }
}

/// When `pid` was created (100 ns units), if it can be read.
fn created(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetProcessTimes, PROCESS_QUERY_LIMITED_INFORMATION};
    let h = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut c, mut e, mut k, mut u) = (zero, zero, zero, zero);
    // SAFETY: a valid process handle and four out-pointers.
    let ok = unsafe { GetProcessTimes(h.0, &mut c, &mut e, &mut k, &mut u) } != 0;
    ok.then(|| (u64::from(c.dwHighDateTime) << 32) | u64::from(c.dwLowDateTime))
}

/// Every process: pid, parent pid (Toolhelp) and creation time.
fn process_list() -> Vec<super::tree::ProcEntry> {
    process_rows()
        .into_iter()
        .map(|r| super::tree::ProcEntry {
            pid: r.pid,
            ppid: r.ppid,
            created: r.created,
        })
        .collect()
}

/// Every process with its executable's name (the hook ancestry check, §4.3).
pub fn process_rows() -> Vec<crate::ancestry::ProcRow> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    // SAFETY: plain call; an invalid handle is checked.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return Vec::new();
    }
    let snap = Handle(snap);
    // SAFETY: plain data; dwSize set as the API requires.
    let mut e: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut out = Vec::new();
    // SAFETY: a valid snapshot handle and a sized entry.
    let mut more = unsafe { Process32FirstW(snap.0, &mut e) } != 0;
    while more {
        let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
        out.push(crate::ancestry::ProcRow {
            pid: e.th32ProcessID,
            ppid: e.th32ParentProcessID,
            created: created(e.th32ProcessID),
            name: String::from_utf16_lossy(&e.szExeFile[..n]),
            argv: Vec::new(),
            image: None,
        });
        // SAFETY: as above.
        more = unsafe { Process32NextW(snap.0, &mut e) } != 0;
    }
    out
}

/// A process's command line (§9.4) and executable path, read only while
/// `pid` is still the process created at `created` (pids are reused).
pub fn process_detail(pid: u32, created_at: Option<u64>) -> Option<(Vec<String>, Option<String>)> {
    if created_at.is_none() || created(pid) != created_at {
        return None;
    }
    let argv = tmuxedo_detect::platform::windows::command_line(pid).unwrap_or_default();
    let image = tmuxedo_detect::platform::windows::image(pid);
    // Still the same process after the reads.
    (created(pid) == created_at).then_some((argv, image))
}

/// No numeric user ids on Windows. Only read on macOS code paths.
pub fn uid() -> u32 {
    0
}

/// No sessions; pane membership comes from the pane's job object (W2).
pub fn session_of(_pid: i32) -> Option<i32> {
    None
}

pub fn hostname() -> Option<String> {
    std::env::var("COMPUTERNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// No passwd; the shell choice on Windows is W3 (design §9.2).
pub fn passwd_shell() -> Option<String> {
    None
}

pub fn page_size() -> Option<u64> {
    Some(4096)
}

/// Local time of a Unix time (s).
pub fn local_tm(at_s: u64) -> Option<libc::tm> {
    let t: libc::time_t = at_s as _;
    // SAFETY: `tm` is plain data that localtime_s fills; both pointers are valid for the call.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::localtime_s(&mut tm, &t) };
    (rc == 0).then_some(tm)
}

/// (free bytes for this user, total bytes) of the volume holding `p`.
pub fn disk_space(p: &Path) -> Option<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;
    let w: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let (mut free, mut total) = (0u64, 0u64);
    // SAFETY: NUL-terminated path and valid out-pointers.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            w.as_ptr(),
            &mut free,
            &mut total,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some((free, total))
}

/// Detached from our console and Ctrl+C group (the holder started by hand;
/// the logon task of §5 replaces that, W3).
pub fn new_session(cmd: &mut std::process::Command) -> io::Result<()> {
    tmuxedo_holder::platform::new_session(cmd)
}

/// A signal stream. Ctrl+C maps to `interrupt`; `terminate` is the console
/// closing or the system shutting down (a process with a console gets
/// those; one started without a console, as the logon task's children are,
/// never does); `window_change` is the console's visible size changing,
/// polled (a console reports resizes only as input records, which raw
/// reading of stdin would have to share).
pub struct Signal(SignalKind);

enum SignalKind {
    CtrlC(tokio::signal::windows::CtrlC),
    Stop(
        tokio::signal::windows::CtrlClose,
        Option<tokio::signal::windows::CtrlShutdown>,
    ),
    Resize(Option<(u16, u16)>, tokio::time::Interval),
}

impl Signal {
    pub fn terminate() -> io::Result<Signal> {
        let close = tokio::signal::windows::ctrl_close()?;
        Ok(Signal(SignalKind::Stop(
            close,
            tokio::signal::windows::ctrl_shutdown().ok(),
        )))
    }
    pub fn interrupt() -> io::Result<Signal> {
        tokio::signal::windows::ctrl_c().map(|c| Signal(SignalKind::CtrlC(c)))
    }
    pub fn window_change() -> io::Result<Signal> {
        let mut every = tokio::time::interval(std::time::Duration::from_millis(250));
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Ok(Signal(SignalKind::Resize(term_size(), every)))
    }
    pub async fn recv(&mut self) -> Option<()> {
        match &mut self.0 {
            SignalKind::CtrlC(c) => c.recv().await,
            SignalKind::Stop(close, Some(shutdown)) => tokio::select! {
                r = close.recv() => r,
                r = shutdown.recv() => r,
            },
            SignalKind::Stop(close, None) => close.recv().await,
            SignalKind::Resize(last, every) => loop {
                every.tick().await;
                let now = term_size();
                if now.is_some() && now != *last {
                    *last = now;
                    return Some(());
                }
            },
        }
    }
}

fn std_handle(which: u32) -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    // SAFETY: plain call; the handle is checked.
    let h = unsafe { windows_sys::Win32::System::Console::GetStdHandle(which) };
    (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(h)
}

fn console_mode(h: windows_sys::Win32::Foundation::HANDLE) -> Option<u32> {
    let mut m = 0u32;
    // SAFETY: a console handle (or not: the call fails) and an out-pointer.
    (unsafe { windows_sys::Win32::System::Console::GetConsoleMode(h, &mut m) } != 0).then_some(m)
}

fn set_console_mode(h: windows_sys::Win32::Foundation::HANDLE, m: u32) -> bool {
    // SAFETY: a console handle and a mode.
    unsafe { windows_sys::Win32::System::Console::SetConsoleMode(h, m) != 0 }
}

/// Raw console input with VT sequences, and VT output, while held; the
/// modes read at `enable` are put back on drop. Nothing changes when
/// stdin is not a console (a pipe).
pub struct RawMode {
    input: Option<(windows_sys::Win32::Foundation::HANDLE, u32)>,
    output: Option<(windows_sys::Win32::Foundation::HANDLE, u32)>,
}

impl RawMode {
    pub fn enable() -> RawMode {
        use super::console::{raw_input_mode, vt_output_mode};
        use windows_sys::Win32::System::Console::{STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
        let input = std_handle(STD_INPUT_HANDLE).and_then(|h| {
            let orig = console_mode(h)?;
            set_console_mode(h, raw_input_mode(orig)).then_some((h, orig))
        });
        let output = input.and_then(|_| {
            let h = std_handle(STD_OUTPUT_HANDLE)?;
            let orig = console_mode(h)?;
            set_console_mode(h, vt_output_mode(orig)).then_some((h, orig))
        });
        RawMode { input, output }
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        for (h, orig) in [self.input, self.output].into_iter().flatten() {
            set_console_mode(h, orig);
        }
    }
}

/// (cols, rows) of the console window on stdout.
pub fn term_size() -> Option<(u16, u16)> {
    use windows_sys::Win32::System::Console::{GetConsoleScreenBufferInfo, STD_OUTPUT_HANDLE};
    let h = std_handle(STD_OUTPUT_HANDLE)?;
    // SAFETY: plain data the call fills.
    let mut info = unsafe { std::mem::zeroed() };
    // SAFETY: a handle and an out-pointer of the right type.
    if unsafe { GetConsoleScreenBufferInfo(h, &mut info) } == 0 {
        return None;
    }
    let w = info.srWindow;
    super::console::window_size(w.Left, w.Top, w.Right, w.Bottom)
}

/// The owner SID of a pipe object (the user whose process created it).
fn pipe_owner_sid(h: &impl std::os::windows::io::AsRawHandle) -> io::Result<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};
    let mut owner: PSID = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: a pipe handle opened with GENERIC_READ (READ_CONTROL); `sd` is freed below.
    let r = unsafe {
        GetSecurityInfo(
            h.as_raw_handle() as _,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(r as i32));
    }
    let mut s: *mut u16 = std::ptr::null_mut();
    // SAFETY: `owner` points into `sd`, alive until it is freed; `s` is freed after reading.
    unsafe {
        let ok = ConvertSidToStringSidW(owner, &mut s);
        let out = if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            let mut n = 0;
            while *s.add(n) != 0 {
                n += 1;
            }
            let v = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
            LocalFree(s.cast());
            Ok(v)
        };
        LocalFree(sd);
        out
    }
}

/// A blocking client connection to a pipe served by another account: the
/// owner's signer, reached by the runner in separate-user mode
/// (windows.md §8.1). Identification level, and the server's process must
/// run as `owner_sid` (§4.1), checked before anything is sent. The account
/// may not open the owner's process (access denied): then the pipe object's
/// owner, its creator's user, must be `owner_sid` (windows.md §20.4).
pub fn connect_served_by(path: &Path, owner_sid: &str) -> io::Result<LocalStream> {
    use std::os::windows::io::{FromRawHandle, IntoRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    };
    let owner = super::pipe::Sid::parse(owner_sid).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let name = pipe_str(path)?;
    let w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut tries = 0;
    let h = loop {
        // SAFETY: NUL-terminated name; the handle is owned below.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if !h.is_null() && h != INVALID_HANDLE_VALUE {
            // SAFETY: a fresh handle nobody else owns.
            break unsafe { OwnedHandle::from_raw_handle(h as _) };
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) || tries >= 20 {
            return Err(e);
        }
        tries += 1;
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    match tmuxedo_holder::platform::verify_server(&h, &owner) {
        Ok(()) => {}
        // ERROR_ACCESS_DENIED opening the server's process or its token.
        Err(e) if e.raw_os_error() == Some(5) => {
            if pipe_owner_sid(&h)? != owner.as_str() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("the pipe {name} is not the owner's"),
                ));
            }
        }
        Err(e) => return Err(e),
    }
    // SAFETY: a pipe handle we own and hand over.
    unsafe { LocalStream::from_inherited(h.into_raw_handle()) }
}

/// A blocking local listener: a named pipe for this user only.
pub struct LocalListener(tmuxedo_holder::platform::Listener);

impl LocalListener {
    pub fn incoming(&self) -> impl Iterator<Item = io::Result<LocalStream>> + '_ {
        self.0.incoming()
    }
}

fn pipe_str(path: &Path) -> io::Result<&str> {
    path.to_str().filter(|s| super::pipe::is_pipe_name(s)).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("not a pipe name: {}", path.display()),
        )
    })
}

fn own_sddl() -> io::Result<String> {
    let me = tmuxedo_holder::platform::current_user_sid()?;
    Ok(super::pipe::pipe_sddl(&[&me]).unwrap_or_default())
}

pub fn bind_local(path: impl AsRef<Path>) -> io::Result<LocalListener> {
    let name = pipe_str(path.as_ref())?;
    tmuxedo_holder::platform::Listener::bind(name, &own_sddl()?).map(LocalListener)
}

/// The pipe beside the runner pipe for `ep` (§4.1); the runner pipe itself
/// if it is not a runner pipe name (then binding it fails as in use).
pub fn sibling_endpoint(runner_socket: &Path, _file_name: &str, ep: super::pipe::Endpoint) -> std::path::PathBuf {
    let s = runner_socket.to_string_lossy();
    std::path::PathBuf::from(super::pipe::sibling_pipe(&s, ep).unwrap_or_else(|| s.into_owned()))
}

/// The pid of the pipe's client (`GetNamedPipeClientProcessId`, §4.3).
pub fn peer_pid(s: &LocalStream) -> Option<i32> {
    s.client_pid()
        .ok()
        .and_then(|p| i32::try_from(p).ok())
        .filter(|&p| p > 0)
}

/// An inherited signer handle is W5 (the Windows app's TPM-bound key).
///
/// # Safety
/// Nothing is taken over; kept `unsafe` to match the Unix signature.
pub unsafe fn inherited_stream(handle: i32, what: &str) -> Result<LocalStream, String> {
    // Inheritable handle values fit in 32 bits (they are shared with 32-bit
    // processes); sign-extended as the system does.
    let h = handle as isize as std::os::windows::io::RawHandle;
    LocalStream::from_inherited(h).map_err(|e| format!("{what} {handle}: {e}"))
}

/// Stands in for a Unix descriptor in signatures shared with Unix code
/// (the Wayland portal, which never runs on Windows).
pub type OwnedFd = std::os::windows::io::OwnedHandle;

/// Descriptor passing to a child is Unix-only; nothing calls it on Windows.
pub fn pass_fd_as_3(_cmd: &mut std::process::Command, _fd: &OwnedFd) {}

/// The runner's local API listener: a named pipe, first instance (another
/// runner already serving fails it), remote clients refused, DACL = this
/// user (§4.1).
pub struct AsyncListener {
    name: String,
    sddl: String,
    next: tokio::net::windows::named_pipe::NamedPipeServer,
}

pub type AsyncLocalRead = tokio::io::ReadHalf<tokio::net::windows::named_pipe::NamedPipeServer>;
pub type AsyncLocalWrite = tokio::io::WriteHalf<tokio::net::windows::named_pipe::NamedPipeServer>;

impl AsyncListener {
    /// `group`: a SID the pipe is shared with besides the user (the
    /// owner's, when the runner runs as a separate user).
    pub async fn bind(path: &Path, group: Option<Group>) -> io::Result<AsyncListener> {
        let name = pipe_str(path)?.to_string();
        let sddl = match &group {
            Some(g) => {
                let me = tmuxedo_holder::platform::current_user_sid()?;
                super::pipe::pipe_sddl(&[&me, g]).unwrap_or_default()
            }
            None => own_sddl()?,
        };
        let next = tmuxedo_holder::platform::async_server(&name, &sddl, true).map_err(|e| {
            if e.kind() == io::ErrorKind::PermissionDenied {
                io::Error::new(io::ErrorKind::AddrInUse, "another runner is serving this pipe")
            } else {
                e
            }
        })?;
        Ok(AsyncListener { name, sddl, next })
    }

    /// The next caller: its halves and its pid.
    pub async fn accept(&mut self) -> io::Result<(AsyncLocalRead, AsyncLocalWrite, Option<i32>)> {
        self.next.connect().await?;
        let fresh = tmuxedo_holder::platform::async_server(&self.name, &self.sddl, false)?;
        let s = std::mem::replace(&mut self.next, fresh);
        let peer = tmuxedo_holder::platform::pipe_client_pid(&s)
            .ok()
            .and_then(|p| i32::try_from(p).ok());
        let (rd, wr) = tokio::io::split(s);
        Ok((rd, wr, peer))
    }
}
