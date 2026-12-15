//! Secret drop on the runner (docs/design/secret-drop.md §2 "Hold", §4.1, §6;
//! docs/protocol.md "Secret drop"): a `drop` frame is opened with the runner's
//! key, masked before it is acknowledged, refused loudly when it carries a
//! field this runner does not know, ended on revoke, and its mask copy from
//! web masks after a restart. The value never appears in a frame the runner
//! sends.

use crate::common::{options, start_holder, FakeGateway, H};
use serde_json::{json, Value};
use std::time::Duration;
use tmuxedo_protocol::drop::{
    drop_context, drop_mask_context, FEATURE_SECRET_DROP, FEATURE_SECRET_DROP_FILE, FEATURE_SECRET_DROP_NOTE,
};
use tmuxedo_runner::daemon;
use tmuxedo_runner::secrets::seal;

const BIN: &str = env!("CARGO_BIN_EXE_tmuxedo-runner");

const S: Duration = Duration::from_secs(20);

fn fake(prefix: &str) -> String {
    let mut b = [0u8; 12];
    getrandom::getrandom(&mut b).unwrap();
    format!("{prefix}-{}", hex::encode(b))
}

fn plain(name: &str, value: &str, pane: &str, ttl: u64) -> String {
    json!({"v": 1, "name": name, "value": value, "target": {"pane": pane}, "uses": "until_expiry",
        "ttl_s": ttl, "modes": ["exec"], "programs": []})
    .to_string()
}

fn frame(key: &str, id: &str, name: &str, value: &str, pane: &str) -> Value {
    let sealed = seal::seal(key, plain(name, value, pane, 300).as_bytes(), &drop_context("m1", id)).unwrap();
    json!({"t": "drop", "id": id, "name": name, "target": {"kind": "pane", "id": pane}, "ttlSec": 300,
        "uses": "until_expiry", "modes": ["exec"], "programs": [], "sealed": sealed})
}

// proof:secret-drop/runner
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drop_is_masked_before_its_ack_refused_loudly_and_ended_on_revoke() {
    let value = fake("fake-drop");
    let dir = crate::common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder);
    let sock = o.runner_socket.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    let hello = c.hello(S).await;
    // On: a drop can be used (`secret exec --drop`, plan item `use`).
    let features = hello["runner"]["features"].as_array().cloned().unwrap_or_default();
    assert!(features.contains(&json!(FEATURE_SECRET_DROP)), "{features:?}");
    let key = c.text_t(S, "secret_key").await["publicKey"]
        .as_str()
        .unwrap()
        .to_string();
    let h = H::attach_to(&sock).await;
    h.wait_alive("w1:p1").await;
    let run = |cmd: String| json!({"pane_id": "w1:p1", "text": cmd + "\n"});

    // Held and masked, then acknowledged with its expiry.
    c.send(frame(&key, "d_runnertest1", "FAKE_DROP", &value, "w1:p1")).await;
    let ack = c.text(S, |v| v["t"] == "drop_ack" && v["id"] == "d_runnertest1").await;
    assert!(ack.get("error").is_none(), "{ack}");
    assert!(ack["expiresAt"].as_u64().unwrap() > 0, "{ack}");
    h.ok(
        "pane.send_text",
        run(format!("echo 'v {value}'; echo DROP-END-$((40+2))")),
    )
    .await;
    let t = h.wait_text("w1:p1", "DROP-END-42").await;
    assert!(!t.contains(&value), "masked from the ack on: {t}");
    assert!(t.contains(&"*".repeat(value.len())), "{t}");

    // Strict: a field this runner does not know is refused by name.
    let mut f = frame(&key, "d_runnertest2", "OTHER_DROP", &fake("v"), "w1:p1");
    f["asVar"] = json!("X");
    c.send(f).await;
    let ack = c.text(S, |v| v["t"] == "drop_ack" && v["id"] == "d_runnertest2").await;
    assert_eq!(ack["error"]["code"], "unknown_field", "{ack}");
    assert_eq!(ack["error"]["field"], "asVar");
    assert!(ack["error"]["message"].as_str().unwrap().contains("asVar"));

    // The sealed policy wins: a widened clear policy is refused.
    let mut f = frame(&key, "d_runnertest3", "OTHER_DROP", &fake("v"), "w1:p1");
    f["ttlSec"] = json!(3600);
    c.send(f).await;
    let ack = c.text(S, |v| v["t"] == "drop_ack" && v["id"] == "d_runnertest3").await;
    assert_eq!(ack["error"]["code"], "policy_mismatch", "{ack}");

    // A replay of an id, a target that is not here, a mode this runner lacks, a wrong key.
    c.send(frame(&key, "d_runnertest1", "FAKE_DROP", &value, "w1:p1")).await;
    let ack = c.text(S, |v| v["t"] == "drop_ack" && v["id"] == "d_runnertest1").await;
    assert_eq!(ack["error"]["code"], "id_taken", "{ack}");
    c.send(frame(&key, "d_runnertest4", "OTHER_DROP", &fake("v"), "w9:p9"))
        .await;
    let ack = c.text(S, |v| v["t"] == "drop_ack" && v["id"] == "d_runnertest4").await;
    assert_eq!(ack["error"]["code"], "target_gone", "{ack}");
    let p = json!({"v": 1, "name": "OTHER_DROP", "value": fake("v"), "target": {"pane": "w1:p1"},
        "uses": "once", "ttl_s": 300, "modes": ["exec", "file"], "programs": []});
    let sealed = seal::seal(&key, p.to_string().as_bytes(), &drop_context("m1", "d_runnertest5")).unwrap();
    c.send(
        json!({"t": "drop", "id": "d_runnertest5", "name": "OTHER_DROP", "target": {"kind": "pane", "id": "w1:p1"},
        "ttlSec": 300, "uses": "once", "modes": ["exec", "file"], "programs": [], "sealed": sealed}),
    )
    .await;
    let ack = c.text(S, |v| v["t"] == "drop_ack" && v["id"] == "d_runnertest5").await;
    if cfg!(windows) {
        assert_eq!(ack["error"]["code"], "feature_missing", "{ack}");
    } else {
        // Linux and macOS have the file mode (`secret_drop_file`).
        assert!(ack.get("error").is_none(), "{ack}");
    }
    let other = seal::RunnerKey::from_b64(&base64_32(3)).unwrap().public_b64();
    c.send(frame(&other, "d_runnertest6", "OTHER_DROP", &fake("v"), "w1:p1"))
        .await;
    let ack = c.text(S, |v| v["t"] == "drop_ack" && v["id"] == "d_runnertest6").await;
    assert_eq!(ack["error"]["code"], "open_failed", "{ack}");

    // Revoke ends it at once.
    c.send(json!({"t": "drop_revoke", "id": "d_runnertest1"})).await;
    let end = c.text(S, |v| v["t"] == "drop_ended").await;
    assert_eq!(
        end,
        json!({"t": "drop_ended", "id": "d_runnertest1", "reason": "revoked", "uses": 0})
    );

    // Mask copies from web (after a restart): masked though never dropped in this process.
    let copy = fake("fake-copy");
    let sealed = seal::seal(
        &key,
        json!({"v": 1, "name": "OLD_DROP", "value": copy})
            .to_string()
            .as_bytes(),
        &drop_mask_context("m1", "d_oldcopy0001"),
    )
    .unwrap();
    c.send(json!({"t": "secrets", "dropMasks": [{"id": "d_oldcopy0001", "sealed": sealed}]}))
        .await;
    // The frame is applied before the next pane request is served only by chance: poll.
    let mut masked = false;
    for i in 0..50 {
        h.ok("pane.send_text", run(format!("echo 'c {copy}'; echo COPY-END-{i}x")))
            .await;
        let t = h.wait_text("w1:p1", &format!("COPY-END-{i}x")).await;
        if !t.contains(&copy) {
            masked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(masked, "the mask copy masks");

    // The values never left in a frame.
    c.drain(Duration::from_millis(300)).await;
    let all = serde_json::to_string(&c.texts).unwrap();
    assert!(!all.contains(&value) && !all.contains(&copy));
    task.abort();
}

fn sha(s: &str) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(s.as_bytes()))
}

/// What web sends: `secret.drop` over `machine.call` (`DropCallParams`).
fn call(key: &str, id: &str, name: &str, value: &str, pane: &str, uses: &str, programs: Value) -> Value {
    let p = json!({"v": 1, "name": name, "value": value, "target": {"pane": pane}, "uses": uses,
        "ttl_s": 300, "modes": ["exec"], "programs": programs});
    let sealed = seal::seal(key, p.to_string().as_bytes(), &drop_context("m1", id)).unwrap();
    json!({"id": id, "name": name, "target": {"pane": pane}, "uses": uses, "ttl_s": 300,
        "modes": ["exec"], "programs": programs, "sealed": sealed})
}

// proof:secret-drop/use
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_key_is_used_through_secret_exec_once_and_then_refused_in_words() {
    let value = fake("fake-use");
    let other = fake("fake-other");
    let dir = crate::common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder);
    let sock = o.runner_socket.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    c.hello(S).await;
    let key = c.text_t(S, "secret_key").await["publicKey"]
        .as_str()
        .unwrap()
        .to_string();
    let h = H::attach_to(&sock).await;
    h.wait_alive("w1:p1").await;
    let run = |cmd: String| json!({"pane_id": "w1:p1", "text": cmd + "\n"});

    // Web's `secret.drop`: the answer is the ack; an unknown field is refused by name.
    let params = call(&key, "d_usetest0001", "FAKE_DROP", &value, "w1:p1", "once", json!([]));
    c.send(json!({"t": "req", "id": "g1", "method": "secret.drop", "params": params}))
        .await;
    let r = c.res("g1").await;
    assert!(r["result"]["expiresAt"].as_u64().unwrap() > 0, "{r}");
    let mut params = call(
        &key,
        "d_usetest0002",
        "OTHER_DROP",
        &other,
        "w1:p1",
        "until_expiry",
        json!(["printenv"]),
    );
    params["asVar"] = json!("X");
    c.send(json!({"t": "req", "id": "g2", "method": "secret.drop", "params": params}))
        .await;
    let r = c.res("g2").await;
    assert_eq!(r["error"]["code"], "unknown_field", "{r}");
    assert!(r["error"]["message"].as_str().unwrap().contains("asVar"), "{r}");
    let params = call(
        &key,
        "d_usetest0003",
        "OTHER_DROP",
        &other,
        "w1:p1",
        "until_expiry",
        json!(["printenv"]),
    );
    c.send(json!({"t": "req", "id": "g3", "method": "secret.drop", "params": params}))
        .await;
    assert!(c.res("g3").await.get("error").is_none());
    // Not from the local socket: a pane cannot hand itself keys.
    let e = h
        .fails(
            "secret.drop",
            call(
                &key,
                "d_usetest0004",
                "SELF_DROP",
                &fake("v"),
                "w1:p1",
                "once",
                json!([]),
            ),
        )
        .await;
    assert!(e["code"] == "forbidden" || e["code"] == "unknown_method", "{e}");

    // The program gets it in its env (compared by hash; nothing printed holds it).
    h.ok(
        "pane.send_text",
        run(format!(
            "'{BIN}' cli secret exec --drop FAKE_DROP -- sh -c 'printf %s \"$FAKE_DROP\" | sha256sum'; echo EXIT-A=$?"
        )),
    )
    .await;
    let t = h.wait_text("w1:p1", "EXIT-A=0").await;
    assert!(t.contains(&sha(&value)), "{t}");
    assert!(t.contains("EXIT-A=0"), "{t}");
    let end = c
        .text(S, |v| v["t"] == "drop_ended" && v["id"] == "d_usetest0001")
        .await;
    assert_eq!(end["reason"], "used");
    assert_eq!(end["uses"], 1);

    // Once means once: the second use is refused in words, before anything starts.
    h.ok(
        "pane.send_text",
        run(format!(
            "'{BIN}' cli secret exec --drop FAKE_DROP -- true; echo EXIT-B=$?"
        )),
    )
    .await;
    let t = h.wait_text("w1:p1", "EXIT-B=126").await;
    assert!(t.contains("drop_used"), "{t}");
    assert!(t.contains("ask the owner for a new one"), "{t}");
    assert!(t.contains("EXIT-B=126"), "{t}");

    // The allowlist: printenv may, sh may not; until_expiry is not spent by a use.
    h.ok(
        "pane.send_text",
        run(format!(
            "'{BIN}' cli secret exec --drop OTHER_DROP -- sh -c :; echo EXIT-C=$?"
        )),
    )
    .await;
    let t = h.wait_text("w1:p1", "EXIT-C=126").await;
    assert!(t.contains("not_allowed") && t.contains("EXIT-C=126"), "{t}");
    for i in 0..2 {
        h.ok(
            "pane.send_text",
            run(format!(
                "'{BIN}' cli secret exec --drop OTHER_DROP -- printenv OTHER_DROP; echo EXIT-D{i}=$?"
            )),
        )
        .await;
        let t = h.wait_text("w1:p1", &format!("EXIT-D{i}=0")).await;
        assert!(t.contains(&format!("EXIT-D{i}=0")), "{t}");
        assert!(!t.contains(&other), "printed, and masked: {t}");
    }
    // A name nobody gave here.
    h.ok(
        "pane.send_text",
        run(format!(
            "'{BIN}' cli secret exec --drop NOPE_DROP -- true; echo EXIT-E=$?"
        )),
    )
    .await;
    let t = h.wait_text("w1:p1", "EXIT-E=126").await;
    assert!(t.contains("no_drop") && t.contains("EXIT-E=126"), "{t}");

    // The values never left in a frame.
    c.drain(Duration::from_millis(300)).await;
    let all = serde_json::to_string(&c.texts).unwrap();
    assert!(!all.contains(&value) && !all.contains(&other));
    task.abort();
}

/// [`call`] with the giver's modes.
fn call_modes(key: &str, id: &str, name: &str, value: &str, uses: &str, modes: Value, programs: Value) -> Value {
    let p = json!({"v": 1, "name": name, "value": value, "target": {"pane": "w1:p1"}, "uses": uses,
        "ttl_s": 300, "modes": modes, "programs": programs});
    let sealed = seal::seal(key, p.to_string().as_bytes(), &drop_context("m1", id)).unwrap();
    json!({"id": id, "name": name, "target": {"pane": "w1:p1"}, "uses": uses, "ttl_s": 300,
        "modes": modes, "programs": programs, "sealed": sealed})
}

/// The file mode (§9.3): `--file` gives the key on a pipe at `@drop:NAME`
/// and in `NAME_FILE` (not `NAME`); `$TMUXEDO_SECRETS_DIR/NAME` is a FIFO
/// whose every read is a use, gone at the last use or revoke, and never made
/// for a drop with a program allowlist.
// proof:secret-drop/use
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_key_as_a_file_on_a_pipe_and_a_fifo_proof_secret_drop_use() {
    let value = fake("fake-file");
    let once = fake("fake-once");
    let dir = crate::common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder);
    let sock = o.runner_socket.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    let hello = c.hello(S).await;
    let features = hello["runner"]["features"].as_array().cloned().unwrap_or_default();
    assert!(features.contains(&json!(FEATURE_SECRET_DROP_FILE)), "{features:?}");
    let key = c.text_t(S, "secret_key").await["publicKey"]
        .as_str()
        .unwrap()
        .to_string();
    let h = H::attach_to(&sock).await;
    h.wait_alive("w1:p1").await;
    let run = |cmd: String| json!({"pane_id": "w1:p1", "text": cmd + "\n"});
    let give = |id: &str, name: &str, v: &str, uses: &str, modes: Value, programs: Value| {
        json!({"t": "req", "id": id, "method": "secret.drop",
            "params": call_modes(&key, &format!("d_file{id}0000"), name, v, uses, modes, programs)})
    };
    for (id, name, v, uses, modes, progs) in [
        (
            "g1",
            "FILE_DROP",
            value.as_str(),
            "until_expiry",
            json!(["exec", "file"]),
            json!([]),
        ),
        (
            "g2",
            "ONCE_DROP",
            once.as_str(),
            "once",
            json!(["exec", "file"]),
            json!([]),
        ),
        (
            "g3",
            "ENV_DROP",
            once.as_str(),
            "until_expiry",
            json!(["exec"]),
            json!([]),
        ),
        (
            "g4",
            "PROG_DROP",
            once.as_str(),
            "until_expiry",
            json!(["exec", "file"]),
            json!(["sh"]),
        ),
    ] {
        c.send(give(id, name, v, uses, modes, progs)).await;
        let r = c.res(id).await;
        assert!(r["result"]["expiresAt"].as_u64().is_some(), "{r}");
    }

    // The pipe: the path where @drop:NAME was and in NAME_FILE; NAME itself is not set.
    h.ok(
        "pane.send_text",
        run(format!(
            "'{BIN}' cli secret exec --drop FILE_DROP --file -- sh -c 'sha256sum < \"$FILE_DROP_FILE\"; echo \"env=${{FILE_DROP:-unset}} f=$FILE_DROP_FILE a=$1\"' sh --key=@drop:FILE_DROP; echo EXIT-A=$?"
        )),
    )
    .await;
    let t = h.wait_text("w1:p1", "EXIT-A=0").await;
    assert!(t.contains(&sha(&value)), "{t}");
    assert!(t.contains("env=unset f=/dev/fd/"), "{t}");
    assert!(t.contains("a=--key=/dev/fd/"), "{t}");
    // A key given for the environment only is not a file.
    h.ok(
        "pane.send_text",
        run(format!(
            "'{BIN}' cli secret exec --drop ENV_DROP --file -- true; echo EXIT-B=$?"
        )),
    )
    .await;
    let t = h.wait_text("w1:p1", "EXIT-B=126").await;
    assert!(t.contains("not_allowed") && t.contains("without --file"), "{t}");

    // The FIFO, in the pane's TMUXEDO_SECRETS_DIR: each read is a use; none for an allowlist.
    h.ok(
        "pane.send_text",
        run(
            "echo FIFO-START-$((5+5)); d=\"$TMUXEDO_SECRETS_DIR\"; ls -ld \"$d\" | cut -c1-10; ls -l \"$d/FILE_DROP\" | cut -c1-10; \
             test -e \"$d/PROG_DROP\" || echo NO-FIFO-FOR-ALLOWLIST; test -e \"$d/ENV_DROP\" || echo NO-FIFO-FOR-ENV; \
             sha256sum < \"$d/FILE_DROP\"; cat \"$d/FILE_DROP\" | sha256sum; echo FIFO-END-$((1+1))"
                .to_string(),
        ),
    )
    .await;
    let t = h.wait_text("w1:p1", "FIFO-END-2").await;
    assert!(t.contains("drwx------") && t.contains("prw-------"), "{t}");
    assert!(
        t.contains("NO-FIFO-FOR-ALLOWLIST") && t.contains("NO-FIFO-FOR-ENV"),
        "{t}"
    );
    let after = &t[t.rfind("FIFO-START-10").expect("started")..];
    assert_eq!(after.matches(&sha(&value)).count(), 2, "each read gets it: {t}");

    // A once key read as a file: one reader gets it, then it is gone.
    h.ok(
        "pane.send_text",
        run(
            "sha256sum < \"$TMUXEDO_SECRETS_DIR/ONCE_DROP\"; test -e \"$TMUXEDO_SECRETS_DIR/ONCE_DROP\" || echo ONCE-GONE-$((2+2))"
                .to_string(),
        ),
    )
    .await;
    let t = h.wait_text("w1:p1", "ONCE-GONE-4").await;
    assert!(t.contains(&sha(&once)), "{t}");
    let end = c.text(S, |v| v["t"] == "drop_ended" && v["id"] == "d_fileg20000").await;
    assert_eq!((end["reason"].as_str(), end["uses"].as_u64()), (Some("used"), Some(1)));

    // Revoke: the FIFO goes with the drop; uses counted the pipe start and both reads.
    // proof:secret-drop-tests/limits: $TMUXEDO_SECRETS_DIR/NAME is there right
    // before drop_revoke and gone right after the drop_ended frame.
    h.ok(
        "pane.send_text",
        run("test -p \"$TMUXEDO_SECRETS_DIR/FILE_DROP\" && echo PRE-REVOKE-PIPE-$((4+4))".to_string()),
    )
    .await;
    h.wait_text("w1:p1", "PRE-REVOKE-PIPE-8").await;
    c.send(json!({"t": "drop_revoke", "id": "d_fileg10000"})).await;
    let end = c.text(S, |v| v["t"] == "drop_ended" && v["id"] == "d_fileg10000").await;
    assert_eq!(
        (end["reason"].as_str(), end["uses"].as_u64()),
        (Some("revoked"), Some(3))
    );
    h.ok(
        "pane.send_text",
        run("test -e \"$TMUXEDO_SECRETS_DIR/FILE_DROP\" || echo REVOKED-GONE-$((3+3))".to_string()),
    )
    .await;
    h.wait_text("w1:p1", "REVOKED-GONE-6").await;

    // The values never left in a frame.
    c.drain(Duration::from_millis(300)).await;
    let all = serde_json::to_string(&c.texts).unwrap();
    assert!(!all.contains(&value) && !all.contains(&once));
    task.abort();
}

fn base64_32(b: u8) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([b; 32])
}

// proof:secret-drop/tell
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn secret_list_shows_a_drop_with_its_time_left_and_a_shell_is_never_typed_into() {
    let value = fake("fake-tell");
    let dir = crate::common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder);
    let sock = o.runner_socket.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    let hello = c.hello(S).await;
    let features = hello["runner"]["features"].as_array().cloned().unwrap_or_default();
    assert!(features.contains(&json!(FEATURE_SECRET_DROP_NOTE)), "{features:?}");
    let key = c.text_t(S, "secret_key").await["publicKey"]
        .as_str()
        .unwrap()
        .to_string();
    let h = H::attach_to(&sock).await;
    h.wait_alive("w1:p1").await;

    let params = call(
        &key,
        "d_telltest0001",
        "TELL_DROP",
        &value,
        "w1:p1",
        "until_expiry",
        json!(["gh"]),
    );
    c.send(json!({"t": "req", "id": "g1", "method": "secret.drop", "params": params}))
        .await;
    assert!(c.res("g1").await.get("error").is_none());

    // Outside any pane: every drop, with the countdown, never the value.
    // (secret.list is a local CLI method, not in the runner API schema: raw.)
    let r = h.raw("secret.list", json!({})).await["result"].clone();
    let d = &r["drops"][0];
    assert_eq!(d["name"], "TELL_DROP", "{r}");
    assert_eq!(d["target"], json!({"kind": "pane", "id": "w1:p1"}));
    assert_eq!(d["programs"], json!(["gh"]));
    let left = d["leftS"].as_u64().unwrap();
    assert!(left > 200 && left <= 300, "{r}");
    assert!(!r.to_string().contains(&value));
    // Strict: a field this runner does not know is refused by name.
    let e = h.raw("secret.list", json!({"watch": true})).await["error"].clone();
    assert_eq!(e["code"], "unknown_field", "{e}");
    assert!(e["message"].as_str().unwrap().contains("watch"), "{e}");

    // In the pane: `tmuxedo secret list` prints it with the time left.
    h.ok(
        "pane.send_text",
        json!({"pane_id": "w1:p1", "text": format!("'{BIN}' cli secret list; echo EXIT-L=$?\n")}),
    )
    .await;
    let t = h.wait_text("w1:p1", "EXIT-L=0").await;
    assert!(t.contains("Keys handed to you"), "{t}");
    assert!(
        t.contains("TELL_DROP") && t.contains(" left, until expiry, used 0, gh, pane w1:p1"),
        "{t}"
    );
    // A shell (no agent) is never typed into: the note waits for an agent.
    assert!(!t.contains("[tmuxedo] The person handed"), "{t}");
    assert!(!t.contains(&value));
    task.abort();
}
