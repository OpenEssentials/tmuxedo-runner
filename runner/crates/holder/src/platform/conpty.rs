//! Windows children (docs/design/windows.md §3): a terminal pane is a
//! pseudoconsole (ConPTY) with the child attached; every child, pane or pipe,
//! is placed in its own job object at creation (`PROC_THREAD_ATTRIBUTE_JOB_LIST`),
//! so the job is the pane's process group: listing, ending and kill-on-close
//! all act on the whole tree.
//!
//! The pure parts (command line, environment block, finding the program,
//! the signal table) are in `spawn.rs` and tested on every OS. None of this
//! has run on Windows yet: the W2 conformance suite is its test.

use super::spawn::{
    batch_command_line, cmd_exe, command_line, env_block, env_get, is_batch, resolve_program, signal_action,
    SignalAction,
};
use super::windows::{owned, raw, wide};
use super::{signal_name, ChildSpec, Control, Spawned};
use crate::wire::ExitInfo;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write};
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Console::{ClosePseudoConsole, CreatePseudoConsole, ResizePseudoConsole, COORD, HPCON};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, InitializeProcThreadAttributeList,
    UpdateProcThreadAttribute, WaitForSingleObject, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

/// How long a closed pane's processes get to exit on the close event before
/// the job ends them (§3.4, `SIGHUP`/`SIGTERM`).
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// The exit code a job's processes get when the holder ends them.
const KILLED_EXIT_CODE: u32 = 1;

/// A job object for one child's tree: `KILL_ON_JOB_CLOSE`, so the tree ends
/// when the holder lets go of the pane (or dies); no breakaway (§3.3).
fn new_job() -> io::Result<OwnedHandle> {
    // SAFETY: no name, default security; the handle is owned at once.
    let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
    // SAFETY: plain data, zero is "no limits".
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: a valid job handle and a correctly sized structure.
    let ok = unsafe {
        SetInformationJobObject(
            raw(&job),
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// An anonymous pipe, (read end, write end), neither inheritable.
fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut r, mut w): (HANDLE, HANDLE) = (null_mut(), null_mut());
    // SAFETY: valid out-pointers; default (non-inheritable) security.
    if unsafe { CreatePipe(&mut r, &mut w, null(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((owned(r)?, owned(w)?))
}

fn inheritable(h: &impl AsRawHandle) -> io::Result<()> {
    // SAFETY: a valid handle we own.
    if unsafe { SetHandleInformation(raw(h), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A `PROC_THREAD_ATTRIBUTE_LIST`. The values it points at must outlive it
/// (they are borrowed by `CreateProcessW`).
struct AttrList {
    buf: Vec<u64>,
}

impl AttrList {
    fn new(count: u32) -> io::Result<AttrList> {
        let mut size = 0usize;
        // SAFETY: the size query; it fails with ERROR_INSUFFICIENT_BUFFER by design.
        unsafe { InitializeProcThreadAttributeList(null_mut(), count, 0, &mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut list = AttrList {
            buf: vec![0u64; size.div_ceil(8)],
        };
        // SAFETY: a buffer of at least `size` bytes, 8-aligned.
        if unsafe { InitializeProcThreadAttributeList(list.ptr(), count, 0, &mut size) } == 0 {
            list.buf = Vec::new();
            return Err(io::Error::last_os_error());
        }
        Ok(list)
    }

    fn ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST
    }

    /// # Safety
    /// `value` must stay valid (and unmoved) until the process is created.
    unsafe fn set(&mut self, attr: u32, value: *const core::ffi::c_void, size: usize) -> io::Result<()> {
        if UpdateProcThreadAttribute(self.ptr(), 0, attr as usize, value, size, null_mut(), null()) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for AttrList {
    fn drop(&mut self) {
        if !self.buf.is_empty() {
            // SAFETY: initialised in `new`.
            unsafe { DeleteProcThreadAttributeList(self.ptr()) };
        }
    }
}

/// What `CreateProcessW` needs, prepared from a [`ChildSpec`].
struct Prepared {
    app: Vec<u16>,
    line: Vec<u16>,
    env: Vec<u16>,
    cwd: Option<Vec<u16>>,
}

fn prepare(spec: &ChildSpec) -> io::Result<Prepared> {
    let prog = resolve_program(&spec.argv[0], env_get(spec.env, "PATH"), spec.cwd, |p| {
        Path::new(p).is_file()
    })?;
    // A batch file (an npm shim, say) runs through the system cmd.exe with
    // cmd's quoting (§9.3); everything else is started directly.
    let (app, line) = if is_batch(&prog) {
        let root = std::env::var("SystemRoot").ok();
        (cmd_exe(root.as_deref()), batch_command_line(&prog, &spec.argv[1..])?)
    } else {
        (prog, command_line(spec.argv)?)
    };
    Ok(Prepared {
        app: wide(OsStr::new(&app)),
        line: wide(OsStr::new(&line)),
        env: env_block(spec.env)?,
        cwd: spec.cwd.map(|c| wide(OsStr::new(c))),
    })
}

/// Create the process with `attrs` and `flags`; returns (process handle, pid).
fn create(mut p: Prepared, si: &mut STARTUPINFOEXW, inherit: bool, flags: u32) -> io::Result<(OwnedHandle, u32)> {
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    // SAFETY: plain data the call fills.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: NUL-terminated wide strings (the command line is writable, as
    // the API requires), a double-NUL environment block, and a startup info
    // whose attribute list and handles outlive the call.
    let ok = unsafe {
        CreateProcessW(
            p.app.as_ptr(),
            p.line.as_mut_ptr(),
            null(),
            null(),
            i32::from(inherit),
            flags | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            p.env.as_ptr() as *const core::ffi::c_void,
            p.cwd.as_ref().map_or(null(), |c| c.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    drop(owned(pi.hThread));
    Ok((owned(pi.hProcess)?, pi.dwProcessId))
}

/// A pseudoconsole handle, closed at most once.
struct Console(Mutex<Option<HPCON>>);

impl Console {
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        let g = self.0.lock().unwrap();
        let Some(h) = *g else { return Ok(()) };
        // SAFETY: a live pseudoconsole; the lock keeps `close` from racing.
        let hr = unsafe { ResizePseudoConsole(h, coord(cols, rows)) };
        if hr < 0 {
            return Err(io::Error::other(format!("ResizePseudoConsole: 0x{hr:08x}")));
        }
        Ok(())
    }

    /// Close it: its processes get the close event and, once its output is
    /// read, the output pipe ends. May wait for that output, so never call it
    /// from the reader's thread.
    fn close(&self) {
        let h = self.0.lock().unwrap().take();
        if let Some(h) = h {
            // SAFETY: taken out of the slot, so closed exactly once.
            unsafe { ClosePseudoConsole(h) };
        }
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        self.close();
    }
}

fn coord(cols: u16, rows: u16) -> COORD {
    // Sizes are clamped to 1..=1000 by the server; keep them in i16 anyway.
    COORD {
        X: cols.min(i16::MAX as u16) as i16,
        Y: rows.min(i16::MAX as u16) as i16,
    }
}

/// A child's job, process and (for a pane) pseudoconsole and input.
struct Inner {
    job: OwnedHandle,
    process: OwnedHandle,
    console: Option<Console>,
    input: Option<Arc<File>>,
    /// The wire signal that made the holder end the job, 0 if none: the exit
    /// report then names it, as a signal death does on Unix.
    ended_by: AtomicI32,
}

impl Inner {
    fn end_job(&self, by: i32) -> io::Result<()> {
        let _ = self
            .ended_by
            .compare_exchange(0, by, Ordering::SeqCst, Ordering::SeqCst);
        // SAFETY: a valid job handle.
        if unsafe { TerminateJobObject(raw(&self.job), KILLED_EXIT_CODE) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn exited_within(&self, d: Duration) -> bool {
        let ms = u32::try_from(d.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: a valid process handle.
        unsafe { WaitForSingleObject(raw(&self.process), ms) == WAIT_OBJECT_0 }
    }

    /// Block until the child (the job's first process) exits, then close
    /// the pseudoconsole so the output pipe ends.
    fn wait(&self) -> ExitInfo {
        // SAFETY: a valid process handle.
        let w = unsafe { WaitForSingleObject(raw(&self.process), INFINITE) };
        let mut code = 0u32;
        // SAFETY: a valid process handle and out-pointer.
        let got = w == WAIT_OBJECT_0 && unsafe { GetExitCodeProcess(raw(&self.process), &mut code) } != 0;
        if let Some(c) = &self.console {
            c.close();
        }
        match self.ended_by.load(Ordering::SeqCst) {
            0 if got => ExitInfo {
                code: Some(code as i32),
                signal: None,
            },
            0 => ExitInfo {
                code: None,
                signal: None,
            },
            by => ExitInfo {
                code: None,
                signal: Some(signal_name(by)),
            },
        }
    }
}

struct JobControl(Arc<Inner>);

impl Control for JobControl {
    fn contains(&self, pid: u32) -> bool {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::IsProcessInJob;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
        // SAFETY: plain calls; the process handle is closed before returning.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return false;
            }
            let mut inside = 0;
            let ok = IsProcessInJob(h, raw(&self.0.job), &mut inside) != 0;
            CloseHandle(h);
            ok && inside != 0
        }
    }

    fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        match &self.0.console {
            Some(c) => c.resize(cols, rows),
            None => Ok(()),
        }
    }

    fn signal(&self, sig: i32) -> io::Result<()> {
        let inner = &self.0;
        match signal_action(sig)? {
            SignalAction::Kill => inner.end_job(sig),
            SignalAction::Interrupt => match &inner.input {
                // The console host turns ^C into Ctrl+C for the foreground process.
                Some(input) => (&**input).write_all(&[0x03]),
                None => Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "SIGINT to a pipe child: it has no console on Windows",
                )),
            },
            SignalAction::Close => {
                if inner.console.is_none() {
                    // A pipe child has no console to close: end it now.
                    return inner.end_job(sig);
                }
                let inner = inner.clone();
                // Closing can wait on output being read; never block the request.
                thread::spawn(move || {
                    if let Some(c) = &inner.console {
                        c.close();
                    }
                    if !inner.exited_within(CLOSE_GRACE) {
                        let _ = inner.end_job(sig);
                    } else {
                        // The child went; end whatever it left in the pane.
                        // SAFETY: a valid job handle.
                        unsafe { TerminateJobObject(raw(&inner.job), KILLED_EXIT_CODE) };
                    }
                });
                Ok(())
            }
        }
    }
}

/// Writes go to a pane's input pipe, which [`JobControl`] shares for ^C.
struct SharedWriter(Arc<File>);

impl Write for SharedWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

fn spawned(pid: u32, reader: File, writer: Box<dyn Write + Send>, inner: Inner) -> Spawned {
    let inner = Arc::new(inner);
    let waiter = inner.clone();
    Spawned {
        pid,
        reader: Box::new(reader),
        writer,
        control: Box::new(JobControl(inner)),
        wait: Box::new(move || waiter.wait()),
    }
}

/// Start a terminal pane: a pseudoconsole of `cols` x `rows` (§3.1) with the
/// child attached and in a new job (§3.3).
pub fn spawn_pane(spec: &ChildSpec, cols: u16, rows: u16) -> io::Result<Spawned> {
    let prepared = prepare(spec)?;
    let job = new_job()?;
    // in: we write `in_w`, the console reads `in_r`; out: the console
    // writes `out_w`, we read `out_r`.
    let (in_r, in_w) = pipe()?;
    let (out_r, out_w) = pipe()?;
    let mut hpc: HPCON = 0;
    // SAFETY: valid pipe handles and out-pointer.
    let hr = unsafe { CreatePseudoConsole(coord(cols, rows), raw(&in_r), raw(&out_w), 0, &mut hpc) };
    if hr < 0 {
        return Err(io::Error::other(format!("CreatePseudoConsole: 0x{hr:08x}")));
    }
    let console = Console(Mutex::new(Some(hpc)));

    let jobs = [raw(&job)];
    let mut attrs = AttrList::new(2)?;
    // SAFETY: the pseudoconsole value is passed by value (its size is
    // HPCON's); the job array lives until after `create`.
    unsafe {
        attrs.set(
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            hpc as *const core::ffi::c_void,
            std::mem::size_of::<HPCON>(),
        )?;
        attrs.set(
            PROC_THREAD_ATTRIBUTE_JOB_LIST,
            jobs.as_ptr() as *const core::ffi::c_void,
            std::mem::size_of_val(&jobs),
        )?;
    }
    // SAFETY: plain data.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.lpAttributeList = attrs.ptr();
    // Explicitly no standard handles: otherwise a child can pick up the
    // holder's own (redirected to its log) instead of the console's.
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    let (process, pid) = create(prepared, &mut si, false, 0)?;
    drop(attrs);
    // The console host holds its own copies of its ends.
    drop(in_r);
    drop(out_w);

    let input = Arc::new(File::from(in_w));
    Ok(spawned(
        pid,
        File::from(out_r),
        Box::new(SharedWriter(input.clone())),
        Inner {
            job,
            process,
            console: Some(console),
            input: Some(input),
            ended_by: AtomicI32::new(0),
        },
    ))
}

/// Start a pipe child: stdin and stdout are pipes, stderr is appended to
/// `stderr` or discarded; no console window; in a new job (§3.3). Only its
/// three standard handles are inherited (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`),
/// never another pane's.
pub fn spawn_pipe(spec: &ChildSpec, stderr: Option<&Path>) -> io::Result<Spawned> {
    let prepared = prepare(spec)?;
    let job = new_job()?;
    let (child_in, in_w) = pipe()?;
    let (out_r, child_out) = pipe()?;
    let err = match stderr {
        Some(path) => super::open_private_append(path)?,
        None => std::fs::OpenOptions::new().write(true).open("NUL")?,
    };
    inheritable(&child_in)?;
    inheritable(&child_out)?;
    inheritable(&err)?;

    let jobs = [raw(&job)];
    let handles = [raw(&child_in), raw(&child_out), raw(&err)];
    let mut attrs = AttrList::new(2)?;
    // SAFETY: both arrays live until after `create`.
    unsafe {
        attrs.set(
            PROC_THREAD_ATTRIBUTE_JOB_LIST,
            jobs.as_ptr() as *const core::ffi::c_void,
            std::mem::size_of_val(&jobs),
        )?;
        attrs.set(
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
            handles.as_ptr() as *const core::ffi::c_void,
            std::mem::size_of_val(&handles),
        )?;
    }
    // SAFETY: plain data.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.lpAttributeList = attrs.ptr();
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = handles[0];
    si.StartupInfo.hStdOutput = handles[1];
    si.StartupInfo.hStdError = handles[2];
    let (process, pid) = create(prepared, &mut si, true, CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)?;
    drop(attrs);
    drop(child_in);
    drop(child_out);
    drop(err);

    Ok(spawned(
        pid,
        File::from(out_r),
        Box::new(File::from(in_w)),
        Inner {
            job,
            process,
            console: None,
            input: None,
            ended_by: AtomicI32::new(0),
        },
    ))
}
