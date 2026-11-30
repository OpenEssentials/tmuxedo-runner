//! The helper's pipe protocol: one JSON line each way per connection.
//!
//! ```text
//! → {"op": "setup"}
//! → {"op": "startRunner", "server": "https://…", "token": "…", "signerPipe": "\\\\.\\pipe\\…",
//!    "guardrails": {"observeOnly": true, "allowUser": "…", "confirmTimeout": 30}}
//! → {"op": "stopRunner"} | {"op": "runnerState"} | {"op": "stopAll"} | {"op": "uninstall"}
//! ← {"ok": {…}} | {"error": {"code": "…", "message": "…"}}
//! ```
//!
//! The list is fixed: nothing in a request becomes a command line, a path to
//! run or an account name. What `startRunner` carries reaches the runner's
//! environment only, after the checks in [`check`].

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The helper's pipe.
pub const PIPE: &str = r"\\.\pipe\tmuxedo-helper";
/// The service's name.
pub const SERVICE: &str = "tmuxedo-helper";
/// A request line longer than this is refused unread.
pub const MAX_LINE: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub enum Request {
    /// Create (or repair) the account; refuse when the owner's profile is
    /// readable by other users.
    Setup,
    /// Start the holder (if not running) and the runner as the account.
    #[serde(rename_all = "camelCase")]
    StartRunner {
        server: String,
        token: String,
        /// The app's signer pipe, whose DACL admits the account.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signer_pipe: Option<String>,
        /// The machine-side controls the owner chose (windows.md §8.3): they
        /// become the runner's own flags.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guardrails: Option<Guardrails>,
    },
    /// End the runner (the holder and its terminals stay).
    StopRunner,
    RunnerState,
    /// The kill switch: the runner, the holder and every other process of
    /// the account end.
    StopAll,
    /// `stopAll`, then the account, its profile, its secret and its rights
    /// are removed.
    Uninstall,
}

/// The runner's guardrail flags, as `startRunner` may ask for them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Guardrails {
    /// `--observe-only`.
    #[serde(default)]
    pub observe_only: bool,
    /// `--allow-user <id>`: an account id (letters, digits, `-`, `_`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_user: Option<String>,
    /// `--confirm-on-mac --confirm-timeout <s>` (5–300): ask the owner over
    /// the signer before remote control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_timeout: Option<u64>,
}

/// An account id as the server issues them.
pub fn user_id_ok(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Request {
    pub fn op(&self) -> &'static str {
        match self {
            Request::Setup => "setup",
            Request::StartRunner { .. } => "startRunner",
            Request::StopRunner => "stopRunner",
            Request::RunnerState => "runnerState",
            Request::StopAll => "stopAll",
            Request::Uninstall => "uninstall",
        }
    }
}

/// A refusal: (code, message).
pub type Refusal = (&'static str, String);

/// Read one request line and check it.
pub fn parse(line: &[u8]) -> Result<Request, Refusal> {
    if line.len() > MAX_LINE {
        return Err(("invalid_request", "request too long".into()));
    }
    let bad = |e: String| ("invalid_request", format!("not a helper request: {e}"));
    let v: Value = serde_json::from_slice(line).map_err(|e| bad(e.to_string()))?;
    // Unknown fields are refused (serde lets them through on unit variants).
    let allowed: &[&str] = match v["op"].as_str() {
        Some("startRunner") => &["op", "server", "token", "signerPipe", "guardrails"],
        _ => &["op"],
    };
    if let Some(extra) = v
        .as_object()
        .and_then(|o| o.keys().find(|k| !allowed.contains(&k.as_str())))
    {
        return Err(bad(format!("unknown field {extra}")));
    }
    let r: Request = serde_json::from_value(v).map_err(|e| bad(e.to_string()))?;
    check(&r)?;
    Ok(r)
}

/// Text that goes into another process's environment: printable ASCII, no
/// spaces or quotes, bounded.
fn plain(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_graphic() && b != b'"')
}

/// The server is `https://host[:port][/path]`, or `http://` to this machine
/// only (development).
pub fn server_ok(s: &str) -> bool {
    if !plain(s, 2048) {
        return false;
    }
    let rest = if let Some(r) = s.strip_prefix("https://") {
        r
    } else if let Some(r) = s.strip_prefix("http://") {
        let host = r.split(['/', ':']).next().unwrap_or("");
        if !matches!(host, "localhost" | "127.0.0.1") {
            return false;
        }
        r
    } else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty() && !host.contains('@') && !host.starts_with(':')
}

/// The signer pipe: `\\.\pipe\` and a plain name.
pub fn signer_pipe_ok(s: &str) -> bool {
    let Some(name) = s.strip_prefix(r"\\.\pipe\") else {
        return false;
    };
    !name.is_empty()
        && name.len() <= 200
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn check(r: &Request) -> Result<(), Refusal> {
    if let Request::StartRunner {
        server,
        token,
        signer_pipe,
        guardrails,
    } = r
    {
        if let Some(g) = guardrails {
            if g.allow_user.as_deref().is_some_and(|u| !user_id_ok(u)) {
                return Err(("invalid_request", "allowUser is not an account id".into()));
            }
            if g.confirm_timeout.is_some_and(|t| !(5..=300).contains(&t)) {
                return Err(("invalid_request", "confirmTimeout must be 5 to 300 seconds".into()));
            }
            if g.confirm_timeout.is_some() && signer_pipe.is_none() {
                return Err(("invalid_request", "confirm needs the signer pipe".into()));
            }
        }
        if !server_ok(server) {
            return Err(("invalid_request", "server must be an https:// address".into()));
        }
        if !plain(token, 1024) || token.len() < 16 {
            return Err(("invalid_request", "token is not a runner token".into()));
        }
        if signer_pipe.as_deref().is_some_and(|p| !signer_pipe_ok(p)) {
            return Err(("invalid_request", "signerPipe is not a pipe name".into()));
        }
    }
    Ok(())
}

pub fn ok(v: Value) -> Value {
    json!({ "ok": v })
}

pub fn error(code: &str, message: impl Into<String>) -> Value {
    json!({"error": {"code": code, "message": message.into()}})
}

/// The two programs `startRunner` starts, as arguments to the runner
/// binary installed beside the helper: each under the runner's own
/// supervisor (it starts the program again when it exits, except with
/// code 78), the holder first.
pub fn holder_args() -> Vec<String> {
    ["supervise", "--", "holder", "--wait"].map(String::from).to_vec()
}

pub fn runner_args(g: Option<&Guardrails>) -> Vec<String> {
    let mut v: Vec<String> = ["supervise", "--", "run", "--managed", "--no-start-holder"]
        .map(String::from)
        .to_vec();
    let Some(g) = g else { return v };
    if g.observe_only {
        v.push("--observe-only".into());
    }
    if let Some(u) = g.allow_user.as_deref().filter(|u| user_id_ok(u)) {
        v.extend(["--allow-user".into(), u.into()]);
    }
    if let Some(t) = g.confirm_timeout {
        // The runner's flag keeps the Mac's name; it means "this machine".
        v.extend([
            "--confirm-on-mac".into(),
            "--confirm-timeout".into(),
            t.clamp(5, 300).to_string(),
        ]);
    }
    v
}

/// The variables `startRunner` adds to the account's own environment. The
/// signer's server runs as the owner, not as the account, so the runner is
/// told whose server to accept (`TMUXEDO_SIGNER_OWNER_SID`, §4.1). The
/// runner's local API pipe also admits the owner by SID
/// (`TMUXEDO_RUNNER_SOCKET_GROUP`), so the owner's app reads the dashboard.
pub fn runner_env(server: &str, token: &str, signer_pipe: Option<&str>, owner_sid: &str) -> Vec<(String, String)> {
    let mut v = vec![
        ("TMUXEDO_SERVER".to_string(), server.to_string()),
        ("TMUXEDO_RUNNER_TOKEN".to_string(), token.to_string()),
        ("TMUXEDO_RUNNER_SOCKET_GROUP".to_string(), owner_sid.to_string()),
    ];
    if let Some(p) = signer_pipe {
        v.push(("TMUXEDO_SIGNER_SOCKET".to_string(), p.to_string()));
        v.push(("TMUXEDO_SIGNER_OWNER_SID".to_string(), owner_sid.to_string()));
    }
    v
}

/// The service's security descriptor: the system's defaults (LocalSystem
/// and Administrators manage it; interactive and service users query it)
/// plus the owner, who may start, stop and query it, so the app starts the
/// helper on demand without elevation.
pub fn service_sddl(owner_sid: &str) -> String {
    format!(
        "D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)(A;;CCDCLCSWRPWPDTLOCRSDRCWDWO;;;BA)\
         (A;;CCLCSWLOCRRC;;;IU)(A;;CCLCSWLOCRRC;;;SU)(A;;LCRPWPLORC;;;{owner_sid})"
    )
}

/// The service's command line: the helper itself, `service`.
pub fn service_command(exe: &str) -> String {
    format!("\"{exe}\" service")
}

/// The runner the helper starts: installed beside the helper (both under
/// `Program Files`, which only administrators can change).
pub fn runner_beside(helper_exe: &str) -> Option<String> {
    let dir = helper_exe.rsplit_once('\\')?.0;
    (!dir.is_empty()).then(|| format!("{dir}\\tmuxedo-runner.exe"))
}

/// One `NAME=value` entry of a Windows environment block. A name may start
/// with `=` (the per-drive folders, `=C:=C:\x`); it ends at the next `=`.
pub fn env_entry(s: &str) -> Option<(String, String)> {
    let skip = usize::from(s.starts_with('='));
    let i = s[skip..].find('=')? + skip;
    (i > 0).then(|| (s[..i].to_string(), s[i + 1..].to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "test-runner-token-not-real";

    #[test]
    fn requests_parse_by_op() {
        assert_eq!(parse(br#"{"op":"setup"}"#), Ok(Request::Setup));
        assert_eq!(parse(br#"{"op":"stopAll"}"#), Ok(Request::StopAll));
        assert_eq!(parse(br#"{"op":"runnerState"}"#), Ok(Request::RunnerState));
        assert_eq!(parse(br#"{"op":"stopRunner"}"#), Ok(Request::StopRunner));
        assert_eq!(parse(br#"{"op":"uninstall"}"#), Ok(Request::Uninstall));
        let line = format!(
            r#"{{"op":"startRunner","server":"https://example.test","token":"{TOKEN}","signerPipe":"\\\\.\\pipe\\tmuxedo-signer-ab12"}}"#
        );
        let r = parse(line.as_bytes()).unwrap();
        assert_eq!(
            r,
            Request::StartRunner {
                server: "https://example.test".into(),
                token: TOKEN.into(),
                signer_pipe: Some(r"\\.\pipe\tmuxedo-signer-ab12".into()),
                guardrails: None,
            }
        );
        assert_eq!(r.op(), "startRunner");
        // Round trip.
        assert_eq!(parse(serde_json::to_string(&r).unwrap().as_bytes()), Ok(r));
        let line = format!(
            r#"{{"op":"startRunner","server":"https://example.test","token":"{TOKEN}","signerPipe":"\\\\.\\pipe\\s","guardrails":{{"observeOnly":true,"allowUser":"user_1","confirmTimeout":60}}}}"#
        );
        let Request::StartRunner { guardrails, .. } = parse(line.as_bytes()).unwrap() else {
            panic!("not startRunner")
        };
        assert_eq!(
            guardrails,
            Some(Guardrails {
                observe_only: true,
                allow_user: Some("user_1".into()),
                confirm_timeout: Some(60)
            })
        );
    }

    #[test]
    fn guardrails_are_checked() {
        let line = |g: &str, pipe: bool| {
            let pipe = if pipe { r#","signerPipe":"\\\\.\\pipe\\s""# } else { "" };
            format!(
                r#"{{"op":"startRunner","server":"https://example.test","token":"{TOKEN}"{pipe},"guardrails":{g}}}"#
            )
        };
        assert!(parse(line(r#"{}"#, false).as_bytes()).is_ok());
        for (g, pipe) in [
            (r#"{"allowUser":"--server=x"}"#, true),
            (r#"{"allowUser":""}"#, true),
            (r#"{"confirmTimeout":4}"#, true),
            (r#"{"confirmTimeout":301}"#, true),
            (r#"{"confirmTimeout":30}"#, false),
            (r#"{"shell":"cmd"}"#, true),
            (r#"{"observeOnly":"yes"}"#, true),
        ] {
            assert!(parse(line(g, pipe).as_bytes()).is_err(), "{g}");
        }
    }

    #[test]
    fn anything_else_is_refused() {
        for bad in [
            &br#"{"op":"exec","cmd":"x"}"#[..],
            br#"{"op":"setup","user":"admin"}"#,
            br#"{"op":"startRunner","server":"https://example.test"}"#,
            br#"not json"#,
            br#"{}"#,
        ] {
            assert_eq!(
                parse(bad).unwrap_err().0,
                "invalid_request",
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        let long = vec![b' '; MAX_LINE + 1];
        assert_eq!(parse(&long).unwrap_err().1, "request too long");
    }

    #[test]
    fn start_runner_fields_are_checked() {
        let start = |server: &str, token: &str, pipe: Option<&str>| {
            check(&Request::StartRunner {
                server: server.into(),
                token: token.into(),
                signer_pipe: pipe.map(String::from),
                guardrails: None,
            })
        };
        assert!(start("https://example.test", TOKEN, None).is_ok());
        assert!(start("https://example.test:8443/x", TOKEN, None).is_ok());
        assert!(start("http://localhost:3000", TOKEN, None).is_ok());
        assert!(start("http://127.0.0.1:3000", TOKEN, None).is_ok());
        for s in [
            "http://example.test",
            "ftp://example.test",
            "https://",
            "https://user@example.test",
            "https://exa mple.test",
            "https://example.test\"",
            "https://example.test\n",
            "https://:443",
        ] {
            assert!(start(s, TOKEN, None).is_err(), "{s:?}");
        }
        for t in ["", "short", "has space in it-------", "quote\"-----------------"] {
            assert!(start("https://example.test", t, None).is_err(), "{t:?}");
        }
        assert!(start("https://example.test", &"x".repeat(1025), None).is_err());
        for p in [
            r"\\.\pipe\",
            r"\\.\pipe\a b",
            r"\\.\pipe\a\b",
            r"\\server\pipe\x",
            r"C:\x",
            "x",
        ] {
            assert!(start("https://example.test", TOKEN, Some(p)).is_err(), "{p:?}");
        }
    }

    #[test]
    fn what_start_runner_starts() {
        assert_eq!(holder_args().join(" "), "supervise -- holder --wait");
        assert_eq!(
            runner_args(None).join(" "),
            "supervise -- run --managed --no-start-holder"
        );
        let g = Guardrails {
            observe_only: true,
            allow_user: Some("u1".into()),
            confirm_timeout: Some(30),
        };
        assert_eq!(
            runner_args(Some(&g)).join(" "),
            "supervise -- run --managed --no-start-holder --observe-only --allow-user u1 --confirm-on-mac --confirm-timeout 30"
        );
        let env = runner_env(
            "https://example.test",
            TOKEN,
            Some(r"\\.\pipe\s"),
            "S-1-5-21-1-2-3-1001",
        );
        let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "TMUXEDO_SERVER",
                "TMUXEDO_RUNNER_TOKEN",
                "TMUXEDO_RUNNER_SOCKET_GROUP",
                "TMUXEDO_SIGNER_SOCKET",
                "TMUXEDO_SIGNER_OWNER_SID"
            ]
        );
        assert_eq!(env[2].1, "S-1-5-21-1-2-3-1001");
        assert_eq!(runner_env("https://example.test", TOKEN, None, "S-1-5-18").len(), 3);
    }

    #[test]
    fn service_strings() {
        let s = service_sddl("S-1-5-21-1-2-3-1001");
        assert!(s.starts_with("D:(A;;CCLCSWRPWPDTLOCRRC;;;SY)"), "{s}");
        assert!(s.ends_with("(A;;LCRPWPLORC;;;S-1-5-21-1-2-3-1001)"), "{s}");
        assert!(!s.contains(' '), "{s}");
        assert_eq!(
            service_command(r"C:\Program Files\tmuxedo\tmuxedo-helper.exe"),
            r#""C:\Program Files\tmuxedo\tmuxedo-helper.exe" service"#
        );
        assert_eq!(
            runner_beside(r"C:\Program Files\tmuxedo\tmuxedo-helper.exe").as_deref(),
            Some(r"C:\Program Files\tmuxedo\tmuxedo-runner.exe")
        );
        assert_eq!(runner_beside("tmuxedo-helper.exe"), None);
    }

    #[test]
    fn environment_entries() {
        assert_eq!(env_entry("PATH=C:\\x;y=z"), Some(("PATH".into(), "C:\\x;y=z".into())));
        assert_eq!(env_entry("=C:=C:\\x"), Some(("=C:".into(), "C:\\x".into())));
        assert_eq!(env_entry("ÉTÉ=1"), Some(("ÉTÉ".into(), "1".into())));
        assert_eq!(env_entry("EMPTY="), Some(("EMPTY".into(), "".into())));
        assert_eq!(env_entry("=x"), None);
        assert_eq!(env_entry("novalue"), None);
        assert_eq!(env_entry(""), None);
    }

    #[test]
    fn answers() {
        assert_eq!(ok(json!({"a": 1})).to_string(), r#"{"ok":{"a":1}}"#);
        assert_eq!(
            error("forbidden", "no").to_string(),
            r#"{"error":{"code":"forbidden","message":"no"}}"#
        );
    }
}
