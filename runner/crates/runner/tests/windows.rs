//! The runner on Windows, end to end (docs/design/windows.md §19.11): a real
//! holder (ConPTY panes) on a test pipe, the daemon, and a fake gateway.
//! The Windows forms of what `fs.rs` and `secrets/delivery.rs` check on
//! Unix: panes come up and run what is typed; `fs` is not advertised until
//! the jail suite passes here (§7); `secret exec` runs an allowed program
//! with the value in its environment, masked in the pane, refuses the rest,
//! and refuses a caller outside every pane.
//!
//! Written and cross-checked on Linux; it runs on a Windows machine or
//! `windows-latest` (§19.4).
#![cfg(windows)]

mod common;

use common::{options, start_holder, Conn, FakeGateway, H};
use serde_json::{json, Value};
use std::time::Duration;
use tmuxedo_runner::daemon;
use tmuxedo_runner::secrets::seal;

const S: Duration = Duration::from_secs(30);
const BIN: &str = env!("CARGO_BIN_EXE_tmuxedo-runner");

fn fake(prefix: &str) -> String {
    let mut b = [0u8; 12];
    getrandom::getrandom(&mut b).unwrap();
    format!("{prefix}-{}", hex::encode(b))
}

/// Answer the next `secret_req` with `values` (sealed as web does).
async fn answer(c: &mut Conn, key: &str, values: Value) -> Value {
    let req = c.text(S, |v| v["t"] == "secret_req").await;
    let id = req["id"].as_str().unwrap().to_string();
    let versions: serde_json::Map<String, Value> = values
        .as_object()
        .unwrap()
        .keys()
        .map(|k| (k.clone(), json!(1)))
        .collect();
    let plain = json!({"values": values, "versions": versions}).to_string();
    let sealed = seal::seal(key, plain.as_bytes(), &seal::answer_context("m1", &id)).unwrap();
    c.send(json!({"t":"secret_res","id": id,"result":{"sealed": sealed,"missing":[],"denied":[]}}))
        .await;
    req
}

/// Wait until a file the runner writes holds `needle`.
async fn wait_file_has(path: &std::path::Path, needle: &str) {
    let until = std::time::Instant::now() + common::patience(S);
    loop {
        if std::fs::read_to_string(path).is_ok_and(|s| s.contains(needle)) {
            return;
        }
        assert!(
            std::time::Instant::now() < until,
            "{} never held {needle:?}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pane_runs_what_is_typed_and_fs_waits_for_the_jail_suite() {
    let dir = common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder);
    let sock = o.runner_socket.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    let hello = c.hello(S).await;
    let features = hello["runner"]["features"].as_array().expect("features").clone();
    assert!(
        !features.iter().any(|x| x == "fs"),
        "fs is not advertised on Windows yet: {hello}"
    );
    let h = H::attach_to(&sock).await;
    // %OS% is expanded by the pane's cmd.exe, so the line as typed does not match.
    h.ok(
        "pane.send_text",
        json!({"pane_id": "w1:p1", "text": "echo READY-%OS%\r"}),
    )
    .await;
    h.wait_text("w1:p1", "READY-Windows_NT").await;
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secret_exec_runs_allowed_programs_with_the_value_and_refuses_the_rest() {
    let token = fake("fake-token");
    let dir = common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder);
    let sock = o.runner_socket.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    c.hello(S).await;
    let reg = c.text(S, |v| v["t"] == "secret_key").await;
    let key = reg["publicKey"].as_str().unwrap().to_string();
    // `cmd` names cmd.exe (the extension may be left out on Windows).
    c.send(json!({"t":"secrets","policy":{"names":[
        {"name":"FAKE_TOKEN","bindings":[{"kind":"exec","programs":["cmd"]}]}
    ],"offlineCache":false}}))
        .await;
    wait_file_has(&dir.path().join("state").join("claude-settings.json"), "PreToolUse").await;
    let h = H::attach_to(&sock).await;
    let typed = |line: String| json!({"pane_id": "w1:p1", "text": line + "\r"});

    // An allowed program gets the value in its environment; `!…!` is left
    // alone by the pane's cmd.exe (delayed expansion off) and expanded by the
    // program's (`/v:on`). The pane shows it masked.
    h.ok(
        "pane.send_text",
        typed(format!(
            "\"{BIN}\" cli secret exec FAKE_TOKEN -- cmd /d /v:on /c \"echo VALUE=!FAKE_TOKEN!& exit /b 3\""
        )),
    )
    .await;
    let req = answer(&mut c, &key, json!({"FAKE_TOKEN": token})).await;
    assert_eq!(req["names"], json!(["FAKE_TOKEN"]));
    assert_eq!(req["purpose"]["kind"], "exec");
    let program = req["purpose"]["program"].as_str().unwrap().to_ascii_lowercase();
    assert!(
        program.ends_with(r"\cmd.exe") && !program.starts_with(r"\\?\"),
        "{program}"
    );
    assert_eq!(req["purpose"]["paneId"], "w1:p1");
    let t = h.wait_text("w1:p1", "VALUE=").await;
    // Its exit code is the CLI's.
    h.ok("pane.send_text", typed("echo EXIT-A=%ERRORLEVEL%".into())).await;
    let t2 = h.wait_text("w1:p1", "EXIT-A=3").await;
    for t in [&t, &t2] {
        assert!(!t.contains(&token), "the printed value is masked");
    }
    assert!(
        t2.contains(&"*".repeat(token.len())),
        "printed, same length, masked: {t2}"
    );

    // A program that is not allowed is refused before web is asked.
    h.ok(
        "pane.send_text",
        typed(format!("\"{BIN}\" cli secret exec FAKE_TOKEN -- where.exe where")),
    )
    .await;
    h.wait_text("w1:p1", "not_allowed").await;
    h.ok("pane.send_text", typed("echo EXIT-B=%ERRORLEVEL%".into())).await;
    h.wait_text("w1:p1", "EXIT-B=126").await;

    // Outside a pane: refused.
    let out = std::process::Command::new(BIN)
        .args([
            "cli",
            "secret",
            "exec",
            "FAKE_TOKEN",
            "--",
            "cmd",
            "/d",
            "/c",
            "set FAKE_TOKEN",
        ])
        .env("TMUXEDO_SOCKET_PATH", &sock)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("forbidden"), "{out:?}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&token));

    // What the gateway saw: never the value.
    c.drain(Duration::from_millis(300)).await;
    for v in c.texts.iter() {
        assert!(
            !v.to_string().contains(&token),
            "a text frame held the value: {}",
            v["t"]
        );
    }
    task.abort();
}
