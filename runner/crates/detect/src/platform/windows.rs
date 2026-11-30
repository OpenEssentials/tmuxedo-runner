//! Windows (docs/design/windows.md §9.4): a process's name and argv from its
//! command line, and its parent from a Toolhelp snapshot. The pane's
//! foreground job, current folder and terminal have no Windows meaning here
//! (the runner asks the holder, which holds each pane's job object).

use super::{Job, Process};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle this module opened and owns.
        unsafe { CloseHandle(self.0) };
    }
}

fn open(pid: u32) -> Option<Handle> {
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: plain call; a null handle is checked.
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    (!h.is_null()).then_some(Handle(h))
}

/// The executable's full path (`QueryFullProcessImageNameW`).
pub fn image(pid: u32) -> Option<String> {
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    let h = open(pid)?;
    let mut buf = vec![0u16; 32 * 1024];
    let mut len = buf.len() as u32;
    // SAFETY: a valid handle, a buffer of `len` units, its length.
    let ok = unsafe { QueryFullProcessImageNameW(h.0, 0, buf.as_mut_ptr(), &mut len) } != 0;
    ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
}

/// The command line as the process was started with it
/// (`NtQueryInformationProcess`, `ProcessCommandLineInformation`, Windows
/// 8.1+), split as the C runtime splits it.
pub fn command_line(pid: u32) -> Option<Vec<String>> {
    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
    use windows_sys::Win32::Foundation::UNICODE_STRING;
    let h = open(pid)?;
    // The answer is a UNICODE_STRING followed by its characters.
    let mut buf = vec![0u64; 4096];
    let mut need = 0u32;
    for _ in 0..2 {
        let bytes = (buf.len() * 8) as u32;
        // SAFETY: a valid handle; a buffer of `bytes` bytes, 8-aligned.
        let st = unsafe {
            NtQueryInformationProcess(
                h.0,
                ProcessCommandLineInformation,
                buf.as_mut_ptr().cast(),
                bytes,
                &mut need,
            )
        };
        if st >= 0 {
            // SAFETY: on success the buffer starts with a UNICODE_STRING whose
            // Buffer points inside it, Length bytes long.
            let us = unsafe { &*(buf.as_ptr() as *const UNICODE_STRING) };
            if us.Buffer.is_null() || us.Length == 0 {
                return Some(vec![]);
            }
            let start = buf.as_ptr() as usize;
            let at = us.Buffer as usize;
            let len = usize::from(us.Length);
            if at < start || at + len > start + buf.len() * 8 {
                return None;
            }
            // SAFETY: checked to lie within `buf`.
            let units = unsafe { std::slice::from_raw_parts(us.Buffer, len / 2) };
            return Some(super::parse_command_line(&String::from_utf16_lossy(units)));
        }
        if need as usize <= buf.len() * 8 {
            return None;
        }
        buf = vec![0u64; (need as usize).div_ceil(8)];
    }
    None
}

/// The parent pid Toolhelp records (it may be dead and its pid reused: the
/// runner's hook check adds the creation-time rule, windows.md §4.3).
pub fn parent(pid: u32) -> Option<u32> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    // SAFETY: plain call; an invalid handle is checked.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return None;
    }
    let snap = Handle(snap);
    // SAFETY: plain data; dwSize set as the API requires.
    let mut e: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: a valid snapshot handle and a sized entry.
    let mut more = unsafe { Process32FirstW(snap.0, &mut e) } != 0;
    while more {
        if e.th32ProcessID == pid {
            let p = e.th32ParentProcessID;
            return (p != 0 && p != pid).then_some(p);
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snap.0, &mut e) } != 0;
    }
    None
}

/// Name (the executable's file name, `node.exe`) and argv (the command
/// line; empty when it cannot be read).
pub fn process(pid: u32) -> Option<Process> {
    let image = image(pid)?;
    let name = image.rsplit(['\\', '/']).next().unwrap_or(&image).to_string();
    Some(Process {
        pid,
        name,
        argv: command_line(pid).unwrap_or_default(),
    })
}

pub fn foreground_job(_: u32) -> Option<Job> {
    None
}

/// Another process's current folder has no documented API (§9.2).
pub fn cwd(_: u32) -> Option<String> {
    None
}

pub fn tty(_: u32) -> Option<String> {
    None
}
