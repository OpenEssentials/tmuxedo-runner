//! The runner's local API on this PC (windows.md §4.1, §11.4; the Mac's
//! `LocalAPI.swift`): the pipe `\\.\pipe\tmuxedo-<user SID>-runner`, one JSON
//! line each way, the same methods as over the gateway
//! (runner/api/runner-api.schema.json).
//!
//! The dashboard reads sessions from HERE, not from tmuxedo's servers: it
//! works offline, needs no user session, and shows exactly what this PC's
//! runner believes. The pipe itself (and its server check) is `win::localpipe`;
//! this module is the requests and the answers, behind [`Transport`].

use crate::dashboard::{self, Card, Snapshot};
use crate::shells::ShellChoice;
use serde_json::{json, Value};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// `\\.\pipe\tmuxedo-<user SID>-runner` (windows.md §4.1); None for a SID
/// that is not one (nothing unchecked reaches a pipe name).
pub fn runner_pipe_name(user_sid: &str) -> Option<String> {
    crate::launch::valid_sid(user_sid).then(|| format!(r"\\.\pipe\tmuxedo-{user_sid}-runner"))
}

/// One request line out, one answer line back, on its own connection.
pub trait Transport: Send + Sync {
    fn exchange(&self, line: &str, timeout: Duration) -> io::Result<String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// The runner is not there (not running, not ours) or answered junk.
    Unavailable(String),
    /// The runner answered with an error.
    Refused { code: String, message: String },
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Unavailable(m) => f.write_str(m),
            CallError::Refused { message, code } if message.is_empty() => write!(f, "the runner refused ({code})"),
            CallError::Refused { message, .. } => f.write_str(message),
        }
    }
}

/// `{"id":"<n>","method":…,"params":…}` (no newline).
pub fn request_line(id: u64, method: &str, params: Value) -> String {
    json!({ "id": id.to_string(), "method": method, "params": params }).to_string()
}

/// An answer line → its `result`, or the error.
pub fn parse_answer(line: &str) -> Result<Value, CallError> {
    let v: Value =
        serde_json::from_str(line.trim()).map_err(|_| CallError::Unavailable("the runner answered junk".into()))?;
    if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
        return Err(CallError::Refused {
            code: e["code"].as_str().unwrap_or("error").into(),
            message: e["message"].as_str().unwrap_or_default().into(),
        });
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

/// How many cards get a preview (each is one `pane.read`).
pub const PREVIEW_CARDS: usize = 12;
/// Lines of a card's preview.
pub const PREVIEW_LINES: usize = 6;

pub struct LocalApi<T: Transport> {
    transport: T,
    next: AtomicU64,
}

impl<T: Transport> LocalApi<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            next: AtomicU64::new(1),
        }
    }

    pub fn call(&self, method: &str, params: Value) -> Result<Value, CallError> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let line = self
            .transport
            .exchange(&request_line(id, method, params), Duration::from_secs(3))
            .map_err(|e| CallError::Unavailable(unavailable_text(&e)))?;
        parse_answer(&line)
    }

    /// Workspaces and panes, cards in the dashboard's order, the first
    /// [`PREVIEW_CARDS`] with a few lines of their screen.
    pub fn snapshot(&self, machine_id: Option<&str>) -> Result<Snapshot, CallError> {
        let ws = self.call("workspace.list", json!({}))?;
        let panes = self.call("pane.list", json!({}))?;
        let mut cards = dashboard::cards(&ws, &panes, machine_id);
        for c in cards.iter_mut().take(PREVIEW_CARDS) {
            // A pane that went away between the two calls just has no preview.
            if let Ok(r) = self.call(
                "pane.read",
                json!({ "pane_id": c.pane_id, "source": "visible", "lines": 40 }),
            ) {
                c.preview = dashboard::preview(r["read"]["text"].as_str().unwrap_or_default(), PREVIEW_LINES);
            }
        }
        Ok(Snapshot { cards })
    }

    /// The **+** card: a new workspace in the runner's work folder whose
    /// pane runs the chosen shell itself (`workspace.create` `program`, local
    /// socket only); the default shell needs none. `system_root`: `%SystemRoot%`.
    pub fn new_session(&self, choice: &ShellChoice, system_root: &str) -> Result<Card, CallError> {
        let mut params = json!({ "label": choice.label(), "focus": true });
        if let Some(program) = choice.program(system_root) {
            params["program"] = json!(program);
        }
        let r = self.call("workspace.create", params)?;
        if r["root_pane"]["pane_id"].as_str().is_none() {
            return Err(CallError::Unavailable(
                "the runner did not say which pane it made".into(),
            ));
        }
        let ws = json!({ "workspaces": [r["workspace"].clone()] });
        let panes = json!({ "panes": [r["root_pane"].clone()] });
        dashboard::cards(&ws, &panes, None)
            .into_iter()
            .next()
            .ok_or_else(|| CallError::Unavailable("the runner answered junk".into()))
    }
}

fn unavailable_text(e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => "the runner is not running".into(),
        io::ErrorKind::TimedOut => "the runner did not answer in time".into(),
        io::ErrorKind::PermissionDenied => "the runner pipe belongs to someone else".into(),
        _ => format!("the runner could not be reached ({e})"),
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Mutex;

    /// Answers by method from a table; records every request.
    pub struct FakeRunner {
        pub answers: Vec<(&'static str, Value)>,
        pub seen: Mutex<Vec<Value>>,
    }

    impl Transport for FakeRunner {
        fn exchange(&self, line: &str, _t: Duration) -> io::Result<String> {
            let req: Value = serde_json::from_str(line).unwrap();
            self.seen.lock().unwrap().push(req.clone());
            let m = req["method"].as_str().unwrap();
            match self.answers.iter().find(|(k, _)| *k == m) {
                Some((_, v)) => Ok(json!({ "id": req["id"], "result": v }).to_string()),
                None if m == "gone" => Err(io::Error::new(io::ErrorKind::NotFound, "no pipe")),
                None => {
                    Ok(json!({ "id": req["id"], "error": { "code": "unknown_method", "message": "" } }).to_string())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeRunner;
    use super::*;
    use std::sync::Mutex;

    fn runner() -> FakeRunner {
        FakeRunner {
            answers: vec![
                (
                    "workspace.list",
                    json!({ "workspaces": [
                        { "workspace_id": "w1", "label": "api", "number": 1 },
                        { "workspace_id": "w2", "label": "web", "number": 2 },
                    ]}),
                ),
                (
                    "pane.list",
                    json!({ "panes": [
                        { "pane_id": "w1:p1", "workspace_id": "w1", "agent": "claude", "agent_status": "working", "cwd": "C:\\work\\api" },
                        { "pane_id": "w2:p1", "workspace_id": "w2", "agent": "codex", "agent_status": "blocked" },
                        { "pane_id": "w2:p2", "workspace_id": "w2", "agent": null, "agent_status": null, "terminal_title": "pwsh" },
                    ]}),
                ),
                ("pane.read", json!({ "read": { "text": "a\nb\n\n" } })),
                (
                    "workspace.create",
                    json!({ "workspace": { "workspace_id": "w3", "label": "Ubuntu", "number": 3 },
                            "root_pane": { "pane_id": "w3:p1", "workspace_id": "w3" } }),
                ),
                ("pane.send_text", json!({ "type": "ok" })),
            ],
            seen: Mutex::new(vec![]),
        }
    }

    #[test]
    fn pipe_names() {
        assert_eq!(
            runner_pipe_name("S-1-5-21-1-2-3-1001").as_deref(),
            Some(r"\\.\pipe\tmuxedo-S-1-5-21-1-2-3-1001-runner")
        );
        assert_eq!(runner_pipe_name(r"S-1-5\..\x"), None);
    }

    #[test]
    fn requests_and_answers() {
        assert_eq!(
            request_line(7, "ping", json!({})),
            r#"{"id":"7","method":"ping","params":{}}"#
        );
        assert_eq!(parse_answer(r#"{"id":"1","result":{"a":1}}"#).unwrap(), json!({"a":1}));
        assert_eq!(
            parse_answer(r#"{"id":"1","error":{"code":"x","message":"no"}}"#),
            Err(CallError::Refused {
                code: "x".into(),
                message: "no".into()
            })
        );
        assert!(matches!(parse_answer("<html>"), Err(CallError::Unavailable(_))));
    }

    #[test]
    fn snapshot_orders_needs_you_first_and_reads_previews() {
        let api = LocalApi::new(runner());
        let s = api.snapshot(Some("m1")).unwrap();
        let ids: Vec<_> = s.cards.iter().map(|c| c.pane_id.as_str()).collect();
        assert_eq!(ids, ["w2:p1", "w1:p1", "w2:p2"]);
        assert_eq!(s.cards[0].preview, ["a", "b"]);
        assert_eq!(s.cards[0].href, "/machines/m1?pane=w2%3Ap1");
        assert_eq!(s.needs_you(), 1);
    }

    #[test]
    fn a_missing_runner_reads_as_unavailable() {
        let api = LocalApi::new(FakeRunner {
            answers: vec![],
            seen: Mutex::new(vec![]),
        });
        assert!(
            matches!(api.call("gone", json!({})), Err(CallError::Unavailable(m)) if m == "the runner is not running")
        );
        assert!(matches!(api.snapshot(None), Err(CallError::Refused { .. })));
    }

    #[test]
    fn new_session_starts_the_shell_as_the_pane_s_program() {
        let api = LocalApi::new(runner());
        let c = api
            .new_session(&ShellChoice::Wsl("Ubuntu".into()), r"C:\Windows")
            .unwrap();
        assert_eq!(c.pane_id, "w3:p1");
        let seen = api.transport.seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "nothing is typed into the pane");
        assert_eq!(seen[0]["method"], "workspace.create");
        assert_eq!(seen[0]["params"]["label"], "Ubuntu");
        assert_eq!(
            seen[0]["params"]["program"],
            json!([r"C:\Windows\System32\wsl.exe", "-d", "Ubuntu"])
        );
        drop(seen);
        let api = LocalApi::new(runner());
        api.new_session(&ShellChoice::Default, r"C:\Windows").unwrap();
        let seen = api.transport.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(
            seen[0]["params"].get("program").is_none(),
            "the default shell needs no program"
        );
    }
}
