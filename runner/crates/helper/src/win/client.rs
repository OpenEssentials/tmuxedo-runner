//! The owner's side of the pipe (the Windows app, `tmuxedo-helper call`):
//! connect at identification level, check the server is LocalSystem (a
//! pipe planted under the name by anyone else is refused), one request,
//! one answer.

use super::wide;
use crate::proto::{Request, PIPE};
use serde_json::Value;
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::io::IntoRawHandle;
use std::ptr::{null, null_mut};
use std::time::Duration;
use tmuxedo_holder::platform::pipe::Sid;
use tmuxedo_holder::platform::{verify_server, Stream};
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

/// Open `name`, served by `expected`, as a pipe stream.
pub fn connect_served_by(name: &str, expected: &Sid) -> io::Result<Stream> {
    let w = wide(name);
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
        match super::owned(h) {
            Ok(h) => break h,
            // ERROR_PIPE_BUSY: wait once for an instance.
            Err(e) if e.raw_os_error() == Some(231) && !waited => {
                waited = true;
                // SAFETY: NUL-terminated name.
                unsafe { WaitNamedPipeW(w.as_ptr(), 5000) };
            }
            Err(e) => return Err(e),
        }
    };
    verify_server(&h, expected)?;
    // SAFETY: a pipe handle we own and hand over.
    unsafe { Stream::from_inherited(h.into_raw_handle()) }
}

/// Send `req` to the helper; its answer (`{"ok": …}` or `{"error": …}`).
pub fn call(req: &Request) -> Result<Value, String> {
    let system = Sid::parse(crate::account::SYSTEM).expect("a SID");
    let mut s = connect_served_by(PIPE, &system).map_err(|e| format!("the tmuxedo helper is not reachable: {e}"))?;
    // Setup and uninstall create or delete a profile: allow them time.
    s.set_read_timeout(Some(Duration::from_secs(120)))
        .map_err(|e| e.to_string())?;
    let line = serde_json::to_string(req).map_err(|e| e.to_string())?;
    s.write_all(format!("{line}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut answer = String::new();
    BufReader::new(s)
        .read_line(&mut answer)
        .map_err(|e| format!("the helper did not answer: {e}"))?;
    serde_json::from_str(&answer).map_err(|_| "the helper closed the connection".to_string())
}
