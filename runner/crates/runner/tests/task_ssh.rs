//! SSH keys for headless command tasks (docs/protocol.md "SSH keys" under
//! `task.start`): the runner says it can in its hello; a task granted a key
//! gets the runner's agent, which offers that key and no other, fetched under
//! the task's id; a task without a grant gets none of the owner's keys; the
//! key's own confirmation rule still applies; once the task ends a process it
//! left behind can no longer use it, and a later task fetches its own copy;
//! a refused grant is a plain sentence; no key material in any frame or file.
//!
//! Uses `ssh-add` and `ssh-keygen -Y sign` against the agent (no sshd, no
//! root); skipped where they are missing.

// Unix: this suite drives the runner through Unix sockets, `sh` scripts and
// file modes; the Windows runner is checked by the unit tests that build there.
#![cfg(unix)]
mod common;

use base64::Engine;
use common::{options, start_holder, Conn, FakeGateway, H};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};
use tmuxedo_runner::daemon;
use tmuxedo_runner::secrets::seal;
use tmuxedo_runner::secrets::sshwire::{authorized_line, PrivateKey};

const S: Duration = Duration::from_secs(30);

fn key_entry(id: &str, line: &str, confirm: &str, extra: Value) -> Value {
    let mut v = json!({"id": id, "name": format!("key-{id}"), "kind": "vault", "publicKey": line,
        "destinations": [], "confirm": confirm, "scope": "user", "plugins": [], "signing": true});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

fn task(dir: &Path, id: &str, keys: &[&str], script: &str) -> Value {
    let root = dir.to_string_lossy().into_owned();
    json!({ "task_id": id, "kind": "command", "labels": ["ci"], "cwd": root, "roots": [root],
        "argv": ["/bin/sh", "-c", script], "allowed_commands": ["/bin/sh"], "ssh_keys": keys })
}

async fn wait_end(h: &H, id: &str) -> Value {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let t = h.ok("task.get", json!({ "task_id": id })).await["task"].clone();
        if t["status"] != "running" {
            return t;
        }
        assert!(Instant::now() < until, "task never ended: {t}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Answer the runner's fetch of `ssh:<id>`; returns the request's purpose.
async fn answer_ssh(c: &mut Conn, rkey: &str, id: &str, der: &[u8]) -> Value {
    let req = c
        .text(S, |v| v["t"] == "secret_req" && v["purpose"]["kind"] == "ssh")
        .await;
    assert_eq!(req["names"], json!([format!("ssh:{id}")]));
    let rid = req["id"].as_str().unwrap().to_string();
    let plain =
        json!({"values": {format!("ssh:{id}"): base64::engine::general_purpose::STANDARD.encode(der)}, "versions": {}});
    let sealed = seal::seal(rkey, plain.to_string().as_bytes(), &seal::answer_context("m1", &rid)).unwrap();
    c.send(json!({"t":"secret_res","id": rid,"result":{"sealed": sealed}}))
        .await;
    req["purpose"].clone()
}

fn files_under(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() && !p.is_symlink() {
            files_under(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_task_uses_only_its_granted_key_while_it_runs() {
    if !Path::new("/usr/bin/ssh-add").exists() || !Path::new("/usr/bin/ssh-keygen").exists() {
        eprintln!("skipped: needs ssh-add and ssh-keygen");
        return;
    }
    std::env::set_var("TMUXEDO_SSH_CONFIRM_TIMEOUT_MS", "5000");
    // A Mac (launchd) gives every process the machine user's own agent; the
    // holder started below would pass it to the task with no grant, which the
    // test means to see with no agent at all.
    std::env::remove_var("SSH_AUTH_SOCK");
    let dir = common::tempdir();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (der1, k1) = PrivateKey::generate_ed25519().unwrap();
    let (der3, k3) = PrivateKey::generate_ed25519().unwrap();
    let (_, k2) = PrivateKey::generate_ed25519().unwrap();
    let line1 = authorized_line(&k1.blob(), "one");
    let line2 = authorized_line(&k2.blob(), "two");
    let line3 = authorized_line(&k3.blob(), "three");
    std::fs::write(work.join("k1.pub"), format!("{line1}\n")).unwrap();
    std::fs::write(work.join("k3.pub"), format!("{line3}\n")).unwrap();
    for m in ["m1.txt", "m2.txt", "m3.txt", "m4.txt"] {
        std::fs::write(work.join(m), "sign me\n").unwrap();
    }

    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let mut o = options(dir.path(), &gw.url, holder);
    o.automation_labels = vec!["ci".into()];
    let sock = o.runner_socket.clone();
    let run = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.unwrap();
    let hello = c.hello(S).await;
    assert_eq!(
        hello["runner"]["automation"]["ssh_keys"], true,
        "the hello says tasks can have keys: {hello}"
    );
    let rkey = c.text(S, |v| v["t"] == "secret_key").await["publicKey"]
        .as_str()
        .unwrap()
        .to_string();
    // k1 granted below; k2 is the owner's too (all machines) but never granted;
    // k3 asks before each use; k4 is for one agent only; k5 for another machine.
    c.send(json!({"t":"secrets","policy":{"names":[],"offlineCache":false,"ssh":[
        key_entry("k1", &line1, "never", json!({})),
        key_entry("k2", &line2, "never", json!({})),
        key_entry("k3", &line3, "each", json!({})),
        key_entry("k4", &line2, "never", json!({"plugins": ["claude"]})),
        key_entry("k5", &line2, "never", json!({"scope": "machine", "scopeRef": "another-machine"})),
    ]}}))
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let h = H::attach_to(&sock).await;

    // Refused grants read as sentences naming the key; nothing runs.
    let e = h
        .fails("task.start", task(&work, "r1", &["nope"], "touch ran-r1"))
        .await;
    assert_eq!(e["code"], "ssh_key_unavailable");
    assert!(
        e["message"].as_str().unwrap().contains("SSH key nope is not available"),
        "{e}"
    );
    let e = h.fails("task.start", task(&work, "r2", &["k4"], "touch ran-r2")).await;
    assert_eq!(e["code"], "ssh_key_unavailable");
    assert!(
        e["message"].as_str().unwrap().contains("may only be used by claude"),
        "{e}"
    );
    let e = h.fails("task.start", task(&work, "r3", &["k5"], "touch ran-r3")).await;
    assert_eq!(e["code"], "ssh_key_unavailable", "{e}");
    let e = h
        .fails("task.start", task(&work, "r4", &["../x"], "touch ran-r4"))
        .await;
    assert_eq!(e["code"], "invalid_params");
    let root = work.to_string_lossy().into_owned();
    let e = h
        .fails(
            "task.start",
            json!({ "task_id": "r5", "kind": "agent", "labels": ["ci"], "cwd": root, "roots": [root],
                "agent": "claude", "allowed_agents": ["claude"], "text": "hi", "ssh_keys": ["k1"] }),
        )
        .await;
    assert_eq!(e["code"], "invalid_params", "agent tasks take no keys: {e}");
    for r in ["r1", "r2", "r3", "r4"] {
        assert!(!work.join(format!("ran-{r}")).exists(), "{r} ran");
    }

    // Granted k1: the agent offers k1 only, signs with it (fetched under the task's id),
    // and a process the task leaves behind cannot use it once the task ended.
    let script = "echo SOCK=${SSH_AUTH_SOCK:+set}; ssh-add -L; \
        ssh-keygen -Y sign -f k1.pub -n file m1.txt >/dev/null 2>&1 && echo SIGNED-ONE; \
        ssh-keygen -Y sign -f k3.pub -n file m3.txt >/dev/null 2>&1 || echo OTHER-REFUSED; \
        detach() { if command -v setsid >/dev/null; then setsid -f \"$@\"; else \
            perl -MPOSIX -e 'fork and exit; POSIX::setsid(); exec @ARGV' \"$@\"; fi; }; \
        detach sh -c 'echo up > late.up; while [ ! -e go ]; do sleep 0.1; done; ssh-add -L > late.txt 2>&1; \
         ssh-keygen -Y sign -f k1.pub -n file m2.txt >/dev/null 2>&1; echo $? > late.rc' </dev/null >/dev/null 2>&1; \
        while [ ! -e late.up ]; do sleep 0.1; done; echo END-ONE";
    h.ok("task.start", task(&work, "t1", &["k1"], script)).await;
    let purpose = answer_ssh(&mut c, &rkey, "k1", &der1).await;
    assert_eq!(purpose["taskId"], "t1", "{purpose}");
    assert!(purpose["paneId"].is_string(), "{purpose}");
    let t1 = wait_end(&h, "t1").await;
    let out = t1["output"].as_str().unwrap_or_default().to_string();
    assert_eq!(t1["status"], "done", "{t1}");
    assert!(out.contains("SOCK=set"), "{out}");
    assert!(
        out.contains(line1.split_whitespace().nth(1).unwrap()),
        "k1 offered: {out}"
    );
    for other in [&line2, &line3] {
        assert!(
            !out.contains(other.split_whitespace().nth(1).unwrap()),
            "only k1 offered: {out}"
        );
    }
    assert!(out.contains("SIGNED-ONE") && out.contains("OTHER-REFUSED"), "{out}");
    assert!(std::fs::read_to_string(work.join("m1.txt.sig"))
        .unwrap()
        .contains("BEGIN SSH SIGNATURE"));
    // The task ended: its leftover process asks again.
    std::fs::write(work.join("go"), "").unwrap();
    let until = Instant::now() + common::patience(S);
    while !work.join("late.rc").exists() {
        assert!(
            Instant::now() < until,
            "the leftover never finished: {:?} {}",
            std::fs::read_dir(&work)
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .collect::<Vec<_>>(),
            std::fs::read_to_string(work.join("late.txt")).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let late = std::fs::read_to_string(work.join("late.txt")).unwrap();
    assert!(late.contains("no identities"), "after the task: {late}");
    assert_ne!(
        std::fs::read_to_string(work.join("late.rc")).unwrap().trim(),
        "0",
        "signed after the task ended"
    );
    assert!(!work.join("m2.txt.sig").exists());
    assert!(
        !c.texts
            .iter()
            .any(|v| v["t"] == "secret_req" && v["purpose"]["taskId"] == "t1"),
        "no second fetch for an ended task"
    );

    // No grant: none of the owner's keys, though both k1 and k2 cover all machines.
    h.ok(
        "task.start",
        task(
            &work,
            "t2",
            &[],
            "echo SOCK=${SSH_AUTH_SOCK:-none}; ssh-add -L; echo END-TWO",
        ),
    )
    .await;
    let t2 = wait_end(&h, "t2").await;
    let out = t2["output"].as_str().unwrap_or_default();
    assert!(out.contains("SOCK=none") && out.contains("END-TWO"), "{out}");
    for l in [&line1, &line2] {
        assert!(!out.contains(l.split_whitespace().nth(1).unwrap()), "{out}");
    }

    // A later task granted k1 fetches its own copy (t1's went with t1).
    h.ok(
        "task.start",
        task(
            &work,
            "t3",
            &["k1"],
            "ssh-keygen -Y sign -f k1.pub -n file m4.txt >/dev/null 2>&1 && echo SIGNED-THREE",
        ),
    )
    .await;
    let purpose = answer_ssh(&mut c, &rkey, "k1", &der1).await;
    assert_eq!(purpose["taskId"], "t3");
    let t3 = wait_end(&h, "t3").await;
    assert!(
        t3["output"].as_str().unwrap_or_default().contains("SIGNED-THREE"),
        "{t3}"
    );

    // k3 asks before each use, in a task too: denied, nothing is signed.
    h.ok(
        "task.start",
        task(
            &work,
            "t4",
            &["k3"],
            "ssh-keygen -Y sign -f k3.pub -n file m3.txt >/dev/null 2>&1; echo RC=$?",
        ),
    )
    .await;
    let ev = c.text(S, |v| v["t"] == "event" && v["type"] == "ssh_confirm").await;
    assert_eq!(ev["data"]["keyId"], "k3");
    c.send(json!({"t":"decision","paneId": ev["paneId"],"promptId": ev["data"]["promptId"],"behavior":"deny"}))
        .await;
    let t4 = wait_end(&h, "t4").await;
    assert!(!t4["output"].as_str().unwrap_or_default().contains("RC=0"), "{t4}");
    assert!(!work.join("m3.txt.sig").exists());
    assert!(
        !c.texts
            .iter()
            .any(|v| v["t"] == "secret_req" && v["names"] == json!(["ssh:k3"])),
        "a denied key is never fetched"
    );
    let _ = der3;

    // No key material in any frame or file (state, task table, logs, the work folder).
    c.drain(Duration::from_millis(300)).await;
    let der_b64 = base64::engine::general_purpose::STANDARD.encode(der1.as_slice());
    let seed = &der_b64[der_b64.len() - 20..];
    for v in c.texts.iter() {
        assert!(!v.to_string().contains(seed), "a frame held key material");
    }
    let mut files = vec![];
    files_under(dir.path(), &mut files);
    for f in files {
        let b = std::fs::read(&f).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&b).contains(seed),
            "{} held key material",
            f.display()
        );
    }
    let table = std::fs::read_to_string(dir.path().join("state/tasks.json")).unwrap();
    assert!(
        table.contains("\"ssh_keys\""),
        "the grant is kept with its task across a restart"
    );
    c.close(4003).await;
    let _ = tokio::time::timeout(common::patience(S), run).await;
}
