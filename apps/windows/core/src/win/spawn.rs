//! Starting the runner (launch.rs): `CreateProcessW` with
//! `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, so the runner inherits exactly the
//! signer's client end and its output pipe, nothing else the app holds;
//! `CREATE_NO_WINDOW` (no console flashes up); the environment block built
//! by `launch::env_block`.
//!
//! The runner is placed in a job object at creation
//! (`PROC_THREAD_ATTRIBUTE_JOB_LIST`, windows.md §3.3, §20.4): kill on close,
//! no breakaway. If the app dies, Windows ends the runner and anything it
//! started; stopping it ends the whole tree at once. The holder is never in
//! it: it is its own logon task (`holdertask`), so terminals outlive both.

use crate::launch::{command_line, env_block, LaunchSpec};
use crate::win::wide;
use std::fs::File;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, InitializeProcThreadAttributeList,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

/// A started runner.
pub struct Runner {
    process: OwnedHandle,
    /// Kill on close: dropping the last handle ends the runner's tree.
    job: OwnedHandle,
    pub pid: u32,
    /// Its stdout and stderr, merged (the log view and the status lines).
    pub output: Option<File>,
}

impl Runner {
    /// The exit code once it has exited, waiting at most `timeout_ms`.
    pub fn wait(&self, timeout_ms: u32) -> Option<u32> {
        // SAFETY: our own process handle.
        unsafe {
            if WaitForSingleObject(self.process.as_raw_handle(), timeout_ms) != WAIT_OBJECT_0 {
                return None;
            }
            let mut code = 0u32;
            (GetExitCodeProcess(self.process.as_raw_handle(), &mut code) != 0).then_some(code)
        }
    }

    /// End it and everything it started (Unpair, quit). Ctrl+C cannot reach
    /// a process without a console, so this is the runner's `SIGKILL` on Windows.
    pub fn terminate(&self) -> io::Result<()> {
        // SAFETY: our own job handle; the process handle as a fallback.
        unsafe {
            if TerminateJobObject(self.job.as_raw_handle(), 1) == 0
                && TerminateProcess(self.process.as_raw_handle(), 1) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

struct AttrList(Vec<u8>);

impl Drop for AttrList {
    fn drop(&mut self) {
        // SAFETY: initialised by InitializeProcThreadAttributeList.
        unsafe { DeleteProcThreadAttributeList(self.0.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST) };
    }
}

fn output_pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    let (mut r, mut w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: out-pointers to locals.
    if unsafe { CreatePipe(&mut r, &mut w, &sa, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fresh handles we own.
    let (r, w) = unsafe { (OwnedHandle::from_raw_handle(r), OwnedHandle::from_raw_handle(w)) };
    // Our read end stays with us.
    // SAFETY: our own handle.
    if unsafe { SetHandleInformation(r.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((r, w))
}

/// A kill-on-close job without breakaway (the runner's).
fn kill_on_close_job() -> io::Result<OwnedHandle> {
    // SAFETY: an unnamed job with default security; owned below.
    let h = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh handle we own.
    let job = unsafe { OwnedHandle::from_raw_handle(h) };
    // SAFETY: zeroed is a valid limit structure to fill in.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the structure and its size, on our own job.
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// Start `spec`. `signer`: the signer pipe's child end (inheritable); the
/// caller drops its copy once this returns.
pub fn launch(spec: &LaunchSpec, signer: Option<&OwnedHandle>) -> io::Result<Runner> {
    let program = spec
        .program
        .to_str()
        .ok_or_else(|| io::Error::other("the runner's path is not Unicode"))?;
    let mut cmd = wide(&command_line(program, &spec.args).map_err(io::Error::other)?);
    let app = wide(program);
    let env = env_block(&spec.env).map_err(io::Error::other)?;
    let (out_r, out_w) = output_pipe()?;

    let mut handles: Vec<HANDLE> = vec![out_w.as_raw_handle()];
    if let Some(s) = signer {
        handles.push(s.as_raw_handle());
    }
    let job = kill_on_close_job()?;
    let jobs: [HANDLE; 1] = [job.as_raw_handle()];
    let mut size = 0usize;
    // SAFETY: the documented size query (fails with ERROR_INSUFFICIENT_BUFFER).
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 2, 0, &mut size) };
    let mut attrs = vec![0u8; size];
    // SAFETY: a buffer of the size Windows asked for.
    if unsafe { InitializeProcThreadAttributeList(attrs.as_mut_ptr() as _, 2, 0, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut attrs = AttrList(attrs);
    // SAFETY: `handles` outlives CreateProcessW below.
    if unsafe {
        UpdateProcThreadAttribute(
            attrs.0.as_mut_ptr() as _,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr().cast(),
            handles.len() * std::mem::size_of::<HANDLE>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // In the job from its first instruction (Windows 10 1607+), so nothing it
    // starts can escape before an AssignProcessToJobObject.
    // SAFETY: `jobs` outlives CreateProcessW below.
    if unsafe {
        UpdateProcThreadAttribute(
            attrs.0.as_mut_ptr() as _,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            jobs.as_ptr().cast(),
            std::mem::size_of_val(&jobs),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: zeroed is a valid STARTUPINFOEXW to fill in.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdOutput = out_w.as_raw_handle();
    si.StartupInfo.hStdError = out_w.as_raw_handle();
    si.lpAttributeList = attrs.0.as_mut_ptr() as _;
    // SAFETY: zeroed is a valid out-structure.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every buffer outlives the call; inheritance is limited to `handles` by the attribute list.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            env.as_ptr().cast(),
            std::ptr::null(),
            &si.StartupInfo,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    drop(attrs);
    // SAFETY: handles CreateProcessW gave us.
    let process = unsafe {
        drop(OwnedHandle::from_raw_handle(pi.hThread));
        OwnedHandle::from_raw_handle(pi.hProcess)
    };
    // The child has its copy of the write end; ours must close or the read end never ends.
    drop(out_w);
    Ok(Runner {
        process,
        job,
        pid: pi.dwProcessId,
        output: Some(File::from(out_r)),
    })
}
