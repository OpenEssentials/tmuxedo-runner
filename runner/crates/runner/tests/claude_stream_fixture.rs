//! The recorded Claude stream-json session (`tests/fixtures/claude-stream`,
//! plan agent-events) still covers every event the parser work depends on,
//! and the chat translator reads all of it without an `unknown_event`.

use serde_json::Value;
use tmuxedo_protocol::chat::ChatBody;
use tmuxedo_runner::chat::claude::TState;

const FIXTURE: &str = include_str!("fixtures/claude-stream/session.ndjson");

fn lines() -> Vec<Value> {
    FIXTURE
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("fixture line is JSON"))
        .collect()
}

fn kind(v: &Value) -> String {
    match v.get("subtype").and_then(Value::as_str) {
        Some(s) => format!("{}/{}", v["type"].as_str().unwrap_or(""), s),
        None => v["type"].as_str().unwrap_or("").to_string(),
    }
}

#[test]
fn recorded_session_covers_the_capture_list_proof_agent_events_capture() {
    // proof:agent-events/capture
    let all = lines();
    let has = |k: &str| all.iter().any(|v| kind(v) == k);
    assert_eq!(kind(&all[0]), "system/init");
    assert_eq!(all.last().map(kind).as_deref(), Some("result/success"));
    for k in [
        "system/api_retry",
        "tool_progress",
        "system/compact_boundary",
        "system/hook_response",
        "system/task_started",
        "system/task_progress",
        "rate_limit_event",
        "stream_event",
    ] {
        assert!(has(k), "fixture lacks {k}");
    }
    // The hook really failed.
    assert!(all
        .iter()
        .any(|v| kind(v) == "system/hook_response" && v["exit_code"] == 1));
    // A helper agent ran, and its lines carry the Agent call as parent.
    assert!(all.iter().any(|v| v["task_type"] == "local_agent"));
    assert!(all
        .iter()
        .any(|v| kind(v) == "assistant" && v["parent_tool_use_id"].is_string()));
    // The 7-day window is reported (no 5-hour one on this account; see README).
    assert!(all.iter().any(|v| v["rate_limit_info"]["rateLimitType"] == "seven_day"
        && v["rate_limit_info"]["unifiedWindows"]["seven_day"]["utilization"].is_number()));
    // MCP status: the fixture's broken server shows as failed.
    assert_eq!(all[0]["mcp_servers"][0]["status"], "failed");
}

#[test]
fn translator_reads_the_recorded_session_proof_agent_events_capture() {
    let mut t = TState::default();
    let mut hooks = Vec::new();
    for v in lines() {
        for e in t.line(&v, &|_| false) {
            if let ChatBody::Notice { code, native, text } = &e.body {
                assert_ne!(code, "unknown_event", "translator can't show {native:?}");
                if code == "hook_failed" {
                    hooks.push(text.clone());
                }
            }
        }
    }
    // The recorded hook failure names the hook and its first error line (agent-events/system-other).
    assert!(!hooks.is_empty(), "no hook_failed notice");
    assert!(hooks
        .iter()
        .all(|h| h == "The PostToolUse hook PostToolUse:Bash failed: fixture hook: lint failed"));
}

/// The fixture is published with the runner (scripts/oss/export.sh), so it must pass the export
/// gate: no raw API message id (gitleaks reads them as generic API keys), and the scrubber that
/// wrote it names no operator host (those come from SCRUB_PRIVATE_PATTERNS at run time).
#[test]
fn fixture_passes_the_export_gate_proof_public_audit_fix_scrub_fixture() {
    // proof:public-audit-fix/scrub-fixture
    fn ids(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    match x.as_str() {
                        Some(s) if k == "api_message_id" => out.push(s.to_string()),
                        _ => ids(x, out),
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|x| ids(x, out)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    lines().iter().for_each(|v| ids(v, &mut found));
    assert!(!found.is_empty(), "the fixture records api_message_id");
    for id in &found {
        let n = id
            .strip_prefix("msg_scrubbed_")
            .unwrap_or_else(|| panic!("unscrubbed api_message_id {id:?}"));
        assert!(n.parse::<u32>().is_ok(), "placeholder {id:?}");
    }
    let scrub = include_str!("fixtures/claude-stream/scrub.py");
    let bad = scrub
        .lines()
        .find(|l| l.trim_start().starts_with("GENERIC = "))
        .expect("GENERIC patterns");
    assert!(
        !bad.contains('@') || bad.contains("r\"claude@\""),
        "operator patterns belong in SCRUB_PRIVATE_PATTERNS: {bad}"
    );
    assert!(scrub.contains("SCRUB_PRIVATE_PATTERNS"));
}
