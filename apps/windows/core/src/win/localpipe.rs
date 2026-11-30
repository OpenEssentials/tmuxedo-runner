//! The runner's local API pipe, client side (windows.md §4.1, §4.2): opened at
//! identification level (a planted server cannot impersonate the app), then
//! the server's process must belong to this user (`GetNamedPipeServerProcessId`),
//! so a same-named pipe from someone else is never trusted. Overlapped I/O, so
//! a runner that never answers costs a timeout, not a hung thread.

use crate::localapi::{runner_pipe_name, Transport};
use crate::win::{current_user_sid, process_user_sid, wide};
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY, GENERIC_READ,
    GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows_sys::Win32::System::Threading::CreateEventW;
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED};

/// The longest answer read (a `pane.read` is capped far below this).
const MAX_ANSWER: usize = 8 * 1024 * 1024;

pub struct RunnerPipe {
    name: String,
    user_sid: String,
}

impl RunnerPipe {
    pub fn for_current_user() -> io::Result<Self> {
        Self::for_user(&current_user_sid()?)
    }

    /// The runner of `user_sid` (separate-user mode: the account's runner,
    /// whose pipe admits the owner too), served by that user only.
    pub fn for_user(user_sid: &str) -> io::Result<Self> {
        let name = runner_pipe_name(user_sid).ok_or_else(|| io::Error::other("unexpected user SID"))?;
        Ok(Self {
            name,
            user_sid: user_sid.into(),
        })
    }

    /// Any pipe, trusted only when served by `server_sid` (the helper's: LocalSystem).
    pub fn served_by(name: &str, server_sid: &str) -> Self {
        Self {
            name: name.into(),
            user_sid: server_sid.into(),
        }
    }

    fn open(&self) -> io::Result<OwnedHandle> {
        let w = wide(&self.name);
        for _ in 0..2 {
            // SAFETY: NUL-terminated name; identification-level QoS (§4.2).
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
            if h != INVALID_HANDLE_VALUE {
                // SAFETY: a fresh handle we own.
                return Ok(unsafe { OwnedHandle::from_raw_handle(h) });
            }
            // SAFETY: reads the thread's last error.
            match unsafe { GetLastError() } {
                ERROR_FILE_NOT_FOUND => return Err(io::Error::new(io::ErrorKind::NotFound, "no such pipe")),
                // SAFETY: NUL-terminated name.
                ERROR_PIPE_BUSY => unsafe {
                    WaitNamedPipeW(w.as_ptr(), 1000);
                },
                e => return Err(io::Error::from_raw_os_error(e as i32)),
            }
        }
        Err(io::Error::new(io::ErrorKind::TimedOut, "the runner pipe stayed busy"))
    }

    /// The server must be a process of this user (a squatted name fails here).
    fn check_server(&self, h: &OwnedHandle) -> io::Result<()> {
        let mut pid = 0u32;
        // SAFETY: our own pipe handle.
        if unsafe { GetNamedPipeServerProcessId(h.as_raw_handle(), &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // The owner cannot open the separate user's processes (or the
        // service's token); then the pipe object's owner, which is its
        // creator's user, answers the same question.
        let trusted = match process_user_sid(pid) {
            Ok(sid) => sid == self.user_sid,
            Err(_) => crate::helper::pipe_owner_is(&self.user_sid, &pipe_owner_sid(h)?),
        };
        if !trusted {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the pipe is served by another user",
            ));
        }
        Ok(())
    }
}

/// The owner SID of a pipe object (its creator's user).
fn pipe_owner_sid(h: &OwnedHandle) -> io::Result<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT};
    use windows_sys::Win32::Security::{OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID};
    let mut owner: PSID = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: our own pipe handle (opened with READ_CONTROL through GENERIC_READ); `sd` is freed below.
    let r = unsafe {
        GetSecurityInfo(
            h.as_raw_handle(),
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
    // SAFETY: `owner` points into `sd`, alive until LocalFree below.
    unsafe {
        let ok = ConvertSidToStringSidW(owner, &mut s);
        let out = if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            let v = crate::win::from_wide_ptr(s);
            LocalFree(s.cast());
            Ok(v)
        };
        LocalFree(sd);
        out
    }
}

struct Event(OwnedHandle);

impl Event {
    fn new() -> io::Result<Self> {
        // SAFETY: an unnamed manual-reset event.
        let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh handle we own.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(h) }))
    }
}

/// One overlapped read or write, waited for until `deadline`; a timeout cancels it.
fn overlapped(h: HANDLE, ev: &Event, deadline: Instant, start: impl FnOnce(*mut OVERLAPPED) -> i32) -> io::Result<u32> {
    // SAFETY: OVERLAPPED is plain data; zeroed is its documented initial state.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = ev.0.as_raw_handle();
    if start(&mut ov) == 0 {
        // SAFETY: reads the thread's last error.
        let e = unsafe { GetLastError() };
        if e != ERROR_IO_PENDING {
            return Err(io::Error::from_raw_os_error(e as i32));
        }
    }
    let ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .min(u32::MAX as u128) as u32;
    let mut n = 0u32;
    // SAFETY: `ov` lives until the operation is complete or cancelled and reaped below.
    if unsafe { GetOverlappedResultEx(h, &ov, &mut n, ms, 0) } == 0 {
        // SAFETY: reads the thread's last error.
        let e = unsafe { GetLastError() };
        if e == WAIT_TIMEOUT {
            // SAFETY: cancel, then wait for the cancellation so `ov` is free to drop.
            unsafe {
                CancelIoEx(h, &ov);
                GetOverlappedResult(h, &ov, &mut n, 1);
            }
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the runner did not answer"));
        }
        return Err(io::Error::from_raw_os_error(e as i32));
    }
    Ok(n)
}

impl Transport for RunnerPipe {
    fn exchange(&self, line: &str, timeout: Duration) -> io::Result<String> {
        let deadline = Instant::now() + timeout;
        let pipe = self.open()?;
        self.check_server(&pipe)?;
        let h = pipe.as_raw_handle();
        let ev = Event::new()?;
        let mut out = line.as_bytes().to_vec();
        out.push(b'\n');
        let mut sent = 0;
        while sent < out.len() {
            let chunk = &out[sent..];
            // SAFETY: the buffer outlives the operation (waited for in `overlapped`).
            sent += overlapped(h, &ev, deadline, |ov| unsafe {
                WriteFile(h, chunk.as_ptr(), chunk.len() as u32, std::ptr::null_mut(), ov)
            })? as usize;
        }
        let mut buf = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        while !buf.contains(&b'\n') && buf.len() < MAX_ANSWER {
            let c = chunk.as_mut_ptr();
            // SAFETY: as above.
            match overlapped(h, &ev, deadline, |ov| unsafe {
                ReadFile(h, c, 64 * 1024, std::ptr::null_mut(), ov)
            }) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n as usize]),
                Err(e) if e.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => break,
                Err(e) => return Err(e),
            }
        }
        let end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
        String::from_utf8(buf[..end].to_vec()).map_err(|_| io::Error::other("the runner answered junk"))
    }
}

/// The helper service's pipe (windows.md §8.1): served by LocalSystem only;
/// setup and uninstall create or delete a profile, so they get two minutes.
pub struct HelperPipe(RunnerPipe);

impl HelperPipe {
    pub fn new() -> Self {
        Self(RunnerPipe::served_by(crate::helper::PIPE, crate::helper::SYSTEM_SID))
    }
}

impl Default for HelperPipe {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::helper::HelperPipe for HelperPipe {
    fn exchange(&self, line: &str) -> io::Result<String> {
        Transport::exchange(&self.0, line, Duration::from_secs(120))
    }
}
