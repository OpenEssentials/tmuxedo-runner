//! The preview worker against real sockets: the test process is the "pane"
//! (its own pid is the pane's pid), so a listener it opens is offered.

use super::*;
use serde_json::Value;
use tokio::net::TcpListener;

fn opts() -> Options {
    Options {
        enabled: true,
        max_streams: 20,
        rate: 100,
        max_response: 10_000_000,
        idle: Duration::from_secs(120),
        interval: Duration::from_millis(50),
        gone_after: 2,
        proc_root: PathBuf::from("/proc"),
    }
}

struct Gw {
    w: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Message>,
}

impl Gw {
    async fn start(o: Options, panes: Vec<(String, u32)>) -> Self {
        let w = spawn(o);
        let (tx, rx) = mpsc::channel(4096);
        w.send(Msg::Link(Some(tx))).await.unwrap();
        w.send(Msg::Welcomed).await.unwrap();
        w.send(Msg::Panes(panes)).await.unwrap();
        Self { w, rx }
    }
    /// The next text frame matching `pred` (binary frames are skipped), or panic after 5 s.
    async fn text(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        let until = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let m = tokio::time::timeout_at(until, self.rx.recv())
                .await
                .expect("timed out")
                .expect("closed");
            if let Message::Text(t) = m {
                let v: Value = serde_json::from_str(&t).unwrap();
                if pred(&v) {
                    return v;
                }
            }
        }
    }
    /// Every frame for `stream` until its preview_end: (bytes, end reason).
    async fn drain(&mut self, stream: u32, ack: bool) -> (Vec<u8>, String) {
        let mut body = Vec::new();
        let until = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let m = tokio::time::timeout_at(until, self.rx.recv())
                .await
                .expect("timed out")
                .expect("closed");
            match m {
                Message::Binary(b) => {
                    let f = PreviewFrame::decode(&b).unwrap();
                    if f.stream != stream {
                        continue;
                    }
                    assert_eq!(f.offset, body.len() as u64);
                    body.extend_from_slice(&f.payload);
                    if ack {
                        self.ctl(PreviewCtl::Ack {
                            stream,
                            offset: body.len() as u64,
                        })
                        .await;
                    }
                }
                Message::Text(t) => {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    if v["t"] == "preview_end" && v["stream"] == stream {
                        return (body, v["reason"].as_str().unwrap().to_string());
                    }
                }
                _ => {}
            }
        }
    }
    async fn ctl(&self, c: PreviewCtl) {
        self.w.send(Msg::Ctl(c)).await.unwrap();
    }
    async fn open(&mut self, stream: u32, session: &str, port: u16) -> Value {
        self.ctl(PreviewCtl::Open {
            stream,
            session: session.into(),
            port,
            ws: false,
        })
        .await;
        self.text(|v| v["t"] == "preview_opened" && v["stream"] == stream).await
    }
    async fn data(&self, stream: u32, b: &[u8]) {
        self.w
            .send(Msg::Data(PreviewFrame {
                stream,
                session: "w1:p1".into(),
                offset: 0,
                payload: b.to_vec(),
            }))
            .await
            .unwrap();
    }
}

fn me() -> Vec<(String, u32)> {
    vec![("w1:p1".into(), std::process::id())]
}

/// A one-shot HTTP-ish server: reads a request head, answers `reply`, closes.
async fn serve(l: TcpListener, reply: Vec<u8>) {
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let reply = reply.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut got = Vec::new();
                while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = s.write_all(&reply).await;
            });
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offers_a_session_port_and_proxies_a_request() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    serve(
        l,
        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nhi".to_vec(),
    )
    .await;
    let mut gw = Gw::start(opts(), me()).await;
    let a = gw.text(|v| v["t"] == "preview_available" && v["port"] == port).await;
    assert_eq!(a["session"], "w1:p1");
    assert_eq!(gw.open(1, "w1:p1", port).await["ok"], true);
    gw.data(1, b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
    let (body, reason) = gw.drain(1, true).await;
    assert!(String::from_utf8_lossy(&body).ends_with("\r\n\r\nhi"));
    assert_eq!(reason, "closed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refuses_what_is_not_offered() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let mut gw = Gw::start(opts(), me()).await;
    gw.text(|v| v["t"] == "preview_available" && v["port"] == port).await;
    // Another session, a port nobody offered: no connect is made.
    assert_eq!(gw.open(1, "w9:p9", port).await["code"], "not_offered");
    assert_eq!(gw.open(2, "w1:p1", 1).await["code"], "not_offered");
    drop(l);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_outside_every_session_is_never_offered() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    // The "pane" is a child process; the listener belongs to its parent (us).
    let mut child = std::process::Command::new("sleep").arg("5").spawn().unwrap();
    let mut gw = Gw::start(opts(), vec![("w1:p1".into(), child.id())]).await;
    // A few scans go by without an offer for it.
    let r = tokio::time::timeout(
        Duration::from_millis(600),
        gw.text(|v| v["t"] == "preview_available" && v["port"] == port),
    )
    .await;
    assert!(r.is_err(), "offered a port outside the session");
    assert_eq!(gw.open(1, "w1:p1", port).await["code"], "not_offered");
    let _ = child.kill();
    let _ = child.wait();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stream_and_rate_caps() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    // Accepts and never answers: streams stay open (a slow-loris client's).
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = l.accept().await {
            held.push(s);
        }
    });
    let mut gw = Gw::start(
        Options {
            max_streams: 2,
            rate: 3,
            ..opts()
        },
        me(),
    )
    .await;
    gw.text(|v| v["t"] == "preview_available" && v["port"] == port).await;
    assert_eq!(gw.open(1, "w1:p1", port).await["ok"], true);
    assert_eq!(gw.open(2, "w1:p1", port).await["ok"], true);
    assert_eq!(gw.open(3, "w1:p1", port).await["code"], "too_many_streams");
    gw.ctl(PreviewCtl::End {
        stream: 1,
        reason: "closed".into(),
    })
    .await;
    // A slot is free again, but the bucket (3 a second) is spent.
    assert_eq!(gw.open(4, "w1:p1", port).await["ok"], true);
    gw.ctl(PreviewCtl::End {
        stream: 4,
        reason: "closed".into(),
    })
    .await;
    assert_eq!(gw.open(5, "w1:p1", port).await["code"], "rate_limited");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_response_over_the_cap_is_cut() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    serve(l, vec![b'x'; 300_000]).await;
    let mut gw = Gw::start(
        Options {
            max_response: 100_000,
            ..opts()
        },
        me(),
    )
    .await;
    gw.text(|v| v["t"] == "preview_available" && v["port"] == port).await;
    gw.open(1, "w1:p1", port).await;
    gw.data(1, b"GET / HTTP/1.1\r\n\r\n").await;
    let (body, reason) = gw.drain(1, true).await;
    assert_eq!(reason, "too_large");
    assert!(body.len() <= 100_000 + READ_CHUNK);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waits_for_acks_beyond_the_window() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    serve(l, vec![b'y'; 3 * 1024 * 1024]).await;
    let mut gw = Gw::start(opts(), me()).await;
    gw.text(|v| v["t"] == "preview_available" && v["port"] == port).await;
    gw.open(1, "w1:p1", port).await;
    gw.data(1, b"GET / HTTP/1.1\r\n\r\n").await;
    // Without acks the runner stops at the window.
    let mut got = 0u64;
    while let Ok(Some(m)) = tokio::time::timeout(Duration::from_millis(400), gw.rx.recv()).await {
        if let Message::Binary(b) = m {
            got += PreviewFrame::decode(&b).unwrap().payload.len() as u64;
        }
    }
    assert!(got <= wire::WINDOW + READ_CHUNK as u64, "sent {got} unacknowledged");
    assert!(got >= wire::WINDOW - READ_CHUNK as u64);
    gw.ctl(PreviewCtl::Ack { stream: 1, offset: got }).await;
    // The rest arrives once acknowledged (drain acks as it goes; offsets continue).
    let mut total = got;
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let m = tokio::time::timeout_at(until, gw.rx.recv()).await.unwrap().unwrap();
        match m {
            Message::Binary(b) => {
                let f = PreviewFrame::decode(&b).unwrap();
                assert_eq!(f.offset, total);
                total += f.payload.len() as u64;
                gw.ctl(PreviewCtl::Ack {
                    stream: 1,
                    offset: total,
                })
                .await;
            }
            Message::Text(t) if t.contains("preview_end") => break,
            _ => {}
        }
    }
    assert_eq!(total, 3 * 1024 * 1024);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_port_is_gone_and_its_streams_end() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let (s, _) = l.accept().await.unwrap();
        let _ = stop_rx.await;
        drop(l); // the port closes; the accepted connection stays open
        tokio::time::sleep(Duration::from_secs(10)).await;
        drop(s);
    });
    let mut gw = Gw::start(opts(), me()).await;
    gw.text(|v| v["t"] == "preview_available" && v["port"] == port).await;
    assert_eq!(gw.open(1, "w1:p1", port).await["ok"], true);
    stop_tx.send(()).unwrap();
    gw.text(|v| v["t"] == "preview_gone" && v["port"] == port).await;
    let (_, reason) = gw.drain(1, false).await;
    assert_eq!(reason, "gone");
    assert_eq!(gw.open(2, "w1:p1", port).await["code"], "not_offered");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resends_offers_after_welcome_and_says_nothing_before() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let mut gw = Gw::start(opts(), me()).await;
    gw.text(|v| v["t"] == "preview_available" && v["port"] == port).await;
    let (tx, mut rx) = mpsc::channel(64);
    gw.w.send(Msg::Link(Some(tx))).await.unwrap();
    // Before the welcome: nothing.
    assert!(tokio::time::timeout(Duration::from_millis(200), rx.recv())
        .await
        .is_err());
    gw.w.send(Msg::Welcomed).await.unwrap();
    let until = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let m = tokio::time::timeout_at(until, rx.recv()).await.unwrap().unwrap();
        if let Message::Text(t) = m {
            let v: Value = serde_json::from_str(&t).unwrap();
            if v["t"] == "preview_available" && v["port"] == port {
                break;
            }
        }
    }
    drop(l);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn place_rides_along_and_an_agent_ask_marks_the_offer() {
    let w = spawn(opts());
    let (tx, rx) = mpsc::channel(4096);
    w.send(Msg::Link(Some(tx))).await.unwrap();
    w.send(Msg::Welcomed).await.unwrap();
    w.send(Msg::Places([("w1:p1".to_string(), "shop".to_string())].into()))
        .await
        .unwrap();
    // Asked before the port listens: kept, and applied when it appears.
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let (r, early) = tokio::sync::oneshot::channel();
    w.send(Msg::Ask {
        session: "w1:p1".into(),
        port,
        name: Some("storybook\u{7}".into()),
        reply: Some(r),
    })
    .await
    .unwrap();
    assert!(!early.await.unwrap(), "not offered yet");
    w.send(Msg::Panes(me())).await.unwrap();
    let mut gw = Gw { w, rx };
    let a = gw.text(|v| v["t"] == "preview_available" && v["port"] == port).await;
    assert_eq!(a["place"], "shop");
    assert_eq!(a["asked"], true);
    assert_eq!(a["name"], "storybook");

    // Asked once offered: said again with `asked`; an ask never offers a port that is not listening.
    let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port2 = l2.local_addr().unwrap().port();
    let b = gw.text(|v| v["t"] == "preview_available" && v["port"] == port2).await;
    assert!(b.get("asked").is_none());
    let (r, now) = tokio::sync::oneshot::channel();
    gw.w.send(Msg::Ask {
        session: "w1:p1".into(),
        port: port2,
        name: None,
        reply: Some(r),
    })
    .await
    .unwrap();
    assert!(now.await.unwrap());
    let c = gw
        .text(|v| v["t"] == "preview_available" && v["port"] == port2 && v["asked"] == true)
        .await;
    assert_eq!(c["place"], "shop");
    let (r, never) = tokio::sync::oneshot::channel();
    gw.w.send(Msg::Ask {
        session: "w9:p9".into(),
        port: port2,
        name: None,
        reply: Some(r),
    })
    .await
    .unwrap();
    assert!(!never.await.unwrap());
    drop((l, l2));
}
