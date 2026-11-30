//! The kill switch's last step: every process running as the account
//! ends, whoever started it (a pane's program that left its job, a
//! scheduled task the account made).

use std::io;
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

fn pids() -> io::Result<Vec<u32>> {
    // SAFETY: a process snapshot, closed below.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut out = vec![];
    // SAFETY: plain data with its size set.
    let mut e: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: the snapshot and entry above.
    let mut more = unsafe { Process32FirstW(snap, &mut e) } != 0;
    while more {
        out.push(e.th32ProcessID);
        // SAFETY: as above.
        more = unsafe { Process32NextW(snap, &mut e) } != 0;
    }
    // SAFETY: opened above.
    unsafe { CloseHandle(snap) };
    Ok(out)
}

/// End every process whose user is `sid`; a few passes, since one may start
/// another while the first pass runs. Returns how many were ended.
pub fn end_all_of(sid: &str) -> io::Result<usize> {
    let me = std::process::id();
    let mut ended = 0;
    for _ in 0..3 {
        let mut found = 0;
        for pid in pids()? {
            if pid == 0 || pid == me {
                continue;
            }
            let Ok(user) = tmuxedo_holder::platform::process_user_sid(pid) else {
                continue;
            };
            if user.as_str() != sid {
                continue;
            }
            found += 1;
            // SAFETY: plain calls; the handle is closed at once.
            unsafe {
                let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if !h.is_null() {
                    if TerminateProcess(h, 1) != 0 {
                        ended += 1;
                    }
                    CloseHandle(h);
                }
            }
        }
        if found == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Ok(ended)
}
