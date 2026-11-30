//! Background sessions outside tmuxedo's panes (PLAN Phase 18, D-18):
//! `agent.background` lists what the CLI's own list command prints and
//! `agent.background_open` attaches one in a new tab. A fake `claude` stands
//! in for the CLI; no real agent runs.

// Unix: this suite drives the runner through Unix sockets, `sh` scripts and
// file modes; the Windows runner is checked by the unit tests that build there.
#![cfg(unix)]

mod common;

use common::H;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tmuxedo_runner::background::{parse_list, valid_id};

/// A fake `claude`: `agents --json` prints `list` (and records the call),
/// `attach <id>` prints a marker and waits, anything else fails.
fn fake_claude(dir: &Path, list: &str) -> PathBuf {
    let p = dir.join("fake-claude");
    let calls = dir.join("calls.log");
    std::fs::write(dir.join("list.json"), list).unwrap();
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{calls}'\ncase \"$1\" in\n  agents) cat '{list}' ;;\n  attach) echo \"ATTACHED-$2\"; sleep 30 ;;\n  *) exit 2 ;;\nesac\n",
            calls = calls.display(),
            list = dir.join("list.json").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

const LIST: &str = r#"[
  {"id":"0ef1a2b3","cwd":"/nowhere/at/all","kind":"background","startedAt":1792125368077,"sessionId":"5d0c6c8e-0000-4000-8000-000000000000","name":"fix the flaky test","state":"running","prompt":"never returned"},
  {"id":"9abcdef0","cwd":"/tmp","kind":"interactive","startedAt":1792125368000,"name":"a terminal elsewhere","state":"idle"},
  {"id":"--evil","kind":"background","state":"running"}
]"#;

#[test]
fn parse_keeps_background_sessions_and_known_fields_only() {
    let v = parse_list(LIST).unwrap();
    assert_eq!(
        v,
        vec![
            json!({"id": "0ef1a2b3", "cwd": "/nowhere/at/all", "startedAt": 1792125368077u64, "name": "fix the flaky test", "state": "running"})
        ]
    );
    assert_eq!(
        parse_list(r#"{"sessions":[{"id":"a1"}]}"#).unwrap(),
        vec![json!({"id": "a1"})]
    );
    assert_eq!(parse_list("[]").unwrap(), Vec::<serde_json::Value>::new());
    assert!(parse_list("Error: not signed in").is_none());
    assert!(valid_id("0ef1a2b3") && !valid_id("-x") && !valid_id("a b") && !valid_id("a;rm"));
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_and_opens_a_background_session_in_a_pane() {
    let fakes = common::tempdir();
    let cli = fake_claude(fakes.path(), LIST);
    let h = H::start_with(|o| {
        o.agent_cli.insert("claude".into(), cli.clone());
    })
    .await;

    // Opening before listing: only a listed session can be opened.
    let e = h
        .raw("agent.background_open", json!({"plugin": "claude", "id": "0ef1a2b3"}))
        .await;
    assert_eq!(e["error"]["code"], "session_not_found", "{e}");

    let r = h.raw("agent.background", json!({})).await;
    let r = &r["result"];
    assert_eq!(r["type"], "background_sessions", "{r}");
    assert_eq!(
        r["sessions"],
        json!([{"plugin": "claude", "id": "0ef1a2b3", "cwd": "/nowhere/at/all", "startedAt": 1792125368077u64, "name": "fix the flaky test", "state": "running"}])
    );
    assert!(r.get("errors").is_none(), "{r}");
    assert!(!r.to_string().contains("never returned"), "no prompt text");
    let calls = std::fs::read_to_string(fakes.path().join("calls.log")).unwrap();
    assert_eq!(calls.trim(), "agents --json");

    // Bad input never reaches argv.
    for (p, code) in [
        (json!({"plugin": "claude"}), "invalid_params"),
        (json!({"plugin": "claude", "id": "a;b"}), "invalid_params"),
        (json!({"plugin": "nope", "id": "0ef1a2b3"}), "plugin_not_found"),
        (json!({"plugin": "codex", "id": "0ef1a2b3"}), "not_supported"),
    ] {
        let e = h.raw("agent.background_open", p.clone()).await;
        assert_eq!(e["error"]["code"], code, "{p}: {e}");
    }

    let o = h
        .raw("agent.background_open", json!({"plugin": "claude", "id": "0ef1a2b3"}))
        .await;
    let o = &o["result"];
    assert_eq!(o["type"], "background_opened", "{o}");
    assert_eq!(o["existing"], false);
    let pane = o["pane_id"].as_str().unwrap().to_string();
    h.wait_text(&pane, "ATTACHED-0ef1a2b3").await;

    // The list now says where it is open; opening again focuses that pane.
    let r = h.raw("agent.background", json!({})).await;
    assert_eq!(r["result"]["sessions"][0]["paneId"], pane.as_str(), "{r}");
    let again = h
        .raw("agent.background_open", json!({"plugin": "claude", "id": "0ef1a2b3"}))
        .await;
    assert_eq!(again["result"]["pane_id"], pane.as_str());
    assert_eq!(again["result"]["existing"], true);

    // Its pane closed: no longer marked, and the next open makes a new one.
    h.raw("pane.close", json!({"pane_id": pane})).await;
    let r = h.raw("agent.background", json!({})).await;
    assert!(r["result"]["sessions"][0].get("paneId").is_none(), "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cli_that_fails_is_reported_and_a_missing_one_is_not() {
    let fakes = common::tempdir();
    let cli = fake_claude(fakes.path(), "Error: something went wrong");
    let h = H::start_with(|o| {
        o.agent_cli.insert("claude".into(), cli.clone());
    })
    .await;
    let r = h.raw("agent.background", json!({})).await;
    assert_eq!(r["result"]["sessions"], json!([]), "{r}");
    assert_eq!(
        r["result"]["errors"],
        json!([{"plugin": "claude", "error": "unreadable"}])
    );

    let missing = H::start_with(|o| {
        o.agent_cli.insert("claude".into(), fakes.path().join("no-such-cli"));
    })
    .await;
    let r = missing.raw("agent.background", json!({})).await;
    assert_eq!(
        r["result"],
        json!({"type": "background_sessions", "sessions": []}),
        "{r}"
    );
}
