//! Machine stats (docs/protocol.md "Machine stats") against the real daemon:
//! the hello lists the feature; nothing is sent until the gateway asks; a
//! rate yields a first sample at once and then one per interval; 0 stops
//! them; a reconnect forgets the rate. A sample holds numbers and the word
//! `home`, nothing else.

// Unix: this suite drives the runner through Unix sockets, `sh` scripts and
// file modes; the Windows runner is checked by the unit tests that build there.
#![cfg(unix)]

mod common;

use common::{options, start_holder, Conn, FakeGateway, H};
use serde_json::{json, Value};
use std::time::Duration;
use tmuxedo_runner::daemon;

const S: Duration = Duration::from_secs(10);

fn take_stats(c: &mut Conn) -> Vec<Value> {
    let (s, rest): (Vec<Value>, Vec<Value>) = std::mem::take(&mut c.texts)
        .into_iter()
        .partition(|v| v["t"] == "stats");
    c.texts = rest;
    s
}

fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(o) => o.values().for_each(|x| strings(x, out)),
        _ => {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stats_are_sent_only_while_asked() {
    let dir = common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let _task = tokio::spawn(daemon::run(options(dir.path(), &gw.url, holder)));
    let mut c = gw.accept(S).await.expect("runner dials out");
    let hello = c.hello(S).await;
    let features = hello["runner"]["features"].as_array().unwrap();
    assert!(features.contains(&json!("stats")), "{features:?}");
    c.text_t(S, "topology").await;

    // Nobody asked: nothing.
    c.drain(Duration::from_millis(2500)).await;
    assert!(take_stats(&mut c).is_empty(), "no stats before a rate is set");

    // A rate: a first sample at once, then about one every 2 s.
    c.send(json!({"t":"stats","hz":0.5})).await;
    let first = c.text(Duration::from_millis(1500), |v| v["t"] == "stats").await;
    assert!(first["at"].as_u64().unwrap() > 1_600_000_000_000);
    assert_eq!(first["disks"][0]["id"], "home");
    assert!(first["disks"][0]["free"].as_u64().unwrap() <= first["disks"][0]["total"].as_u64().unwrap());
    assert!(first.to_string().len() < 512, "{first}");
    let mut found = vec![];
    strings(&first, &mut found);
    found.sort();
    assert_eq!(found, ["home", "stats"], "a sample holds no other text");
    take_stats(&mut c);
    c.drain(Duration::from_millis(5000)).await;
    let n = take_stats(&mut c).len();
    assert!((1..=3).contains(&n), "{n} samples in 5 s at 0.5 Hz");

    // A rate far above the most allowed is still one every 2 s.
    c.send(json!({"t":"stats","hz":100})).await;
    c.drain(Duration::from_millis(3000)).await;
    let n = take_stats(&mut c).len();
    assert!(n <= 2, "{n} samples in 3 s");

    // Stop: nothing more.
    c.send(json!({"t":"stats","hz":0})).await;
    c.drain(Duration::from_millis(300)).await;
    take_stats(&mut c);
    c.drain(Duration::from_millis(4500)).await;
    assert!(take_stats(&mut c).is_empty(), "no stats after a stop");

    // A reconnect forgets the rate (the gateway asks again if anyone still looks).
    c.send(json!({"t":"stats","hz":0.5})).await;
    c.text(S, |v| v["t"] == "stats").await;
    c.close(1001).await;
    let mut c2 = gw.accept(S).await.expect("runner reconnects");
    c2.hello(S).await;
    c2.drain(Duration::from_millis(4500)).await;
    assert!(take_stats(&mut c2).is_empty(), "the rate does not survive a reconnect");
}

/// The watchdog-linked warning (machine-hud.md §6, crate::memory_warn) through
/// the real daemon: a fake cgroup tree with a limit stands in for a container,
/// read by the same watchdog look and stats sampler a hosted machine runs, with
/// the real `/proc` (the holder's cgroup, the pane's own processes). Held at
/// 87 % of the limit for the sustain time, the pane the watchdog would stop at
/// 90 % gets a needs-you item naming its process; below 80 % it closes. Nothing
/// is stopped (under 90 %).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn memory_warning_opens_at_85_percent_of_a_limit_and_closes_below_80() {
    // The watchdog finds the holder's cgroup through /proc/<pid>/cgroup (v2 only).
    // The holder runs in this process.
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    if !own.lines().any(|l| l.starts_with("0::")) {
        eprintln!("skipped: no cgroup v2 line in /proc/self/cgroup");
        return;
    }
    // A round limit, so 87 % is exactly 87 % in the item's title.
    const LIMIT: u64 = 1_000_000_000;
    const USED: u64 = 870_000_000;
    let dir = common::tempdir();
    // The limit sits at the fake mount's top: the nearest limited cgroup above any path.
    let cg = dir.path().join("cgroup");
    std::fs::create_dir_all(&cg).unwrap();
    std::fs::write(cg.join("memory.max"), format!("{LIMIT}\n")).unwrap();
    std::fs::write(cg.join("memory.current"), format!("{USED}\n")).unwrap();

    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let mut o = options(dir.path(), &gw.url, holder);
    o.watchdog = true;
    o.cgroup_root = Some(cg.clone());
    // The incident ends after memory has stayed below 80 % this long (5 min in a real runner).
    o.memory_clear_hold = Duration::from_secs(1);
    let sock = o.runner_socket.clone();
    let _task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    c.hello(S).await;
    c.send(json!({"t": "welcome", "machineId": "m1", "userId": "u1", "lastEventSeq": 0, "features": ["ui", "needs"]}))
        .await;
    c.text_t(S, "topology").await;

    // The sampler reads the same limit the watchdog guards.
    c.send(json!({"t":"stats","hz":0.5})).await;
    let s = c.text(S, |v| v["t"] == "stats").await;
    assert_eq!(
        (
            s["mem"]["limit"].as_u64(),
            s["mem"]["used"].as_u64(),
            s["mem"]["limited"].as_bool()
        ),
        (Some(LIMIT), Some(USED), Some(true)),
        "{s}"
    );
    c.send(json!({"t":"stats","hz":0})).await;

    // Held above 85 % for the sustain time: the pane's item, naming its process.
    let memory_item = |v: &Value| {
        v["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|i| i["id"].as_str().is_some_and(|id| id.starts_with("memory-")))
            .cloned()
    };
    let wait = tmuxedo_runner::memory_warn::SUSTAIN + Duration::from_secs(10);
    let f = c.text(wait, |v| v["t"] == "needs" && memory_item(v).is_some()).await;
    assert_eq!(f["paneId"], "w1:p1", "{f}");
    let it = memory_item(&f).unwrap();
    assert_eq!(it["kind"], "error");
    assert_eq!(
        it["title"], "Memory 87% full: sh in this pane would be stopped at 90%",
        "{it}"
    );
    let m = &it["detail"]["memory"];
    assert_eq!(
        (
            m["current"].as_u64(),
            m["max"].as_u64(),
            m["stopAt"].as_u64(),
            m["process"].as_str()
        ),
        (Some(USED), Some(LIMIT), Some(90), Some("sh"))
    );
    assert!(m["rss"].as_u64().unwrap() > 0, "{m}");
    // The local list has it too.
    let h = H::attach_to(&sock).await;
    let l = h.ok("needs.list", json!({})).await;
    assert!(
        l["items"].as_array().unwrap().iter().any(|i| i["id"] == it["id"]),
        "{l}"
    );

    // Below 80 % and held there: the incident is over and it closes. The pane was never stopped.
    std::fs::write(cg.join("memory.current"), format!("{}\n", LIMIT / 2)).unwrap();
    c.text(S, |v| {
        v["t"] == "needs" && v["paneId"] == "w1:p1" && memory_item(v).is_none()
    })
    .await;
    h.ok(
        "pane.send_text",
        json!({"pane_id": "w1:p1", "text": "echo STILL_$((40+2))\n"}),
    )
    .await;
    h.wait_text("w1:p1", "STILL_42").await;
}
