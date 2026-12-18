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

// ---- agent-events/tests: each status event, read from the recorded session ----

fn emitted(lines: &[Value]) -> Vec<(String, Value)> {
    let mut t = TState::default();
    let mut out = Vec::new();
    for v in lines {
        for e in t.line(v, &|_| false) {
            out.push((e.body.kind().to_string(), serde_json::to_value(&e.body).unwrap()));
        }
    }
    out
}

#[test]
fn the_recorded_session_gives_each_status_event_proof_agent_events_tests() {
    // proof:agent-events/tests
    let got = emitted(&lines());
    let of = |k: &str| got.iter().filter(|(n, _)| n == k).map(|(_, v)| v).collect::<Vec<_>>();
    // limits: the 7-day window, in percent, whole set each time it changes.
    let lim = of("agent.limits");
    assert!(!lim.is_empty());
    assert_eq!(lim[0]["windows"]["seven_day"]["usedPct"], 25.0);
    assert!(lim[0]["windows"]["seven_day"]["resetsAt"].as_u64().unwrap() > 1_000_000_000_000);
    // ready: the failed MCP server is reported.
    let ready = of("agent.ready");
    assert!(!ready.is_empty());
    assert!(serde_json::to_string(ready[0]).unwrap().contains("broken"));
    // progress: the 30 s heartbeat, in ms, never more than one for the one call.
    let prog = of("tool.progress");
    assert_eq!(prog.len(), 1);
    assert_eq!(prog[0]["tool"], "Bash");
    assert!(prog[0]["elapsedMs"].as_u64().unwrap() >= 1000);
    // context: from the stream's usage, and ephemeral.
    assert!(!of("agent.context").is_empty());
    // turn usage rides on turn.done.
    let done = of("turn.done");
    assert!(!done.is_empty());
    assert!(done.iter().any(|d| d["usage"].is_object()));
    // retries and the failed hook are counted/said, not unknown.
    assert!(got.iter().all(|(n, v)| n != "notice" || v["code"] != "unknown_event"));
    assert!(got.iter().any(|(n, v)| n == "notice" && v["code"] == "hook_failed"));
}

#[test]
fn heartbeats_in_the_recording_are_throttled_proof_agent_events_tests() {
    // proof:agent-events/tests
    let hb = lines().into_iter().find(|v| v["type"] == "tool_progress").unwrap();
    let all = lines();
    let mut t = TState::default();
    let mut n = 0;
    for v in &all {
        let before = t.line(v, &|_| false);
        n += before.iter().filter(|e| e.body.kind() == "tool.progress").count();
        if v == &hb {
            // The same heartbeat again at once: throttled.
            assert!(t.line(v, &|_| false).iter().all(|e| e.body.kind() != "tool.progress"));
        }
    }
    assert_eq!(n, 1);
}

#[test]
fn lines_with_fields_removed_give_less_never_a_failure_proof_agent_events_tests() {
    // proof:agent-events/tests
    let strip = |v: &Value, keep: &[&str]| -> Value {
        let mut v = v.clone();
        if let Some(m) = v.as_object_mut() {
            m.retain(|k, _| keep.contains(&k.as_str()));
        }
        v
    };
    for line in lines() {
        // Keep only the type/subtype: every field the parsers read is now missing.
        let bare = strip(&line, &["type", "subtype"]);
        let mut t = TState::default();
        let e = t.line(&bare, &|_| false);
        for x in &e {
            if let ChatBody::Notice { code, .. } = &x.body {
                assert_ne!(code, "unknown_event", "{}", kind(&line));
            }
            let j = serde_json::to_value(&x.body).unwrap();
            assert!(j.get("type").is_some());
        }
        // Nested objects emptied too.
        let mut hollow = line.clone();
        if let Some(m) = hollow.as_object_mut() {
            for (k, x) in m.iter_mut() {
                if k != "type" && k != "subtype" && x.is_object() {
                    *x = serde_json::json!({});
                }
            }
        }
        let _ = TState::default().line(&hollow, &|_| false);
    }
    // A limits line with no windows, no utilization: nothing, not a panic.
    let mut t = TState::default();
    let e = t.line(
        &serde_json::json!({"type":"rate_limit_event","rate_limit_info":{}}),
        &|_| false,
    );
    assert!(e.iter().all(|x| x.body.kind() != "agent.limits"));
}

#[test]
fn another_clis_parsers_give_none_of_them_and_do_not_break_proof_agent_events_tests() {
    // proof:agent-events/tests
    use tmuxedo_runner::chat::{acp::AState, codex::CState};
    let status = ["agent.limits", "agent.ready", "tool.progress", "agent.context"];
    let mut c = CState::default();
    let mut a = AState::default();
    for v in lines() {
        for e in c.line(&v).emits.iter().chain(a.line(&v).emits.iter()) {
            assert!(!status.contains(&e.body.kind()), "{}", e.body.kind());
        }
    }
}

#[test]
fn no_consumer_name_in_the_code_or_docs_proof_agent_events_tests() {
    // proof:agent-events/tests
    use std::path::Path;
    fn walk(dir: &Path, hits: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            let name = p.file_name().unwrap().to_string_lossy().to_string();
            if p.is_dir() {
                if !matches!(name.as_str(), "target" | "node_modules" | ".git" | "fixtures") {
                    walk(&p, hits);
                }
            } else if p.extension().is_some_and(|x| x == "rs") && !name.ends_with("_fixture.rs") {
                let text = std::fs::read_to_string(&p).unwrap_or_default().to_lowercase();
                for w in ["otev", "claude-code-usage"] {
                    if text.contains(w) {
                        hits.push(format!("{}: {w}", p.display()));
                    }
                }
            }
        }
    }
    let mut hits = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut hits);
    walk(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../protocol/src"),
        &mut hits,
    );
    // The docs section is guarded by web/tests/agent-events-doc.test.ts; check the doc text too.
    let doc = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../docs/protocol.md"))
        .unwrap_or_default()
        .to_lowercase();
    for w in ["otev", "claude-code-usage"] {
        if doc.contains(w) {
            hits.push(format!("docs/protocol.md: {w}"));
        }
    }
    assert!(hits.is_empty(), "{hits:?}");
}
