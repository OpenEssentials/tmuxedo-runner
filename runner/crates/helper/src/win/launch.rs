//! Starting a program as the account: a batch logon with the password the
//! helper keeps, the account's profile loaded, its own environment block
//! plus what `startRunner` adds, a window station of its own (`lpDesktop`
//! empty), no window, in a kill-on-close job the helper holds.

use super::{owned, wide};
use std::io;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::Security::{LogonUserW, LOGON32_LOGON_BATCH, LOGON32_PROVIDER_DEFAULT};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessAsUserW, ResumeThread, WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows_sys::Win32::UI::Shell::{GetUserProfileDirectoryW, LoadUserProfileW, UnloadUserProfile, PROFILEINFOW};

/// `PI_NOUI`: no message box if the profile cannot be loaded.
const PI_NOUI: u32 = 1;

/// A program the helper started, with its job and the logon it runs in.
/// Dropping it ends the job (kill on close) and unloads the profile.
pub struct Child {
    job: OwnedHandle,
    process: OwnedHandle,
    pub pid: u32,
    token: OwnedHandle,
    profile: HANDLE,
}

// SAFETY: kernel handles, usable from any thread.
unsafe impl Send for Child {}

impl Child {
    pub fn running(&self) -> bool {
        // SAFETY: a process handle we own.
        unsafe { WaitForSingleObject(self.process.as_raw_handle() as HANDLE, 0) == WAIT_TIMEOUT }
    }

    /// End everything in the job.
    pub fn stop(&self) {
        // SAFETY: a job handle we own.
        unsafe { TerminateJobObject(self.job.as_raw_handle() as HANDLE, 1) };
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.stop();
        // SAFETY: loaded for this token below.
        unsafe { UnloadUserProfile(self.token.as_raw_handle() as HANDLE, self.profile) };
    }
}

/// The `NAME=value` pairs of an environment block.
///
/// # Safety
/// `p` points at a block of NUL-terminated strings ending in an empty one.
unsafe fn read_block(p: *const u16) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut at = p;
    loop {
        let mut n = 0;
        while *at.add(n) != 0 {
            n += 1;
        }
        if n == 0 {
            return out;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(at, n));
        if let Some(kv) = crate::proto::env_entry(&s) {
            out.push(kv);
        }
        at = at.add(n + 1);
    }
}

/// Start `exe args…` as `user` (a local account) with `password`, adding
/// `extra` to its environment.
pub fn start_as(
    user: &str,
    password: &str,
    exe: &str,
    args: &[String],
    extra: &[(String, String)],
) -> io::Result<Child> {
    use tmuxedo_holder::platform::spawn;
    let (u, dot) = (wide(user), wide("."));
    let mut pw = wide(password);
    let mut token: HANDLE = null_mut();
    // SAFETY: NUL-terminated strings; the token is owned below.
    let ok = unsafe {
        LogonUserW(
            u.as_ptr(),
            dot.as_ptr(),
            pw.as_ptr(),
            LOGON32_LOGON_BATCH,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };
    pw.iter_mut().for_each(|c| *c = 0);
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = owned(token)?;
    let t = token.as_raw_handle() as HANDLE;
    // SAFETY: plain data.
    let mut pi: PROFILEINFOW = unsafe { std::mem::zeroed() };
    pi.dwSize = std::mem::size_of::<PROFILEINFOW>() as u32;
    pi.dwFlags = PI_NOUI;
    pi.lpUserName = u.as_ptr() as *mut u16;
    // SAFETY: the struct and name live for the call. The first logon creates
    // the profile.
    if unsafe { LoadUserProfileW(t, &mut pi) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let profile = pi.hProfile;
    let unload = |e: io::Error| {
        // SAFETY: loaded just above.
        unsafe { UnloadUserProfile(t, profile) };
        e
    };
    let mut dir = vec![0u16; 512];
    let mut dir_len = dir.len() as u32;
    // SAFETY: a buffer of the size given.
    if unsafe { GetUserProfileDirectoryW(t, dir.as_mut_ptr(), &mut dir_len) } == 0 {
        return Err(unload(io::Error::last_os_error()));
    }
    let mut envp: *mut core::ffi::c_void = null_mut();
    // SAFETY: the block is destroyed after it is read.
    if unsafe { CreateEnvironmentBlock(&mut envp, t, 0) } == 0 {
        return Err(unload(io::Error::last_os_error()));
    }
    // SAFETY: a block CreateEnvironmentBlock made.
    let mut vars = unsafe { read_block(envp as *const u16) };
    // SAFETY: made above.
    unsafe { DestroyEnvironmentBlock(envp) };
    vars.extend(extra.iter().cloned());
    let mut block = spawn::env_block(&vars).map_err(unload)?;
    let mut argv = vec![exe.to_string()];
    argv.extend(args.iter().cloned());
    let mut line = wide(&spawn::command_line(&argv).map_err(unload)?);
    let app = wide(exe);
    // An empty desktop name: a window station of the logon session's own,
    // not the service's (whose ACL the account is not on).
    let desktop = wide("");
    // SAFETY: plain data.
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    si.lpDesktop = desktop.as_ptr() as *mut u16;
    // SAFETY: plain data the call fills.
    let mut info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: NUL-terminated strings, a block, a primary token.
    let ok = unsafe {
        CreateProcessAsUserW(
            t,
            app.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_SUSPENDED,
            block.as_ptr().cast(),
            dir.as_ptr(),
            &si,
            &mut info,
        )
    };
    let err = io::Error::last_os_error();
    // The block held the token: overwrite it.
    block.iter_mut().for_each(|c| *c = 0);
    if ok == 0 {
        return Err(unload(err));
    }
    let process = owned(info.hProcess)?;
    let thread = owned(info.hThread)?;
    let job = match new_job() {
        Ok(j) => j,
        Err(e) => {
            kill(&process);
            return Err(unload(e));
        }
    };
    // SAFETY: handles we own; the process is still suspended.
    unsafe {
        if AssignProcessToJobObject(job.as_raw_handle() as HANDLE, process.as_raw_handle() as HANDLE) == 0 {
            let e = io::Error::last_os_error();
            kill(&process);
            return Err(unload(e));
        }
        ResumeThread(thread.as_raw_handle() as HANDLE);
    }
    drop(thread);
    Ok(Child {
        job,
        process,
        pid: info.dwProcessId,
        token,
        profile,
    })
}

fn kill(p: &OwnedHandle) {
    // SAFETY: a process handle we own.
    unsafe { windows_sys::Win32::System::Threading::TerminateProcess(p.as_raw_handle() as HANDLE, 1) };
}

/// A job whose processes all end when its last handle closes (the helper
/// stopping ends what it started).
fn new_job() -> io::Result<OwnedHandle> {
    // SAFETY: an anonymous job.
    let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
    // SAFETY: plain data.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the struct the class names.
    if unsafe {
        SetInformationJobObject(
            job.as_raw_handle() as HANDLE,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}
