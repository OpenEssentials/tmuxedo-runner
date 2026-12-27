//! A hand edit of a managed settings file (docs/design/setup-profiles.md §7.2
//! "Drift", §9) against the real daemon: the file is put back and the machine
//! reports `managed.<cli>` drift.

#![cfg(unix)]

mod common;

use common::{options, start_holder, FakeGateway};
use serde_json::json;
use std::time::Duration;
use tmuxedo_runner::daemon;

const S: Duration = Duration::from_secs(20);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hand_edit_of_a_managed_file_is_put_back_and_reported_proof_setup_profiles_status() {
    let dir = common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let opts = options(dir.path(), &gw.url, holder);
    let state = opts.state_dir.clone();
    let _task = tokio::spawn(daemon::run(opts));
    let mut c = gw.accept(S).await.expect("runner dials out");
    c.hello(S).await;
    c.send(json!({"t": "profile", "v": 1, "hash": "3".repeat(64), "version": 1,
        "doc": {"v": 1, "env": {"NODE_OPTIONS": {"value": "--max-old-space-size=4096"}}},
        "locked": ["env.NODE_OPTIONS"]}))
        .await;
    c.text(S, |v| v["t"] == "profile_status" && v["state"] == "applied")
        .await;

    // Both at once: one drift check reports them (the next is 10 minutes on).
    let files = ["claude/managed-settings.json", "codex/managed_config.toml"].map(|f| state.join("managed").join(f));
    let written = files.clone().map(|f| std::fs::read_to_string(f).unwrap());
    for f in &files {
        std::fs::write(f, "edited by hand\n").unwrap();
    }
    let status = c.text(S, |v| v["t"] == "profile_status" && v["state"] == "drift").await;
    let entries: Vec<&str> = status["drift"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["entry"].as_str())
        .collect();
    assert_eq!(entries, ["managed.claude", "managed.codex"]);
    assert_eq!(files.map(|f| std::fs::read_to_string(f).unwrap()), written, "put back");
}
