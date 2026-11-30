//! Live view through the gateway, in process (docs/design/live-view.md): a
//! real holder, the runner daemon with the test pattern on, and a fake
//! gateway. Pictures flow only while the gateway says somebody watches,
//! input needs control, a pointer-down shows as a red dot, and a stream
//! nobody watches ends with `live_end`.

// Unix: this suite drives the runner through Unix sockets, `sh` scripts and
// file modes; the Windows runner is checked by the unit tests that build there.
#![cfg(unix)]

mod common;

use common::{options, start_holder, FakeGateway};
use serde_json::json;
use std::time::Duration;
use tmuxedo_runner::daemon;

const S: Duration = Duration::from_secs(10);

/// The colour of pixel (x, y) of an uncompressed 8-bit BMP.
fn pixel(bmp: &[u8], x: usize, y: usize) -> (u8, u8, u8) {
    let w = i32::from_le_bytes(bmp[18..22].try_into().unwrap()) as usize;
    let h = i32::from_le_bytes(bmp[22..26].try_into().unwrap()) as usize;
    let off = u32::from_le_bytes(bmp[10..14].try_into().unwrap()) as usize;
    let stride = w.div_ceil(4) * 4;
    let idx = bmp[off + (h - 1 - y) * stride + x] as usize;
    let p = 54 + idx * 4;
    (bmp[p + 2], bmp[p + 1], bmp[p])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_test_pattern_streams_echoes_input_and_idles_out() {
    let dir = common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let mut opts = options(dir.path(), &gw.url, holder);
    opts.live.test_source = true;
    opts.live.idle_no_viewer = Duration::from_millis(600);
    let task = tokio::spawn(daemon::run(opts));
    let mut c = gw.accept(S).await.expect("runner dials out");
    let hello = c.hello(S).await;
    assert!(hello.to_string().contains("\"live\""), "the hello offers live: {hello}");

    c.send(json!({"t":"req","id":"a","method":"live.open","params":{"source":"test:pattern"}}))
        .await;
    let r = c.res("a").await;
    let stream = r["result"]["stream"].as_str().expect("a stream").to_owned();

    // Nobody watches yet: no pictures. Then one viewer: pictures arrive.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(c.lives.is_empty());
    c.send(json!({"t":"live_viewers","stream":stream,"n":1})).await;
    let f = c.live(S, |f| f.stream == stream).await;
    assert!(f.key);
    assert_eq!(&f.payload[..2], b"BM");

    // Input before control is refused; with control the click is drawn.
    let click = json!({"stream":stream,"events":[{"type":"pointer","action":"down","x":0.25,"y":0.5}]});
    c.send(json!({"t":"req","id":"b","method":"live.input","params":click}))
        .await;
    assert_eq!(c.res("b").await["error"]["code"], "control_required");
    c.send(json!({"t":"req","id":"c","method":"live.control","params":{"stream":stream,"on":true}}))
        .await;
    assert_eq!(c.res("c").await["result"]["control"], true);
    c.send(json!({"t":"req","id":"d","method":"live.input","params":click}))
        .await;
    assert_eq!(c.res("d").await["result"]["accepted"], 1);
    c.live(S, |f| pixel(&f.payload, 80, 90) == (255, 0, 0)).await;

    // The viewer leaves: the stream ends after the no-viewer idle time.
    c.send(json!({"t":"live_viewers","stream":stream,"n":0})).await;
    let end = c.text_t(S, "live_end").await;
    assert_eq!(end, json!({"t":"live_end","stream":stream,"reason":"idle_viewer"}));
    c.send(json!({"t":"req","id":"e","method":"live.close","params":{"stream":stream}}))
        .await;
    assert_eq!(c.res("e").await["error"]["code"], "stream_not_found");
    task.abort();
}

/// The Live tools (design §6): an agent on the machine sees only a watched
/// stream, controls it only after the owner's switch (which comes through the
/// gateway, never the local socket), and each input it sends is reported to
/// the gateway for the audit and drawn like a person's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_controls_a_stream_only_when_let() {
    let dir = common::tempdir();
    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let mut opts = options(dir.path(), &gw.url, holder);
    opts.live.test_source = true;
    // As on a real runner: control comes from the gateway only.
    opts.live.local_control = false;
    let sock = opts.runner_socket.clone();
    let task = tokio::spawn(daemon::run(opts));
    let mut c = gw.accept(S).await.expect("runner dials out");
    c.hello(S).await;
    let local = |method: &str, params: serde_json::Value| {
        let req = json!({"id": "x", "method": method, "params": params});
        let sock = sock.clone();
        async move { common::call_once(&sock, &req).await }
    };
    let tool =
        |name: &str, args: serde_json::Value| local("live.tool", json!({"tool": name, "args": args, "agent": "w1:p1"}));

    c.send(json!({"t":"req","id":"a","method":"live.open","params":{"source":"test:pattern"}}))
        .await;
    let stream = c.res("a").await["result"]["stream"].as_str().unwrap().to_owned();
    // Not watched: no screenshot.
    let r = tool("live_screenshot", json!({"source": "test:pattern"})).await;
    assert_eq!(r["error"]["code"], "not_watched", "{r}");
    c.send(json!({"t":"live_viewers","stream":stream,"n":1})).await;
    // live_viewers arrives on the gateway socket and the tool call on the local
    // one, so the runner may not have counted the viewer yet: retry briefly.
    let t = std::time::Instant::now();
    let r = loop {
        let r = tool("live_screenshot", json!({"source": "test:pattern", "max_px": 160})).await;
        if r["error"]["code"] != "not_watched" || t.elapsed() > std::time::Duration::from_secs(5) {
            break r;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(
        (r["result"]["width"].clone(), r["result"]["height"].clone()),
        (json!(160), json!(90)),
        "{r}"
    );
    // The switch is off: no input. And the agent cannot turn it on itself.
    let r = tool("live_tap", json!({"x": 40, "y": 45})).await;
    assert_eq!(r["error"]["code"], "control_off", "{r}");
    for m in ["live.agents", "live.control"] {
        let r = local(m, json!({"stream": stream, "on": true})).await;
        assert_eq!(r["error"]["code"], "forbidden", "{m}: {r}");
    }
    // The owner lets agents in (through the gateway): the tap lands as a dot
    // at the mapped pixel, and the gateway hears of it.
    c.send(json!({"t":"req","id":"b","method":"live.agents","params":{"stream":stream,"on":true}}))
        .await;
    assert_eq!(c.res("b").await["result"]["agents"], true);
    let r = tool("live_tap", json!({"x": 40, "y": 45})).await;
    assert!(r["result"]["text"].as_str().is_some(), "{r}");
    let audit = c.text_t(S, "live_agent").await;
    assert_eq!(
        audit,
        json!({"t":"live_agent","stream":stream,"tool":"live_tap","agent":"w1:p1"})
    );
    c.live(S, |f| pixel(&f.payload, 80, 90) == (255, 0, 0)).await;
    // The owner takes control: the agent waits.
    c.send(json!({"t":"req","id":"c","method":"live.control","params":{"stream":stream,"on":true}}))
        .await;
    assert_eq!(c.res("c").await["result"]["control"], true);
    let r = tool("live_key", json!({"key": "Enter"})).await;
    assert_eq!(r["error"]["code"], "paused", "{r}");
    task.abort();
}
