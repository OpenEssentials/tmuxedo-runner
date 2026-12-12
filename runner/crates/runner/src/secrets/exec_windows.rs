//! The Windows transport of `secret exec` (docs/design/windows.md §19.11):
//! the request over the `exec` pipe (this user only), the caller's pid from
//! the pipe, its standard handles by value, and the program started with
//! the caller as its parent process. See the parent module.

use super::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{
    GetLastError, SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Console::{
    GetStdHandle, SetConsoleCtrlHandler, CTRL_BREAK_EVENT, CTRL_C_EVENT, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess, InitializeProcThreadAttributeList, OpenProcess,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_CREATE_PROCESS, PROCESS_DUP_HANDLE,
    PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_PARENT_PROCESS, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};

type Stream = crate::platform::LocalStream;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn reply(s: &mut Stream, v: Value) {
    let _ = s.write_all(format!("{v}\n").as_bytes());
}

fn refuse(s: &mut Stream, code: &str, message: impl Into<String>) {
    reply(s, json!({"error": {"code": code, "message": message.into()}}));
}

// ── server (in the runner) ───────────────────────────────────────────────

/// Serve the pipe on a thread; each request goes to `ask`.
pub fn serve(path: &Path, ask: tokio::sync::mpsc::UnboundedSender<ExecAsk>) -> std::io::Result<()> {
    let l = crate::platform::bind_local(path)?;
    std::thread::Builder::new().name("secret-exec".into()).spawn(move || {
        for s in l.incoming().flatten() {
            let ask = ask.clone();
            let _ = std::thread::Builder::new()
                .name("secret-exec-run".into())
                .spawn(move || handle(s, ask));
        }
    })?;
    Ok(())
}

/// One line, at most 1 MiB (the caller's environment rides along).
fn read_line(s: &Stream) -> Result<Vec<u8>, String> {
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let mut r = BufReader::new(s.try_clone().map_err(|e| e.to_string())?).take(1 << 20);
    let mut line = vec![];
    use std::io::Read;
    r.read_until(b'\n', &mut line).map_err(|e| e.to_string())?;
    let _ = s.set_read_timeout(None);
    if line.last() != Some(&b'\n') {
        return Err("request too long or cut short".into());
    }
    line.pop();
    Ok(line)
}

fn handle(mut s: Stream, ask: tokio::sync::mpsc::UnboundedSender<ExecAsk>) {
    let Some(pid) = crate::platform::peer_pid(&s) else {
        return refuse(&mut s, "forbidden", "unknown caller");
    };
    let line = match read_line(&s) {
        Ok(l) => l,
        Err(e) => return refuse(&mut s, "invalid_request", e),
    };
    let req = match parse_win_request(&line) {
        Ok(r) => r,
        Err((code, message)) => return refuse(&mut s, &code, message),
    };
    let cwd = PathBuf::from(&req.cwd);
    let Some(program) = resolve_program(&req.argv[0], &req.path, &cwd) else {
        return refuse(&mut s, "not_found", format!("{}: command not found", req.argv[0]));
    };
    let program = program.display().to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = ask.send(ExecAsk {
        pid,
        names: req.names.clone(),
        drops: req.drops.clone(),
        file: false,
        program: program.clone(),
        mcp: req.mcp.clone(),
        reply: tx,
    });
    let values = match rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(Ok(v)) => v,
        Ok(Err((code, message))) => return refuse(&mut s, &code, message),
        Err(_) => return refuse(&mut s, "timeout", "the runner did not answer"),
    };
    let base = req.env.clone().unwrap_or_else(|| std::env::vars().collect());
    let env = win_env(base, &values);
    drop(values);
    let env = match env {
        Ok(e) => e,
        Err((code, message)) => return refuse(&mut s, &code, message),
    };
    let child = match start(pid as u32, &program, &req, &env) {
        Ok(c) => c,
        Err(e) => return refuse(&mut s, "spawn_failed", format!("{}: {e}", req.argv[0])),
    };
    drop(env);
    let (process, cpid) = child;
    let process = Arc::new(process);
    reply(&mut s, json!({"started": cpid}));
    // `signal 9` / `signal 15` from a caller that cannot share its console
    // end the program; Ctrl+C reaches it through the console itself.
    if let Ok(r) = s.try_clone() {
        let p = process.clone();
        let _ = std::thread::Builder::new()
            .name("secret-exec-sig".into())
            .spawn(move || {
                let mut r = BufReader::new(r);
                let mut line = String::new();
                while r.read_line(&mut line).unwrap_or(0) > 0 {
                    let n = line.trim().strip_prefix("signal ").and_then(|n| n.parse::<i32>().ok());
                    if matches!(n, Some(crate::platform::sig::SIGKILL | crate::platform::sig::SIGTERM)) {
                        // SAFETY: a process handle we own.
                        unsafe { TerminateProcess(p.as_raw_handle() as HANDLE, 1) };
                    }
                    line.clear();
                }
            });
    }
    // SAFETY: a process handle we own.
    let code = unsafe {
        let h = process.as_raw_handle() as HANDLE;
        let mut code = 1u32;
        if WaitForSingleObject(h, INFINITE) == WAIT_OBJECT_0 && GetExitCodeProcess(h, &mut code) != 0 {
            code
        } else {
            1
        }
    };
    // Exit codes are 32-bit; an NTSTATUS (0xC000013A for Ctrl+C) passes
    // through bit for bit, as the caller exits with it.
    reply(&mut s, json!({"exit": code as i32}));
}

/// The program as a child of the caller (`caller_pid`): the caller's
/// inheritable handles (its three standard handles among them, by value),
/// console, token and job; our environment block. Returns the process
/// handle and pid.
fn start(
    caller_pid: u32,
    program: &str,
    req: &WinRequest,
    env: &[(String, String)],
) -> std::io::Result<(OwnedHandle, u32)> {
    use tmuxedo_holder::platform::spawn;
    let (app, line) = if spawn::is_batch(program) {
        let cmd = spawn::cmd_exe(std::env::var("SystemRoot").ok().as_deref());
        (cmd, spawn::batch_command_line(program, &req.argv[1..])?)
    } else {
        (program.to_string(), spawn::command_line(&req.argv)?)
    };
    let mut block = spawn::env_block(env)?;
    // SAFETY: plain call; the handle is owned below.
    let caller = unsafe { OpenProcess(PROCESS_CREATE_PROCESS | PROCESS_DUP_HANDLE, 0, caller_pid) };
    if caller.is_null() {
        let e = std::io::Error::last_os_error();
        return Err(std::io::Error::new(
            e.kind(),
            format!("cannot open the calling process ({e}); is it running elevated?"),
        ));
    }
    // SAFETY: a fresh handle from OpenProcess.
    let caller = unsafe { OwnedHandle::from_raw_handle(caller as _) };
    let parent: HANDLE = caller.as_raw_handle() as HANDLE;
    let mut size = 0usize;
    // SAFETY: the documented size query (fails with the size filled in).
    unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
    let mut attrs = vec![0u8; size];
    let list = attrs.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    // SAFETY: a buffer of the size asked for; `parent` outlives the list.
    unsafe {
        if InitializeProcThreadAttributeList(list, 1, 0, &mut size) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_PARENT_PROCESS as usize,
            &parent as *const HANDLE as *const _,
            std::mem::size_of::<HANDLE>(),
            null_mut(),
            null(),
        ) == 0
        {
            let e = std::io::Error::last_os_error();
            DeleteProcThreadAttributeList(list);
            return Err(e);
        }
    }
    // SAFETY: plain data.
    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = req.stdio[0] as usize as HANDLE;
    si.StartupInfo.hStdOutput = req.stdio[1] as usize as HANDLE;
    si.StartupInfo.hStdError = req.stdio[2] as usize as HANDLE;
    si.lpAttributeList = list;
    let app_w = wide(&app);
    let mut line_w = wide(&line);
    let cwd_w = wide(&req.cwd);
    // SAFETY: plain data the call fills.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: NUL-terminated strings and a block, a live attribute list.
    // Inheritance is from the parent named in the list (the caller), not us.
    let ok = unsafe {
        CreateProcessW(
            app_w.as_ptr(),
            line_w.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            block.as_ptr() as *const _,
            cwd_w.as_ptr(),
            &si.StartupInfo,
            &mut pi,
        )
    };
    let err = std::io::Error::last_os_error();
    // SAFETY: initialised above.
    unsafe { DeleteProcThreadAttributeList(list) };
    // The block held the values: overwrite it now.
    block.iter_mut().for_each(|c| *c = 0);
    if ok == 0 {
        return Err(err);
    }
    // SAFETY: handles CreateProcessW gave us.
    unsafe {
        drop(OwnedHandle::from_raw_handle(pi.hThread as _));
        Ok((OwnedHandle::from_raw_handle(pi.hProcess as _), pi.dwProcessId))
    }
}

// ── client (the CLI in a pane) ───────────────────────────────────────────

/// Ctrl+C and Ctrl+Break go to the program through the console; the CLI
/// stays to report its exit. A handler (not `SetConsoleCtrlHandler(NULL,
/// TRUE)`, which a child would inherit) so the program still gets them.
unsafe extern "system" fn keep_waiting(event: u32) -> BOOL {
    BOOL::from(event == CTRL_C_EVENT || event == CTRL_BREAK_EVENT)
}

/// This process's three standard handles, made inheritable (the program is
/// started with this process as its parent and takes them by value). A
/// missing one is 0.
fn stdio_values() -> [u64; 3] {
    [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|which| {
        // SAFETY: plain calls on our own standard handles.
        unsafe {
            let h = GetStdHandle(which);
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return 0;
            }
            if SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
                let _ = GetLastError();
            }
            h as usize as u64
        }
    })
}

/// Run `argv` with secrets `names` through the runner; returns the exit code
/// to exit with.
/// `drops`: `names` are dropped keys (`--drop`), sent as `drops`.
pub fn client(
    socket: &Path,
    names: &[String],
    drops: bool,
    file: bool,
    argv: &[String],
    mcp: Option<(&str, &str)>,
) -> Result<i32, String> {
    if file {
        return Err("--file is not supported on Windows; use the key from the environment".into());
    }
    let mut s = crate::platform::connect_local(socket).map_err(|e| {
        format!(
            "the runner is not reachable at {} ({e}); run this in a tmuxedo pane",
            socket.display()
        )
    })?;
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .map_err(|e| format!("current folder: {e}"))?;
    let env: serde_json::Map<String, Value> = std::env::vars().map(|(k, v)| (k, Value::String(v))).collect();
    let mut req = json!({
        "argv": argv, "cwd": cwd,
        "path": std::env::var("PATH").unwrap_or_default(), "env": env,
        "stdio": stdio_values(),
    });
    req[if drops { "drops" } else { "names" }] = json!(names);
    if let Some((p, sv)) = mcp {
        req["mcp"] = json!({"plugin": p, "server": sv});
    }
    // SAFETY: a handler with the documented signature, never removed.
    unsafe { SetConsoleCtrlHandler(Some(keep_waiting), 1) };
    s.write_all(format!("{req}\n").as_bytes())
        .map_err(|e| format!("talking to the runner: {e}"))?;
    let mut r = BufReader::new(s.try_clone().map_err(|e| e.to_string())?);
    let mut first = String::new();
    r.read_line(&mut first).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&first).map_err(|_| "the runner closed the connection".to_string())?;
    if let Some(e) = v.get("error") {
        return Err(format!(
            "{}: {}",
            e["code"].as_str().unwrap_or("error"),
            e["message"].as_str().unwrap_or("")
        ));
    }
    let mut last = String::new();
    r.read_line(&mut last).map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&last).map_err(|_| "the runner went away".to_string())?;
    Ok(v["exit"].as_i64().map(|c| c as i32).unwrap_or(1))
}
