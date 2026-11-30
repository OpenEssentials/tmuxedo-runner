//! The Windows half of the helper. Every call here is cross-checked for
//! `x86_64-pc-windows-gnu` and waits for a Windows machine to run
//! (windows.md §19.11).

pub mod account;
pub mod client;
pub mod grant;
pub mod install;
pub mod launch;
pub mod procs;
pub mod service;

use std::io;
use std::os::windows::io::{FromRawHandle, OwnedHandle, RawHandle};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{LocalFree, HANDLE, INVALID_HANDLE_VALUE, WIN32_ERROR};
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
use windows_sys::Win32::Security::PSID;

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A NUL-terminated wide string the system returned.
///
/// # Safety
/// `p` is null or points at a NUL-terminated UTF-16 string.
pub(crate) unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
}

pub(crate) fn owned(h: HANDLE) -> io::Result<OwnedHandle> {
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a valid handle nobody else owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(h as RawHandle) })
}

/// A Win32 error code as an `io::Error` (0 is success).
pub(crate) fn check(code: WIN32_ERROR) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

/// A binary SID made from its string form, freed with `LocalFree`.
pub(crate) struct SidBuf(PSID);

impl SidBuf {
    pub(crate) fn parse(s: &str) -> io::Result<SidBuf> {
        let w = wide(s);
        let mut p: PSID = null_mut();
        // SAFETY: NUL-terminated input; `p` is LocalFree'd on drop.
        if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut p) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(SidBuf(p))
    }

    pub(crate) fn as_psid(&self) -> PSID {
        self.0
    }
}

impl Drop for SidBuf {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSidToSidW.
        unsafe { LocalFree(self.0.cast()) };
    }
}

/// The string form of a binary SID.
///
/// # Safety
/// `p` points at a valid SID.
pub(crate) unsafe fn sid_string(p: PSID) -> io::Result<String> {
    let mut s: *mut u16 = null_mut();
    if ConvertSidToStringSidW(p, &mut s) == 0 {
        return Err(io::Error::last_os_error());
    }
    let text = from_wide(s);
    LocalFree(s.cast());
    Ok(text)
}
