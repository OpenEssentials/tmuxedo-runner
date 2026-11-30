//! The machine's session limit (docs/protocol.md "Session limit"): the
//! website's cap (`config.maxSessions`) and the machine's own
//! (`runner.set_max_sessions`, local socket only), the lower of the two,
//! the `sessions` frame, and a refusal on every start path, over the local
//! socket and over the gateway. No real agent CLI runs: `claude` is not on
//! PATH (a typed start line fails in the shell, which is all a reservation
//! needs) and the background CLI is a shell script.

#![cfg(unix)]

mod common;

use common::{options, start_holder, Conn, FakeGateway, H};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tmuxedo_runner::daemon;

const S: Duration = Duration::from_secs(20);
const LIMIT: &str = "machine_session_limit";

fn fake_background_cli(dir: &Path) -> PathBuf {
    let p = dir.join("fake-claude");
    std::fs::write(
        &p,
        "#!/bin/sh\ncase \"$1\" in\n  agents) echo '[{\"id\":\"bg1\",\"kind\":\"background\",\"state\":\"running\"}]' ;;\n  attach) echo ATTACHED; sleep 30 ;;\n  *) exit 2 ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

struct Rig {
    _dir: tempfile::TempDir,
    _fakes: tempfile::TempDir,
    c: Conn,
    h: H,
    _task: tokio::task::JoinHandle<Result<daemon::ExitReason, String>>,
}

impl Rig {
    async fn start() -> Rig {
        let dir = common::tempdir();
        let fakes = common::tempdir();
        let d = dir.path();
        let holder = start_holder(d);
        let gw = FakeGateway::start().await;
        let mut o = options(d, &gw.url, holder);
        o.automation_labels = vec!["ci".into()];
        o.agent_cli.insert("claude".into(), fake_background_cli(fakes.path()));
        o.machine_name = Some("studio".into());
        let sock = o.runner_socket.clone();
        let task = tokio::spawn(daemon::run(o));
        let mut c = gw.accept(S).await.expect("runner connects");
        let hello = c.hello(S).await;
        assert!(
            hello["runner"]["features"]
                .as_array()
                .unwrap()
                .contains(&json!("session_limit")),
            "hello lists session_limit: {hello}"
        );
        c.send(json!({"t": "welcome", "machineId": "m1", "userId": "u1"})).await;
        let f = c.text_t(S, "sessions").await;
        assert_eq!(
            f,
            json!({"t": "sessions", "running": 0, "limit": null, "localLimit": null, "serverLimit": null})
        );
        let h = H::attach_to(&sock).await;
        Rig {
            _dir: dir,
            _fakes: fakes,
            c,
            h,
            _task: task,
        }
    }

    /// A local-only method (not in the runner API schema, like `runner.config`).
    async fn local(&self, method: &str, params: Value) -> Value {
        let v = self.h.raw(method, params).await;
        assert!(v.get("error").is_none(), "{method}: {v}");
        v["result"].clone()
    }

    async fn sessions_frame(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        self.c.text(S, move |v| v["t"] == "sessions" && pred(v)).await
    }

    async fn gw_req(&mut self, id: &str, method: &str, params: Value) -> Value {
        self.c
            .send(json!({"t": "req", "id": id, "method": method, "params": params}))
            .await;
        self.c.res(id).await
    }

    async fn new_pane(&self) -> String {
        let r = self
            .h
            .ok("pane.split", json!({"target_pane_id": "w1:p1", "direction": "right"}))
            .await;
        let id = r["pane"]["pane_id"].as_str().unwrap().to_string();
        self.h.wait_alive(&id).await;
        id
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_start_path_meets_the_lower_of_the_two_limits() {
    let mut r = Rig::start().await;
    // A shell pane is not a session.
    assert_eq!(r.local("runner.sessions", json!({})).await["running"], 0);

    // The website's cap, then a lower one set at the machine: the lower wins.
    r.c.send(json!({"t": "config", "maxSessions": 2, "chat": {"subscription": "allow"}}))
        .await;
    r.sessions_frame(|v| v["limit"] == 2 && v["serverLimit"] == 2).await;
    let set = r.local("runner.set_max_sessions", json!({"max_sessions": 1})).await;
    assert_eq!(set["localLimit"], 1, "{set}");
    assert_eq!(set["limit"], 1, "{set}");
    assert_eq!(set["persisted"], false, "tests write no runner.toml");
    r.sessions_frame(|v| v["limit"] == 1 && v["localLimit"] == 1 && v["serverLimit"] == 2)
        .await;
    // Bad values are refused.
    for bad in [json!(0), json!(65), json!("lots")] {
        let e = r.h.raw("runner.set_max_sessions", json!({"max_sessions": bad})).await;
        assert_eq!(e["error"]["code"], "invalid_params", "{bad}: {e}");
    }
    // The machine's own cap is not the gateway's to change.
    let e = r
        .gw_req("g1", "runner.set_max_sessions", json!({"max_sessions": 9}))
        .await;
    assert_eq!(e["error"]["code"], "forbidden", "{e}");
    // Read over the gateway as well.
    let v = r.gw_req("g2", "runner.sessions", json!({})).await;
    assert_eq!(v["result"]["limit"], 1, "{v}");

    // List the background session before the machine is full.
    let l = r.h.raw("agent.background", json!({})).await;
    assert_eq!(l["result"]["sessions"][0]["id"], "bg1", "{l}");

    // The one slot: an agent typed into a pane. It is reserved before the agent shows.
    let a =
        r.h.ok(
            "agent.start",
            json!({"pane_id": "w1:p1", "kind": "claude", "name": "one"}),
        )
        .await;
    assert_eq!(a["type"], "agent_started");
    let full = r.sessions_frame(|v| v["running"] == 1).await;
    assert_eq!(full["limit"], 1);

    // The race: a second start right after the first, before anything was seen, is refused.
    let p2 = r.new_pane().await;
    let e =
        r.h.raw("agent.start", json!({"pane_id": p2, "kind": "claude", "name": "two"}))
            .await;
    assert_eq!(e["error"]["code"], LIMIT, "{e}");
    assert_eq!(
        e["error"]["message"],
        "studio is at its limit of 1 session. Close one, or raise the limit on the machine (tmuxedo config set max-sessions)."
    );
    // Every other start path, on the local socket.
    let e = r.h.raw("chat.start", json!({})).await;
    assert_eq!(e["error"]["code"], LIMIT, "chat.start: {e}");
    let e =
        r.h.raw(
            "task.start",
            json!({"task_id": "t1", "labels": ["ci"], "kind": "agent", "agent": "claude"}),
        )
        .await;
    assert_eq!(e["error"]["code"], LIMIT, "task.start: {e}");
    let e = r.h.raw("workflow.start", json!({})).await;
    assert_eq!(e["error"]["code"], LIMIT, "workflow.start: {e}");
    let e =
        r.h.raw("agent.background_open", json!({"plugin": "claude", "id": "bg1"}))
            .await;
    assert_eq!(e["error"]["code"], LIMIT, "agent.background_open: {e}");
    // A command task is not an agent session: not refused for the limit.
    let e =
        r.h.raw(
            "task.start",
            json!({"task_id": "t2", "labels": ["ci"], "kind": "command"}),
        )
        .await;
    assert_ne!(e["error"]["code"], LIMIT, "a command task: {e}");
    // Over the gateway too.
    let e = r
        .gw_req(
            "g3",
            "agent.start",
            json!({"pane_id": p2, "kind": "claude", "name": "two"}),
        )
        .await;
    assert_eq!(e["error"]["code"], LIMIT, "{e}");
    let e = r.gw_req("g4", "chat.start", json!({})).await;
    assert_eq!(e["error"]["code"], LIMIT, "{e}");

    // The machine's cap lifted: the website's 2 applies, with the website's words at the limit.
    r.local("runner.set_max_sessions", json!({"max_sessions": null})).await;
    r.sessions_frame(|v| v["limit"] == 2 && v["localLimit"].is_null()).await;
    r.h.ok("agent.start", json!({"pane_id": p2, "kind": "claude", "name": "two"}))
        .await;
    let e = r.h.raw("chat.start", json!({})).await;
    assert_eq!(
        e["error"]["message"],
        "studio is at its limit of 2 sessions. Close one, or raise the limit in the machine's settings.",
        "{e}"
    );

    // A session that ends frees its slot: the pane closes.
    r.h.ok("pane.close", json!({"pane_id": p2})).await;
    r.sessions_frame(|v| v["running"] == 1).await;
    let e = r.h.raw("chat.start", json!({})).await;
    assert_ne!(e["error"]["code"], LIMIT, "a slot is free: {e}");

    // Unlimited from the website: nothing is refused for the limit.
    r.c.send(json!({"t": "config", "maxSessions": null})).await;
    r.sessions_frame(|v| v["limit"].is_null()).await;
    let p3 = r.new_pane().await;
    r.h.ok("agent.start", json!({"pane_id": p3, "kind": "claude", "name": "three"}))
        .await;
    let p4 = r.new_pane().await;
    r.h.ok("agent.start", json!({"pane_id": p4, "kind": "claude", "name": "four"}))
        .await;
}
