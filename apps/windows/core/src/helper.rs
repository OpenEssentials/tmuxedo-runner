//! Separate-user isolation, the app's side (windows.md §8.1, §20.4; the Mac's
//! `IsolationManager`): the helper service's pipe protocol as the owner's
//! client speaks it, what its answers mean for the Isolation tab, the signer
//! pipe the account's runner reaches, and how folder grants are asked for.
//!
//! The helper (`tmuxedo-helper.exe`, LocalSystem, installed beside the app in
//! `Program Files`) does a fixed list of operations over
//! `\\.\pipe\tmuxedo-helper`, one JSON line each way:
//!
//! ```text
//! → {"op":"setup"} | {"op":"runnerState"} | {"op":"stopRunner"} | {"op":"stopAll"} | {"op":"uninstall"}
//! → {"op":"startRunner","server":…,"token":…,"signerPipe":…,"guardrails":{…}}
//! ← {"ok":{…}} | {"error":{"code":…,"message":…}}
//! ```
//!
//! Grants are not the helper's: the owner writes them on folders they own, as
//! themselves, through `tmuxedo-helper.exe grant|revoke <folder>` (which
//! refuses a drive root, the profile, `AppData`, `.ssh` and the like).

use crate::launch::valid_sid;
use serde_json::{json, Value};
use std::fmt;
use std::io;

/// The helper's pipe and executable.
pub const PIPE: &str = r"\\.\pipe\tmuxedo-helper";
pub const HELPER_EXE: &str = "tmuxedo-helper.exe";
/// The account the helper makes.
pub const ACCOUNT: &str = "tmuxedo";
/// LocalSystem: the only server the client trusts on the helper's pipe.
pub const SYSTEM_SID: &str = "S-1-5-18";

/// A refusal or failure the Isolation tab shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperError {
    pub code: String,
    pub message: String,
}

impl fmt::Display for HelperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl HelperError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    /// The helper is not installed or not running (no pipe): the installer adds it.
    pub fn missing(&self) -> bool {
        self.code == "no_helper"
    }
}

/// One request line to the helper, one answer line back.
pub trait HelperPipe {
    fn exchange(&self, line: &str) -> io::Result<String>;
}

/// The answer's `ok` value, or its error.
pub fn parse_answer(line: &str) -> Result<Value, HelperError> {
    let v: Value = serde_json::from_str(line.trim())
        .map_err(|_| HelperError::new("bad_answer", "the helper answered nonsense"))?;
    if let Some(ok) = v.get("ok") {
        return Ok(ok.clone());
    }
    let e = &v["error"];
    Err(HelperError::new(
        e["code"].as_str().unwrap_or("helper_error"),
        e["message"].as_str().unwrap_or("the helper refused"),
    ))
}

/// The helper's `runnerState`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HelperState {
    pub set_up: bool,
    /// The account's SID once it exists.
    pub sid: Option<String>,
    pub holder_running: bool,
    /// The runner's supervisor (`supervise -- run …`), when running.
    pub runner_pid: Option<u32>,
}

impl HelperState {
    pub fn from_value(v: &Value) -> Self {
        let pid = |k: &str| {
            (v[k]["running"] == true)
                .then(|| v[k]["pid"].as_u64().and_then(|p| u32::try_from(p).ok()))
                .flatten()
        };
        Self {
            set_up: v["setUp"] == true,
            sid: v["sid"].as_str().filter(|s| valid_sid(s)).map(str::to_string),
            holder_running: v["holder"]["running"] == true,
            runner_pid: pid("runner"),
        }
    }
}

/// What the Isolation tab says about the separate user.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "phase", rename_all = "camelCase")]
pub enum IsoPhase {
    Checking,
    /// No helper service: the installer adds it (an administrator, once).
    NoHelper,
    NotSetUp,
    #[serde(rename_all = "camelCase")]
    Ready {
        holder_running: bool,
        runner_running: bool,
    },
    Failed {
        message: String,
    },
}

impl IsoPhase {
    pub fn of(state: &Result<HelperState, HelperError>) -> Self {
        match state {
            Ok(s) if s.set_up && s.sid.is_some() => IsoPhase::Ready {
                holder_running: s.holder_running,
                runner_running: s.runner_pid.is_some(),
            },
            Ok(_) => IsoPhase::NotSetUp,
            Err(e) if e.missing() => IsoPhase::NoHelper,
            Err(e) => IsoPhase::Failed {
                message: e.message.clone(),
            },
        }
    }
}

/// The helper, over a pipe (the Windows one is `win::helperpipe`).
pub struct Helper<P: HelperPipe> {
    pipe: P,
}

impl<P: HelperPipe> Helper<P> {
    pub fn new(pipe: P) -> Self {
        Self { pipe }
    }

    pub fn call(&self, req: &Value) -> Result<Value, HelperError> {
        let line = self.pipe.exchange(&req.to_string()).map_err(|e| {
            if matches!(e.kind(), io::ErrorKind::NotFound) {
                HelperError::new(
                    "no_helper",
                    "The tmuxedo helper is not installed. Run the tmuxedo installer again.",
                )
            } else {
                HelperError::new("helper_unreachable", format!("The tmuxedo helper did not answer: {e}"))
            }
        })?;
        parse_answer(&line)
    }

    fn op(&self, op: &str) -> Result<Value, HelperError> {
        self.call(&json!({ "op": op }))
    }

    /// Create (or repair) the account; refused when the owner's profile can be read by others.
    pub fn setup(&self) -> Result<String, HelperError> {
        let v = self.op("setup")?;
        v["sid"]
            .as_str()
            .filter(|s| valid_sid(s))
            .map(str::to_string)
            .ok_or_else(|| HelperError::new("bad_answer", "the helper did not name the account"))
    }

    pub fn state(&self) -> Result<HelperState, HelperError> {
        self.op("runnerState").map(|v| HelperState::from_value(&v))
    }

    /// Start the holder (if not running) and the runner as the account. Returns the runner's pid.
    pub fn start_runner(
        &self,
        server: &str,
        token: &str,
        signer_pipe: &str,
        guardrails: &Value,
    ) -> Result<Option<u32>, HelperError> {
        let mut req = json!({"op": "startRunner", "server": server, "token": token, "signerPipe": signer_pipe});
        if guardrails.as_object().is_some_and(|g| !g.is_empty()) {
            req["guardrails"] = guardrails.clone();
        }
        let v = self.call(&req)?;
        Ok(v["runnerPid"].as_u64().and_then(|p| u32::try_from(p).ok()))
    }

    pub fn stop_runner(&self) -> Result<(), HelperError> {
        self.op("stopRunner").map(|_| ())
    }

    /// The kill switch's part: every process of the account ends.
    pub fn stop_all(&self) -> Result<u64, HelperError> {
        self.op("stopAll").map(|v| v["ended"].as_u64().unwrap_or(0))
    }

    /// `stopAll`, then the account, its profile, its secret and its rights go.
    pub fn uninstall(&self) -> Result<(), HelperError> {
        self.op("uninstall").map(|_| ())
    }
}

/// The signer pipe for the account's runner: the app serves it as the owner;
/// the account may read and write it, but not create a server instance of its
/// own (`FILE_CREATE_PIPE_INSTANCE` is left out: `0x12019b` is generic read
/// and write without it). Protected, nobody else.
pub fn account_signer_sddl(owner_sid: &str, account_sid: &str) -> Result<String, String> {
    for s in [owner_sid, account_sid] {
        if !valid_sid(s) {
            return Err(format!("not a SID: {s:?}"));
        }
    }
    Ok(format!("D:P(A;;GA;;;{owner_sid})(A;;0x12019b;;;{account_sid})"))
}

/// Who may talk to the account signer. Its DACL admits only the owner and
/// the account; of the account's processes (the runner, the holder, every
/// pane) only the runner the helper started may use it: the supervisor whose
/// pid `startRunner` returned, or its child, the runner itself. `parent` is
/// the client's parent pid from a process snapshot (the owner cannot open the
/// account's processes, so the user is the DACL's to check, not this).
pub fn signer_client_allowed(client_pid: u32, parent: Option<u32>, runner_pid: Option<u32>) -> bool {
    let Some(runner) = runner_pid else { return false };
    runner != 0 && (client_pid == runner || parent == Some(runner))
}

/// Whether a pipe whose object is owned by `owner` was made by `expected`,
/// for when the server process cannot be opened. A LocalSystem service's
/// objects are owned by the Administrators group (its token's default owner);
/// only an administrator, who is trusted anyway, can make one so owned.
pub fn pipe_owner_is(expected: &str, owner: &str) -> bool {
    owner == expected || (expected == SYSTEM_SID && owner == "S-1-5-32-544")
}

/// `tmuxedo-helper.exe grant <folder>` / `revoke <folder>`: the arguments.
pub fn grant_args(grant: bool, folder: &str) -> Result<Vec<String>, String> {
    if !crate::settings::grant_path_ok(folder) {
        return Err(format!("{folder} is not a folder tmuxedo can grant"));
    }
    Ok(vec![if grant { "grant" } else { "revoke" }.into(), folder.into()])
}

/// The grant command's outcome: its exit status and what it printed.
pub fn grant_outcome(success: bool, stdout: &str, stderr: &str) -> Result<(), String> {
    if success {
        return Ok(());
    }
    let why = stderr.trim().strip_prefix("tmuxedo-helper: ").unwrap_or(stderr.trim());
    let why = if why.is_empty() { stdout.trim() } else { why };
    Err(if why.is_empty() {
        "the folder could not be granted".into()
    } else {
        why.chars().take(300).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    type Answer = Box<dyn Fn(&Value) -> io::Result<String>>;

    struct Fake {
        sent: RefCell<Vec<Value>>,
        answer: Answer,
    }

    impl HelperPipe for &Fake {
        fn exchange(&self, line: &str) -> io::Result<String> {
            let v: Value = serde_json::from_str(line).unwrap();
            self.sent.borrow_mut().push(v.clone());
            (self.answer)(&v)
        }
    }

    fn fake(answer: impl Fn(&Value) -> io::Result<String> + 'static) -> Fake {
        Fake {
            sent: RefCell::default(),
            answer: Box::new(answer),
        }
    }

    const ACC: &str = "S-1-5-21-1-2-3-1002";
    const OWNER: &str = "S-1-5-21-1-2-3-1001";

    #[test]
    fn requests_and_answers() {
        let f = fake(|v| {
            Ok(match v["op"].as_str().unwrap() {
                "setup" => json!({"ok": {"account": "tmuxedo", "sid": ACC}}),
                "runnerState" => json!({"ok": {"setUp": true, "sid": ACC, "holder": {"running": true, "pid": 7}, "runner": {"running": true, "pid": 9}}}),
                "startRunner" => json!({"ok": {"holderPid": 7, "runnerPid": 9}}),
                "stopAll" => json!({"ok": {"ended": 4}}),
                _ => json!({"ok": {}}),
            }
            .to_string())
        });
        let h = Helper::new(&f);
        assert_eq!(h.setup().unwrap(), ACC);
        let st = h.state().unwrap();
        assert_eq!(
            st,
            HelperState {
                set_up: true,
                sid: Some(ACC.into()),
                holder_running: true,
                runner_pid: Some(9)
            }
        );
        assert_eq!(
            IsoPhase::of(&Ok(st)),
            IsoPhase::Ready {
                holder_running: true,
                runner_running: true
            }
        );
        assert_eq!(
            h.start_runner("https://example.test", "tok", r"\\.\pipe\s", &json!({}))
                .unwrap(),
            Some(9)
        );
        h.start_runner(
            "https://example.test",
            "tok",
            r"\\.\pipe\s",
            &json!({"observeOnly": true}),
        )
        .unwrap();
        assert_eq!(h.stop_all().unwrap(), 4);
        h.stop_runner().unwrap();
        h.uninstall().unwrap();
        let sent = f.sent.borrow();
        assert_eq!(
            sent[2],
            json!({"op": "startRunner", "server": "https://example.test", "token": "tok", "signerPipe": r"\\.\pipe\s"}),
            "no guardrails field when there are none"
        );
        assert_eq!(sent[3]["guardrails"], json!({"observeOnly": true}));
        let ops: Vec<&str> = sent.iter().map(|v| v["op"].as_str().unwrap()).collect();
        assert_eq!(
            ops,
            [
                "setup",
                "runnerState",
                "startRunner",
                "startRunner",
                "stopAll",
                "stopRunner",
                "uninstall"
            ]
        );
    }

    #[test]
    fn refusals_and_missing_helper() {
        let f = fake(|_| {
            Ok(r#"{"error":{"code":"profile_shared","message":"your profile folder can be read by Users"}}"#.into())
        });
        let e = Helper::new(&f).setup().unwrap_err();
        assert_eq!(e.code, "profile_shared");
        assert!(e.to_string().contains("can be read by Users"));
        assert_eq!(IsoPhase::of(&Err(e.clone())), IsoPhase::Failed { message: e.message });

        let f = fake(|_| Err(io::Error::new(io::ErrorKind::NotFound, "no pipe")));
        let e = Helper::new(&f).state().unwrap_err();
        assert!(e.missing());
        assert_eq!(IsoPhase::of(&Err(e)), IsoPhase::NoHelper);

        let f = fake(|_| Ok("<html>".into()));
        assert_eq!(Helper::new(&f).state().unwrap_err().code, "bad_answer");
        let f = fake(|_| Ok(r#"{"ok":{"sid":"S-1-5-21)(A;;GA;;;WD"}}"#.into()));
        assert!(Helper::new(&f).setup().is_err(), "a SID that is not one is refused");
        assert_eq!(IsoPhase::of(&Ok(HelperState::default())), IsoPhase::NotSetUp);
    }

    #[test]
    fn the_account_signer() {
        assert_eq!(
            account_signer_sddl(OWNER, ACC).unwrap(),
            format!("D:P(A;;GA;;;{OWNER})(A;;0x12019b;;;{ACC})")
        );
        assert!(account_signer_sddl(OWNER, "WD").is_err());
        assert!(account_signer_sddl("S-1-5-21)(A;;GA;;;WD", ACC).is_err());
        // 0x12019b: read and write, without FILE_CREATE_PIPE_INSTANCE (4).
        assert_eq!(0x12019b & 4, 0);
        assert_eq!(0x12019b | 4, 0x120089 | 0x120116);

        assert!(
            signer_client_allowed(10, Some(9), Some(9)),
            "the runner, child of the supervisor"
        );
        assert!(signer_client_allowed(9, Some(1), Some(9)));
        assert!(!signer_client_allowed(11, Some(10), Some(9)), "a pane's process");
        assert!(!signer_client_allowed(10, None, Some(9)), "no parent known");
        assert!(!signer_client_allowed(10, Some(9), None), "no runner started");
        assert!(!signer_client_allowed(0, Some(0), Some(0)));
    }

    #[test]
    fn pipe_owners() {
        assert!(pipe_owner_is(ACC, ACC));
        assert!(!pipe_owner_is(ACC, OWNER));
        assert!(pipe_owner_is(SYSTEM_SID, SYSTEM_SID));
        assert!(pipe_owner_is(SYSTEM_SID, "S-1-5-32-544"));
        assert!(!pipe_owner_is(ACC, "S-1-5-32-544"), "only the service's pipe");
    }

    #[test]
    fn grants() {
        assert_eq!(grant_args(true, r"C:\src\app").unwrap(), ["grant", r"C:\src\app"]);
        assert_eq!(grant_args(false, r"C:\src\app").unwrap(), ["revoke", r"C:\src\app"]);
        assert!(grant_args(true, "C:/x").is_err());
        assert!(grant_args(true, "--owner").is_err());
        assert_eq!(grant_outcome(true, "", ""), Ok(()));
        assert_eq!(
            grant_outcome(false, "", "tmuxedo-helper: C:\\Users\\a is the profile folder\n"),
            Err("C:\\Users\\a is the profile folder".into())
        );
        assert_eq!(
            grant_outcome(false, "", ""),
            Err("the folder could not be granted".into())
        );
    }
}
