//! A dropped value never leaves the runner (plan secret-drop-tests, item
//! leak-runner; docs/design/secret-drop.md §2 "Hold"). A sentinel is dropped
//! and used once through `secret exec --drop NAME -- sh -c 'echo ok'`; its
//! bytes, raw or base64 (standard and URL-safe, at every alignment), are in
//! none of: the bytes the runner wrote to the gateway socket (every message,
//! text and binary, including a pane attach), the pane's screen, scrollback
//! and its recording, the agent event log (event frames and the on-disk
//! outbox), and `secret list` (the socket method and the pane CLI).

use crate::common::{options, start_holder, FakeGateway, H};
use base64::Engine;
use serde_json::json;
use std::path::Path;
use std::time::Duration;
use tmuxedo_protocol::drop::drop_context;
use tmuxedo_runner::daemon;
use tmuxedo_runner::secrets::seal;

const BIN: &str = env!("CARGO_BIN_EXE_tmuxedo-runner");
const S: Duration = Duration::from_secs(20);
const NAME: &str = "LEAK_DROP";

/// The sentinel: a fixed, greppable head and a random tail.
fn sentinel() -> String {
    let mut b = [0u8; 12];
    getrandom::getrandom(&mut b).unwrap();
    format!("SENTINEL-7f3a-{}", hex::encode(b))
}

/// Every form of `v` to look for: the raw bytes, and its base64 in both
/// alphabets at each of the three byte alignments a base64 stream can put it
/// at (the whole 3-byte groups from offset 0, 1 and 2: one of them is aligned
/// wherever the value sits in a larger encoded payload).
fn forms(v: &str) -> Vec<(String, Vec<u8>)> {
    let b = v.as_bytes();
    let mut out = vec![("raw".to_string(), b.to_vec())];
    for s in 0..3 {
        let n = (b.len() - s) / 3 * 3;
        let chunk = &b[s..s + n];
        for (alpha, e) in [
            ("base64", base64::engine::general_purpose::STANDARD_NO_PAD),
            ("base64url", base64::engine::general_purpose::URL_SAFE_NO_PAD),
        ] {
            out.push((format!("{alpha}@{s}"), e.encode(chunk).into_bytes()));
        }
    }
    out
}

/// The form of `v` found in `hay`, if any.
fn found(hay: &[u8], forms: &[(String, Vec<u8>)]) -> Option<String> {
    forms
        .iter()
        .find(|(_, f)| hay.windows(f.len()).any(|w| w == f.as_slice()))
        .map(|(k, _)| k.clone())
}

fn assert_absent(what: &str, hay: &[u8], forms: &[(String, Vec<u8>)]) {
    if let Some(k) = found(hay, forms) {
        panic!(
            "the dropped value ({k}) is in {what}:\n{}",
            String::from_utf8_lossy(hay)
        );
    }
}

/// Every regular file under `dir` (FIFOs and sockets are skipped: reading a
/// drop's FIFO would be a use).
fn files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(t) = e.file_type() else { continue };
        if t.is_dir() {
            files(&e.path(), out);
        } else if t.is_file() {
            out.push(e.path());
        }
    }
}

#[test]
fn the_scan_finds_the_value_raw_and_base64_at_any_alignment_proof_secret_drop_tests_leak_runner() {
    let v = sentinel();
    let f = forms(&v);
    assert_eq!(found(format!("x{v}y").as_bytes(), &f).as_deref(), Some("raw"));
    for pre in ["", "a", "ab", "abc", "abcd"] {
        for e in [
            base64::engine::general_purpose::STANDARD,
            base64::engine::general_purpose::URL_SAFE_NO_PAD,
        ] {
            let enc = e.encode(format!("{pre}{v}{{\"t\":1}}"));
            assert!(found(enc.as_bytes(), &f).is_some(), "{pre:?} {enc}");
        }
    }
    assert!(found(b"SENTINEL-7f3a-nothing-here", &f).is_none());
}

// proof:secret-drop-tests/leak-runner
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_value_never_leaves_the_runner_proof_secret_drop_tests_leak_runner() {
    let value = sentinel();
    let f = forms(&value);
    let dir = crate::common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder);
    let sock = o.runner_socket.clone();
    let state = o.state_dir.clone();
    let recordings = o.recordings_dir.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    c.hello(S).await;
    let key = c.text_t(S, "secret_key").await["publicKey"]
        .as_str()
        .unwrap()
        .to_string();
    let h = H::attach_to(&sock).await;
    h.wait_alive("w1:p1").await;
    // A viewer is on the pane: its output streams over the socket too.
    c.send(json!({"t": "attach", "req": 7, "paneId": "w1:p1"})).await;
    let run = |cmd: String| json!({"pane_id": "w1:p1", "text": cmd + "\n"});

    // Web's `secret.drop`, once: the only place the value is, sealed.
    let id = "d_leaktest0001";
    let p = json!({"v": 1, "name": NAME, "value": value, "target": {"pane": "w1:p1"}, "uses": "once",
        "ttl_s": 300, "modes": ["exec"], "programs": []});
    let sealed = seal::seal(&key, p.to_string().as_bytes(), &drop_context("m1", id)).unwrap();
    c.send(json!({"t": "req", "id": "g1", "method": "secret.drop", "params": {
        "id": id, "name": NAME, "target": {"pane": "w1:p1"}, "uses": "once", "ttl_s": 300,
        "modes": ["exec"], "programs": [], "sealed": sealed}}))
        .await;
    let r = c.res("g1").await;
    assert!(r["result"]["expiresAt"].as_u64().is_some(), "{r}");

    // `secret list` while it is held: the socket method and the pane CLI.
    // (secret.list is a local CLI method, not in the runner API schema: raw.)
    let listed = h.raw("secret.list", json!({})).await;
    assert_eq!(listed["result"]["drops"][0]["name"], NAME, "{listed}");
    assert_absent("secret.list", listed.to_string().as_bytes(), &f);
    h.ok(
        "pane.send_text",
        run(format!("'{BIN}' cli secret list; echo EXIT-L=$?")),
    )
    .await;
    let t = h.wait_text("w1:p1", "EXIT-L=0").await;
    assert!(t.contains(NAME), "{t}");

    // Used once, as an agent would.
    h.ok(
        "pane.send_text",
        run(format!(
            "'{BIN}' cli secret exec --drop {NAME} -- sh -c 'echo ok'; echo EXIT-U=$?"
        )),
    )
    .await;
    let t = h.wait_text("w1:p1", "EXIT-U=0").await;
    assert!(t.contains("\nok"), "{t}");
    let end = c.text(S, |v| v["t"] == "drop_ended" && v["id"] == id).await;
    assert_eq!(
        (end["reason"].as_str(), end["uses"].as_u64()),
        (Some("used"), Some(1)),
        "{end}"
    );

    // The pane is an agent's: its events go to the gateway and the outbox
    // (left unacknowledged, so they stay on disk to be read).
    for state in ["working", "blocked"] {
        h.ok(
            "pane.report_agent",
            json!({"pane_id": "w1:p1", "source": "test", "agent": "claude", "state": state}),
        )
        .await;
    }
    c.text(S, |v| v["t"] == "event" && v["type"] == "blocked").await;

    // `secret list` after the use, and an end marker for the stream.
    let after = h.raw("secret.list", json!({})).await;
    assert_absent("secret.list after the use", after.to_string().as_bytes(), &f);
    h.ok(
        "pane.send_text",
        run(format!("'{BIN}' cli secret list; echo LEAK-END-$((6*7))")),
    )
    .await;
    h.wait_text("w1:p1", "LEAK-END-42").await;
    c.output_until(0, "LEAK-END-42", S).await;
    c.drain(Duration::from_millis(500)).await;

    // 1. The socket: every byte the runner wrote to the gateway.
    assert!(c.wire.len() > 5, "frames were captured: {}", c.wire.len());
    for (i, m) in c.wire.iter().enumerate() {
        assert_absent(&format!("gateway message {i}"), m, &f);
    }
    let wire: Vec<u8> = c.wire.concat();
    assert_absent("the gateway stream", &wire, &f);
    assert!(
        String::from_utf8_lossy(&wire).contains("EXIT-U=0"),
        "the pane output was on the socket"
    );

    // 2. The pane: screen, scrollback (wrapped and not), and the recording.
    for source in ["visible", "recent", "recent_unwrapped"] {
        let r = h
            .ok(
                "pane.read",
                json!({"pane_id": "w1:p1", "source": source, "lines": 5000}),
            )
            .await;
        let text = r["read"]["text"].as_str().unwrap_or_default();
        assert!(text.contains("LEAK-END-42"), "{source}: {text}");
        assert_absent(&format!("pane.read {source}"), text.as_bytes(), &f);
    }

    // 3. The agent event log: the event frames (in the wire above) and the outbox.
    let outbox = std::fs::read(state.join("events.jsonl")).unwrap_or_default();
    assert!(
        String::from_utf8_lossy(&outbox).contains("blocked"),
        "the outbox holds the agent's events"
    );
    assert_absent("the event outbox", &outbox, &f);

    // And nothing the runner wrote to disk holds it (state, recordings).
    let mut on_disk = vec![];
    files(&state, &mut on_disk);
    files(&recordings, &mut on_disk);
    for p in &on_disk {
        let b = std::fs::read(p).unwrap_or_default();
        assert_absent(&p.display().to_string(), &b, &f);
    }
    task.abort();
}
