//! The daemon loop sleeps while nothing is due (docs/design/runner-perf-gate.md): its
//! coalescing tick is armed for the earliest deadline, not every 10 ms. The
//! counts come from `tmuxedo_runner::perf` (this test binary runs one daemon).
//! The perf gate (crates/perf) measures the same across fuller scenarios.

#![cfg(unix)]

mod common;

use common::H;
use serde_json::json;
use std::time::Duration;
use tmuxedo_runner::perf;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_idle_daemon_does_not_tick_every_10_ms() {
    let h = H::start().await;
    h.ok("pane.split", json!({"target_pane_id": "w1:p1", "direction": "right"}))
        .await;
    h.ok("pane.split", json!({"target_pane_id": "w1:p1", "direction": "down"}))
        .await;
    // Start-up settles (first detection, prompts drawn).
    tokio::time::sleep(Duration::from_secs(1)).await;
    let a = perf::snapshot();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let d = perf::snapshot().since(&a);
    // A 10 ms interval is ~300 ticks here; detection's 400 ms cadence is ~8.
    assert!(
        d.ticks <= 30,
        "{} ticks in 3 s of idle: something re-arms the 10 ms tick",
        d.ticks
    );
    assert!(
        (3..=10).contains(&d.detects),
        "detection keeps its 400 ms cadence while idle: {} rounds in 3 s",
        d.detects
    );
    // Output still flushes promptly: typed text echoes.
    h.ok(
        "pane.send_text",
        json!({"pane_id": "w1:p1", "text": "echo tick-$((6*7))\n"}),
    )
    .await;
    h.wait_text("w1:p1", "tick-42").await;
}
