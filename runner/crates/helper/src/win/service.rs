//! The service: the SCM entry point, the pipe, and the operations, one at a
//! time, as LocalSystem, never impersonating.

use super::{account, install, launch, procs, wide};
use crate::acl::exposed;
use crate::proto::{self, Request};
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tmuxedo_holder::platform::pipe::{pipe_sddl, Sid};
use tmuxedo_holder::platform::{process_user_sid, Listener, Stream};
use windows_sys::core::PWSTR;
use windows_sys::Win32::System::Services::{
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW, SERVICE_ACCEPT_SHUTDOWN,
    SERVICE_ACCEPT_STOP, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP, SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW,
    SERVICE_WIN32_OWN_PROCESS,
};

/// What the helper started.
#[derive(Default)]
struct State {
    holder: Option<launch::Child>,
    runner: Option<launch::Child>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static STATUS: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());

fn set_status(state: SERVICE_STATUS_CURRENT_STATE, exit: u32) {
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: exit,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_START_PENDING { 5000 } else { 0 },
    };
    let h = STATUS.load(Ordering::SeqCst);
    if !h.is_null() {
        // SAFETY: the handle RegisterServiceCtrlHandlerExW gave.
        unsafe { SetServiceStatus(h, &st) };
    }
}

unsafe extern "system" fn control(code: u32, _t: u32, _d: *mut core::ffi::c_void, _c: *mut core::ffi::c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            // Ending the jobs ends what the helper started.
            if let Ok(mut s) = STATE.lock() {
                *s = None;
            }
            set_status(SERVICE_STOPPED, 0);
            std::process::exit(0);
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        // ERROR_CALL_NOT_IMPLEMENTED
        _ => 120,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name = wide(proto::SERVICE);
    let h = RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control), null_mut());
    if h.is_null() {
        return;
    }
    STATUS.store(h, Ordering::SeqCst);
    set_status(SERVICE_START_PENDING, 0);
    let code = match serve() {
        Ok(()) => 0,
        Err(e) => e.raw_os_error().unwrap_or(1) as u32,
    };
    set_status(SERVICE_STOPPED, code);
}

/// `tmuxedo-helper service`: hand this thread to the service manager.
pub fn run() -> io::Result<()> {
    let mut name = wide(proto::SERVICE);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: a NULL-terminated table; returns when the service stops.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Serve the pipe: only the owner's SID in its DACL; one client at a time.
fn serve() -> io::Result<()> {
    let owner = install::owner()?;
    let sddl = pipe_sddl(&[&owner]).expect("one SID");
    let l = Listener::bind(proto::PIPE, &sddl)?;
    *STATE.lock().unwrap() = Some(State::default());
    set_status(SERVICE_RUNNING, 0);
    for s in l.incoming() {
        let Ok(s) = s else { continue };
        handle(s, &owner);
    }
    Ok(())
}

fn handle(mut s: Stream, owner: &Sid) {
    let answer = match caller_is(&s, owner) {
        Err(e) => proto::error("forbidden", e),
        Ok(()) => match read_request(&s) {
            Err((code, m)) => proto::error(code, m),
            Ok(req) => run_op(&req, owner),
        },
    };
    let _ = s.write_all(format!("{answer}\n").as_bytes());
}

/// The DACL admits only the owner; the client's process is checked too.
fn caller_is(s: &Stream, owner: &Sid) -> Result<(), String> {
    let pid = s.client_pid().map_err(|e| e.to_string())?;
    let who = process_user_sid(pid).map_err(|e| e.to_string())?;
    if &who != owner {
        return Err(format!("only the owner may use the helper (caller runs as {who})"));
    }
    Ok(())
}

fn read_request(s: &Stream) -> Result<Request, proto::Refusal> {
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    let r = s.try_clone().map_err(|e| ("invalid_request", e.to_string()))?;
    let mut line = vec![];
    BufReader::new(r)
        .take(proto::MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut line)
        .map_err(|e| ("invalid_request", e.to_string()))?;
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    proto::parse(&line)
}

fn run_op(req: &Request, owner: &Sid) -> Value {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let st = guard.get_or_insert_with(State::default);
    let r = match req {
        Request::Setup => setup(owner),
        Request::StartRunner {
            server,
            token,
            signer_pipe,
            guardrails,
        } => start_runner(st, server, token, signer_pipe.as_deref(), guardrails.as_ref(), owner),
        Request::StopRunner => {
            let was = st.runner.take().is_some_and(|c| c.running());
            Ok(json!({"stopped": was}))
        }
        Request::RunnerState => state(st),
        Request::StopAll => stop_all(st),
        Request::Uninstall => stop_all(st).and_then(|v| {
            account::remove().map_err(|e| ("uninstall_failed", e.to_string()))?;
            Ok(v)
        }),
    };
    match r {
        Ok(v) => proto::ok(v),
        Err((code, m)) => proto::error(code, m),
    }
}

type OpResult = Result<Value, proto::Refusal>;

/// The owner's profile folder, from the profile list.
fn owner_profile(owner: &Sid) -> io::Result<String> {
    let key = format!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{owner}");
    install::reg_string(&key, "ProfileImagePath")?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the owner has no profile"))
}

/// Refuse when the profile can be read by everyone (or by the account).
fn profile_private(owner: &Sid, account_sid: Option<&str>) -> Result<(), proto::Refusal> {
    let path = owner_profile(owner).map_err(|e| ("profile_unknown", e.to_string()))?;
    let aces = super::grant::aces(&path).map_err(|e| ("profile_unknown", format!("{path}: {e}")))?;
    let also: Vec<&str> = account_sid.into_iter().collect();
    let who = exposed(&aces, &also);
    if who.is_empty() {
        return Ok(());
    }
    Err((
        "profile_shared",
        format!(
            "your profile folder {path} can be read by {}; separate-user mode needs it private",
            who.join(", ")
        ),
    ))
}

fn setup(owner: &Sid) -> OpResult {
    profile_private(owner, None)?;
    let sid = account::setup().map_err(|e| ("setup_failed", e.to_string()))?;
    profile_private(owner, Some(&sid))?;
    Ok(json!({"account": crate::account::ACCOUNT, "sid": sid}))
}

fn start_runner(
    st: &mut State,
    server: &str,
    token: &str,
    signer_pipe: Option<&str>,
    guardrails: Option<&proto::Guardrails>,
    owner: &Sid,
) -> OpResult {
    let pw = account::password()
        .map_err(|e| ("not_set_up", e.to_string()))?
        .ok_or(("not_set_up", "run setup first".to_string()))?;
    let me = std::env::current_exe().map_err(|e| ("no_runner", e.to_string()))?;
    let exe = proto::runner_beside(&me.to_string_lossy()).ok_or(("no_runner", "no runner beside the helper".into()))?;
    if !std::path::Path::new(&exe).is_file() {
        return Err(("no_runner", format!("{exe} is missing; reinstall tmuxedo")));
    }
    let user = crate::account::ACCOUNT;
    if !st.holder.as_ref().is_some_and(|c| c.running()) {
        st.holder = Some(
            launch::start_as(user, &pw, &exe, &proto::holder_args(), &[])
                .map_err(|e| ("start_failed", format!("holder: {e}")))?,
        );
    }
    // A new runner each time: the request may carry a new token.
    st.runner = None;
    let env = proto::runner_env(server, token, signer_pipe, owner.as_str());
    let runner = launch::start_as(user, &pw, &exe, &proto::runner_args(guardrails), &env)
        .map_err(|e| ("start_failed", format!("runner: {e}")))?;
    let pids = json!({"holderPid": st.holder.as_ref().map(|c| c.pid), "runnerPid": runner.pid});
    st.runner = Some(runner);
    Ok(pids)
}

fn child_state(c: &Option<launch::Child>) -> Value {
    match c {
        Some(c) if c.running() => json!({"running": true, "pid": c.pid}),
        _ => json!({"running": false}),
    }
}

fn state(st: &State) -> OpResult {
    let sid = account::sid().map_err(|e| ("state_failed", e.to_string()))?;
    let set_up = sid.is_some() && account::password().ok().flatten().is_some();
    Ok(json!({
        "account": crate::account::ACCOUNT,
        "sid": sid,
        "setUp": set_up,
        "holder": child_state(&st.holder),
        "runner": child_state(&st.runner),
    }))
}

fn stop_all(st: &mut State) -> OpResult {
    st.runner = None;
    st.holder = None;
    let ended = match account::sid().map_err(|e| ("stop_failed", e.to_string()))? {
        Some(sid) => procs::end_all_of(&sid).map_err(|e| ("stop_failed", e.to_string()))?,
        None => 0,
    };
    Ok(json!({"ended": ended}))
}
