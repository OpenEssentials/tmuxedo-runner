//! The local OTLP receiver end to end (docs/design/multi-agent-workflows.md
//! §4.4): synthetic OTLP/HTTP JSON posted to a real daemon, never a real agent
//! CLI. Its token is required, points go to the pane whose agent session they
//! name, the generated settings point Claude at it while AI usage is on, and a
//! run's API-key spend reaching its cap stops the run.

// Unix: this suite drives the runner through Unix sockets, `sh` scripts and
// file modes; the Windows runner is checked by the unit tests that build there.
#![cfg(unix)]

mod common;

use common::{options, start_holder, FakeGateway, H};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tmuxedo_runner::daemon;

const S: Duration = Duration::from_secs(40);

/// The scripted Claude on PATH, and an API key: this binary's agents are pay per use.
fn fake_env() -> &'static PathBuf {
    static D: OnceLock<PathBuf> = OnceLock::new();
    D.get_or_init(|| {
        common::hermetic_disk();
        let d = std::env::temp_dir().join(format!("tmuxedo-otlp-{}", std::process::id()));
        let (bin, home) = (d.join("bin"), d.join("home"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workflow-fakes/fake-claude");
        std::fs::copy(&script, bin.join("claude")).unwrap();
        std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: set once, before this test binary starts a daemon.
        unsafe {
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin.display()));
            std::env::set_var("HOME", &home);
            std::env::set_var("FAKE_HOOKS", "1");
            std::env::set_var("ANTHROPIC_API_KEY", "sk-test-not-a-key");
            std::env::remove_var("CLAUDE_CONFIG_DIR");
            for k in [
                "CLAUDE_CODE_ENABLE_TELEMETRY",
                "OTEL_METRICS_EXPORTER",
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
                "TMUXEDO_OTLP",
            ] {
                std::env::remove_var(k);
            }
        }
        home
    })
}

/// What Claude Code sends for one session (delta counters).
fn export(session: &str, cost: f64, tokens: u64) -> String {
    let attr = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
    json!({"resourceMetrics": [{
        "resource": {"attributes": [attr("service.name", "claude-code")]},
        "scopeMetrics": [{"metrics": [
            {"name": "claude_code.cost.usage", "sum": {"aggregationTemporality": 1, "isMonotonic": true,
                "dataPoints": [{"attributes": [attr("session.id", session)], "asDouble": cost}]}},
            {"name": "claude_code.token.usage", "sum": {"aggregationTemporality": 1, "isMonotonic": true,
                "dataPoints": [
                    {"attributes": [attr("session.id", session), attr("type", "input")], "asInt": (tokens / 2).to_string()},
                    {"attributes": [attr("session.id", session), attr("type", "output")], "asInt": (tokens - tokens / 2).to_string()}
                ]}}
        ]}]
    }]})
    .to_string()
}

struct Receiver {
    port: u16,
    token: String,
}

fn receiver(state: &Path) -> Receiver {
    let end = Instant::now() + common::patience(S);
    loop {
        if let Some(v) = std::fs::read(state.join("otlp.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        {
            return Receiver {
                port: v["port"].as_u64().unwrap() as u16,
                token: v["token"].as_str().unwrap().to_string(),
            };
        }
        assert!(Instant::now() < end, "the receiver never said where it is");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// POST an export; the status code.
async fn post(r: &Receiver, token: Option<&str>, body: String) -> u16 {
    let port = r.port;
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "POST /v1/metrics HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out.split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0)
    })
    .await
    .unwrap()
}

async fn metered(h: &H, key: &str, id: &str) -> Option<Value> {
    let l = h.ok("usage.list", json!({})).await;
    l["metered"].as_array()?.iter().find(|m| m[key] == id).cloned()
}

async fn usage_on(c: &mut common::Conn) {
    c.send(json!({"t": "welcome", "machineId": "m1", "userId": "u1", "lastEventSeq": 0, "features": ["ui", "needs", "runs"]}))
        .await;
    c.send(json!({"t": "config", "plugins": [{"id": "claude", "settings": {"usage": {"enabled": true}}}]}))
        .await;
}

/// The generated Claude settings, once they carry the receiver.
fn settings_env(state: &Path) -> Value {
    let end = Instant::now() + common::patience(S);
    loop {
        let v: Value = std::fs::read(state.join("claude-settings.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null);
        if v["env"].is_object() {
            return v["env"].clone();
        }
        assert!(Instant::now() < end, "the settings never named the receiver: {v}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_receiver_wants_its_token_and_credits_the_session_s_pane() {
    fake_env();
    let dir = common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder);
    let state = o.state_dir.clone();
    let sock = o.runner_socket.clone();
    let _task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.unwrap();
    c.text_t(S, "hello").await;
    usage_on(&mut c).await;
    let h = H::attach_to(&sock).await;
    let r = receiver(&state);

    // AI usage on: Claude's settings send its metrics here, as JSON, with the token; owner-only.
    let env = settings_env(&state);
    assert_eq!(
        env["OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"],
        format!("http://127.0.0.1:{}/v1/metrics", r.port)
    );
    assert_eq!(
        env["OTEL_EXPORTER_OTLP_HEADERS"],
        format!("Authorization=Bearer {}", r.token)
    );
    assert_eq!(env["OTEL_EXPORTER_OTLP_METRICS_PROTOCOL"], "http/json");
    let mode = std::fs::metadata(state.join("claude-settings.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    // The pane's agent says which session it is.
    h.raw(
        "hook.event",
        json!({"paneId": "w1:p1", "plugin": "claude", "event": {"hook_event_name": "SessionStart", "session_id": "s-otlp-1"}}),
    )
    .await;

    // No token, a wrong one: refused, nothing counted.
    assert_eq!(post(&r, None, export("s-otlp-1", 9.0, 9)).await, 401);
    assert_eq!(post(&r, Some(&"0".repeat(64)), export("s-otlp-1", 9.0, 9)).await, 401);
    // Somebody else's session: taken, but nobody's.
    assert_eq!(post(&r, Some(&r.token), export("s-unknown", 5.0, 5)).await, 200);
    // The session's: on its pane, added up.
    let mut seen = None;
    for _ in 0..100 {
        assert_eq!(post(&r, Some(&r.token), export("s-otlp-1", 0.125, 1000)).await, 200);
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(m) = metered(&h, "paneId", "w1:p1").await {
            seen = Some(m);
            break;
        }
    }
    let first = seen.expect("the pane's usage");
    assert_eq!(first["plugin"], "claude");
    assert_eq!(first["metered"], true, "ANTHROPIC_API_KEY: pay per use");
    assert_eq!(first["estimate"], true);
    let n = first["tokens"].as_u64().unwrap();
    assert!(n >= 1000 && n % 1000 == 0, "{first}");
    assert_eq!(post(&r, Some(&r.token), export("s-otlp-1", 0.125, 1000)).await, 200);
    let end = Instant::now() + common::patience(S);
    loop {
        let m = metered(&h, "paneId", "w1:p1").await.unwrap();
        if m["tokens"].as_u64() == Some(n + 1000) {
            let cost = m["costUsd"].as_f64().unwrap();
            assert!((cost - (n / 1000 + 1) as f64 * 0.125).abs() < 1e-9, "{m}");
            break;
        }
        assert!(Instant::now() < end, "{m}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let all = h.ok("usage.list", json!({})).await;
    assert_eq!(
        all["metered"].as_array().unwrap().len(),
        1,
        "the unknown session went nowhere: {all}"
    );
    assert!(!all.to_string().contains("s-otlp-1"), "no session id leaves the runner");
}

const CAPPED: &str = r#"
schema = 1
name = "Capped"
spend_cap_usd = 1.5

[[step]]
id = "build"
agent = { plugin = "claude" }
prompt = "busy"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_stops_when_its_api_key_spend_reaches_the_cap() {
    fake_env();
    let dir = common::tempdir();
    let holder = start_holder(dir.path());
    let gw = Box::leak(Box::new(FakeGateway::start().await));
    let o = options(dir.path(), &gw.url, holder);
    let state = o.state_dir.clone();
    let sock = o.runner_socket.clone();
    let _task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.unwrap();
    c.hello(S).await;
    usage_on(&mut c).await;
    let h = H::attach_to(&sock).await;
    let r = receiver(&state);
    settings_env(&state);
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    // The start's cap is checked; the team's applies when the start names none.
    let bad = h
        .raw(
            "workflow.start",
            json!({"text": CAPPED, "cwd": work.display().to_string(), "spend_cap_usd": -1}),
        )
        .await;
    assert_eq!(bad["error"]["code"], "invalid_params", "{bad}");
    let started = h
        .ok(
            "workflow.start",
            json!({"text": CAPPED, "cwd": work.display().to_string()}),
        )
        .await;
    let id = started["run"]["id"].as_str().unwrap().to_string();
    assert_eq!(started["run"]["spendCapUsd"], json!(1.5));

    // The agent works; its session is the one its hook names.
    let end = Instant::now() + common::patience(S);
    let pane = loop {
        let run = h.ok("workflow.get", json!({"run_id": id})).await["run"].clone();
        let b = &run["nodes"][0]["branches"][0];
        if b["phase"] == "working" {
            break b["paneId"].as_str().unwrap().to_string();
        }
        assert!(Instant::now() < end, "{run:#}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // The fake agent's own SessionStart names its session; a session set here
    // instead would be replaced when that hook lands after it.
    let end = Instant::now() + common::patience(S);
    let session = loop {
        let info = h.ok("pane.get", json!({"pane_id": pane})).await;
        if let Some(sid) = info["pane"]["agent_session"]["value"].as_str() {
            break sid.to_string();
        }
        assert!(Instant::now() < end, "{info:#}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // Below the cap: counted on the branch, the run goes on.
    assert_eq!(post(&r, Some(&r.token), export(&session, 1.0, 400)).await, 200);
    let end = Instant::now() + common::patience(S);
    loop {
        let run = h.ok("workflow.get", json!({"run_id": id})).await["run"].clone();
        let u = &run["nodes"][0]["branches"][0]["usage"];
        if u["tokens"] == 400 {
            assert_eq!(u["costUsd"], 1.0);
            assert_eq!(u["metered"], true);
            assert_eq!(run["status"], "running", "{run:#}");
            break;
        }
        assert!(Instant::now() < end, "{run:#}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let listed = h.ok("workflow.list", json!({})).await;
    assert!(listed.to_string().contains("\"spendCapUsd\":1.5"), "{listed}");

    // Crossing it stops the run, with the reason, and the agent is interrupted.
    assert_eq!(post(&r, Some(&r.token), export(&session, 0.75, 100)).await, 200);
    let end = Instant::now() + common::patience(S);
    let run = loop {
        let run = h.ok("workflow.get", json!({"run_id": id})).await["run"].clone();
        if run["status"] != "running" {
            break run;
        }
        assert!(Instant::now() < end, "{run:#}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(run["status"], "failed", "{run:#}");
    assert_eq!(run["reason"], "spend_cap");
    assert_eq!(run["nodes"][0]["branches"][0]["phase"], "cancelled");
    assert_eq!(run["nodes"][0]["branches"][0]["usage"]["costUsd"], 1.75);
}
