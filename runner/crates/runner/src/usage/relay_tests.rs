use super::*;
use serde_json::json;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::mpsc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn signals(s: &[&str]) -> BTreeSet<String> {
    s.iter().map(|x| x.to_string()).collect()
}

fn item(signal: &'static str, n: usize) -> Item {
    Item {
        signal,
        content_type: Some("application/x-protobuf".into()),
        encoding: None,
        body: vec![7; n],
    }
}

#[test]
fn a_profile_telemetry_block_is_read_strictly() {
    let s = parse(&json!({
        "endpoint": "https://otel.example.com/",
        "headers": {"x-api-key": {"secret": "OTLP_TOKEN", "prefix": "Key "}, "x-team": {"value": "core"}},
        "signals": ["logs", "metrics"],
        "resource": {"team": "core"},
        "lock": true,
    }))
    .unwrap();
    assert_eq!(s.endpoint, "https://otel.example.com");
    assert_eq!(s.signals, signals(&["logs", "metrics"]));
    assert_eq!(s.secrets(), vec!["OTLP_TOKEN".to_string()]);
    let h = s.resolve(|n| (n == "OTLP_TOKEN").then(|| "t0k".to_string())).unwrap();
    assert!(h.contains(&("x-api-key".into(), "Key t0k".into())), "{h:?}");
    assert!(h.contains(&("x-team".into(), "core".into())), "{h:?}");
    assert_eq!(s.resolve(|_| None), None, "a missing secret resolves nothing");

    // A field a newer profile adds is refused by name, never ignored.
    let e = parse(&json!({"endpoint": "https://o.example.com", "signals": ["metrics"], "compression": "zstd"}))
        .unwrap_err();
    assert!(
        e.contains("telemetry.compression") && e.contains("unknown field"),
        "{e}"
    );
    let e = parse(&json!({"endpoint": "https://o.example.com", "signals": ["metrics"], "headers": {"a": {"secret": "S", "via": 1}}})).unwrap_err();
    assert!(e.contains("telemetry.headers.a.via"), "{e}");
    // http only to this machine; no userinfo; no headers the relay owns; known signals.
    for bad in [
        json!({"endpoint": "http://otel.example.com", "signals": ["metrics"]}),
        json!({"endpoint": "https://u:p@otel.example.com", "signals": ["metrics"]}),
        json!({"endpoint": "ftp://otel.example.com", "signals": ["metrics"]}),
        json!({"endpoint": "https://o.example.com", "signals": []}),
        json!({"endpoint": "https://o.example.com", "signals": ["profiles"]}),
        json!({"endpoint": "https://o.example.com", "signals": ["metrics"], "headers": {"Host": {"value": "x"}}}),
        json!({"endpoint": "https://o.example.com", "signals": ["metrics"], "headers": {"a": {"value": "x\r\ny: z"}}}),
    ] {
        assert!(parse(&bad).is_err(), "{bad}");
    }
    assert!(parse(&json!({"endpoint": "http://127.0.0.1:4318", "signals": ["traces"]})).is_ok());
    assert!(parse(&json!({"endpoint": "http://localhost:4318", "signals": ["traces"]})).is_ok());
}

#[test]
fn the_queue_is_bounded_and_drops_the_oldest() {
    let r = Relay::default(); // no forwarder: everything stays queued
    assert!(!r.push(item("metrics", 1)), "off: not taken");
    assert_eq!(r.stats(), None);
    r.set_waiting(signals(&["metrics", "logs"]));
    assert!(r.accepting());
    for _ in 0..QUEUE_ITEMS + 5 {
        assert!(r.push(item("metrics", 1)));
    }
    let s = r.stats().unwrap();
    assert_eq!((s.queued, s.dropped), (QUEUE_ITEMS, 5));
    // A signal the profile does not send is taken and not kept or counted.
    assert!(r.push(item("traces", 1)));
    assert_eq!(r.stats().unwrap().dropped, 5);

    let r = Relay::default();
    r.set_waiting(signals(&["logs"]));
    for _ in 0..9 {
        r.push(item("logs", 1024 * 1024));
    }
    let s = r.stats().unwrap();
    assert_eq!((s.queued, s.dropped), (8, 1), "8 MiB at most");

    // Unavailable: what is queued and what comes is dropped, and the reason is said.
    r.set_unavailable(format!("{TOKEN_UNAVAILABLE}: denied"));
    r.push(item("logs", 1));
    let s = r.stats().unwrap();
    assert_eq!((s.queued, s.dropped), (0, 10));
    assert!(s.last_error.unwrap().starts_with(TOKEN_UNAVAILABLE));
    r.set_off();
    assert!(!r.accepting());
}

#[test]
fn retries_back_off_to_five_minutes_and_honour_retry_after() {
    assert_eq!(next_wait(None, None), Duration::from_secs(1));
    assert_eq!(next_wait(Some(Duration::from_secs(4)), None), Duration::from_secs(8));
    assert_eq!(next_wait(Some(Duration::from_secs(200)), None), BACKOFF_MAX);
    assert_eq!(
        next_wait(Some(Duration::from_secs(8)), Some(Duration::from_secs(3))),
        Duration::from_secs(3)
    );
    assert_eq!(next_wait(None, Some(Duration::from_secs(3600))), BACKOFF_MAX);
}

#[test]
fn a_retried_export_is_sent_again_and_a_refused_one_dropped() {
    let tries = Arc::new(Mutex::new(0u32));
    let t = tries.clone();
    let r = Relay::start_with(move |_, _, it| {
        let mut n = t.lock().unwrap();
        *n += 1;
        match (*n, it.body.len()) {
            (1, _) => Sent::Retry {
                why: "collector answered 503".into(),
                after: Some(Duration::ZERO),
            },
            (_, 2) => Sent::Refused("collector answered 400".into()),
            _ => Sent::Ok,
        }
    });
    r.set_on("https://o.example.com".into(), vec![], signals(&["metrics"]));
    r.push(item("metrics", 1));
    r.push(item("metrics", 2));
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while r.stats().unwrap().forwarded + r.stats().unwrap().dropped < 2 && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    let s = r.stats().unwrap();
    assert_eq!((s.forwarded, s.retried, s.dropped, s.queued), (1, 1, 1, 0), "{s:?}");
    assert_eq!(s.last_error.as_deref(), Some("collector answered 400"));
    r.stop();
}

/// One request a collector got: its head lines and body.
type Got = (Vec<String>, Vec<u8>);

/// A collector on loopback: each request's head lines and body.
fn collector() -> (u16, mpsc::Receiver<Got>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut head = vec![];
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push(line.trim_end().to_string());
            }
            let n: usize = head
                .iter()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap_or(0);
            let mut body = vec![0; n];
            r.read_exact(&mut body).unwrap();
            let mut w = s;
            let _ = w.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = tx.send((head, body));
        }
    });
    (port, rx)
}

async fn send(port: u16, req: &[u8]) -> String {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(req).await.unwrap();
    let mut out = vec![];
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).into_owned()
}

fn raw(path: &str, auth: Option<&str>, extra: &str, body: &[u8]) -> Vec<u8> {
    let mut v = format!(
        "POST {path} HTTP/1.1\r\nHost: x\r\n{}{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
        auth.map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default(),
        body.len()
    )
    .into_bytes();
    v.extend_from_slice(body);
    v
}

#[tokio::test]
async fn token_less_exports_are_forwarded_with_the_stored_headers_proof_otlp_relay() {
    // proof:setup-profiles/otlp-relay
    let (cport, got) = collector();
    let dir = tempfile::tempdir().unwrap();
    let b = super::super::otlp::bind(dir.path()).unwrap();
    let token = b.target.token.clone();
    let port: u16 = b
        .target
        .endpoint
        .trim_start_matches("http://127.0.0.1:")
        .trim_end_matches("/v1/metrics")
        .parse()
        .unwrap();
    let relay = Relay::start();
    let (tx, mut metered) = tokio::sync::mpsc::unbounded_channel();
    super::super::otlp::serve(b, relay.clone(), move |p| {
        let _ = tx.send(p);
    })
    .unwrap();
    let pb: Vec<u8> = vec![0x0a, 0x00, 0xff, 0x1f, 0x8b, 0x00];

    // Telemetry off: a token-less export is refused, as before the relay.
    let off = send(
        port,
        &raw("/v1/logs", None, "Content-Type: application/x-protobuf\r\n", &pb),
    )
    .await;
    assert!(off.starts_with("HTTP/1.1 401"), "{off}");

    relay.set_on(
        format!("http://127.0.0.1:{cport}"),
        vec![("x-api-key".into(), "relay-key".into())],
        signals(&["metrics", "logs"]),
    );
    // No token: forwarded byte for byte, gzip passed through, the stored header added.
    let ok = send(
        port,
        &raw(
            "/v1/logs",
            None,
            "Content-Type: application/x-protobuf\r\nContent-Encoding: gzip\r\n",
            &pb,
        ),
    )
    .await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    let (head, body) = got.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(head[0], "POST /v1/logs HTTP/1.1");
    let has = |h: &str| head.iter().any(|l| l.eq_ignore_ascii_case(h));
    assert!(has("x-api-key: relay-key"), "{head:?}");
    assert!(
        has("content-encoding: gzip") && has("content-type: application/x-protobuf"),
        "{head:?}"
    );
    assert_eq!(body, pb);

    // Never metered without the token, even as JSON metrics.
    let json_metrics = br#"{"resourceMetrics":[]}"#;
    let fw = send(
        port,
        &raw("/v1/metrics", None, "Content-Type: application/json\r\n", json_metrics),
    )
    .await;
    assert!(fw.starts_with("HTTP/1.1 200"), "{fw}");
    assert_eq!(got.recv_timeout(Duration::from_secs(10)).unwrap().1, json_metrics);
    assert!(metered.try_recv().is_err());

    // A wrong token is refused even while the relay forwards.
    let wrong = send(port, &raw("/v1/logs", Some(&"0".repeat(64)), "", &pb)).await;
    assert!(wrong.starts_with("HTTP/1.1 401"), "{wrong}");
    // The right token: metered, and forwarded too.
    let tokened = send(
        port,
        &raw(
            "/v1/metrics",
            Some(&token),
            "Content-Type: application/json\r\n",
            json_metrics,
        ),
    )
    .await;
    assert!(tokened.starts_with("HTTP/1.1 200"), "{tokened}");
    assert_eq!(got.recv_timeout(Duration::from_secs(10)).unwrap().1, json_metrics);
    // Traces are not in the profile's signals: taken, not sent.
    let tr = send(port, &raw("/v1/traces", None, "", &pb)).await;
    assert!(tr.starts_with("HTTP/1.1 200"), "{tr}");
    assert!(got.recv_timeout(Duration::from_millis(300)).is_err());

    let s = relay.stats().unwrap();
    assert_eq!((s.forwarded, s.dropped), (3, 0), "{s:?}");
    // The header value never reaches what the receiver answers.
    assert!(!ok.contains("s3cret") && !tokened.contains("s3cret"));
    relay.stop();
}

// ── the agents' env (item telemetry-env-inject) ─────────────────────────────
use crate::plugin::AgentPlugin;

#[test]
fn agent_launch_reads_the_profile_block_proof_setup_profiles_telemetry_env_inject() {
    // proof:setup-profiles/telemetry-env-inject
    let t = serde_json::json!({
        "endpoint": "https://otlp.example.invalid",
        "signals": ["metrics", "logs"],
        "resource": { "deployment.environment": "prod", "team": "a,b=c d" },
        "options": { "logPrompts": true, "logToolDetails": false },
    });
    let spec = parse(&t).unwrap();
    let at = "http://127.0.0.1:4318/v1/metrics";
    let l = super::super::relay_daemon::agent_launch(&t, &spec, at, "m-1");
    assert_eq!(l.endpoint, "http://127.0.0.1:4318");
    let claude = crate::plugin::claude();
    let env = claude.manifest().telemetry.as_ref().unwrap().launch_env(&l);
    assert_eq!(env["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
    assert_eq!(env["OTEL_EXPORTER_OTLP_ENDPOINT"], "http://127.0.0.1:4318");
    assert_eq!(env["OTEL_METRICS_EXPORTER"], "otlp");
    assert_eq!(env["OTEL_LOGS_EXPORTER"], "otlp");
    assert_eq!(env["OTEL_LOG_USER_PROMPTS"], "1");
    assert!(!env.contains_key("OTEL_TRACES_EXPORTER"));
    assert!(!env.contains_key("OTEL_LOG_TOOL_DETAILS"));
    assert_eq!(
        env["OTEL_RESOURCE_ATTRIBUTES"],
        "deployment.environment=prod,team=a%2Cb%3Dc%20d,tmuxedo.machine.id=m-1"
    );
    // Before the welcome there is no machine id, and nothing else: no empty list.
    let mut bare = t.clone();
    bare.as_object_mut().unwrap().remove("resource");
    let l = super::super::relay_daemon::agent_launch(&bare, &spec, at, "");
    let env = claude.manifest().telemetry.as_ref().unwrap().launch_env(&l);
    assert!(!env.contains_key("OTEL_RESOURCE_ATTRIBUTES"));
}

/// The shim exports the env itself, yields to telemetry the person exports, and
/// the usage settings stop turning logs off without losing what meters.
#[cfg(unix)]
#[test]
fn claude_shim_and_settings_carry_the_telemetry_env_proof_setup_profiles_telemetry_env_inject() {
    // proof:setup-profiles/telemetry-env-inject
    use crate::platform::set_mode;
    let d = tempfile::tempdir().unwrap();
    let exe = std::path::Path::new("/opt/t/runner");
    let mut host = crate::plugin::Host::builtin();
    host.hook_exe = Some(exe.into());
    host.otlp = Some(crate::usage::otlp::Target {
        endpoint: "http://127.0.0.1:4318/v1/metrics".into(),
        token: "tok".into(),
    });
    host.set_usage("claude", true);
    let shim_dir = host.install(d.path(), exe, &[]).unwrap();
    let shim = shim_dir.join("claude");
    let before = std::fs::read_to_string(&shim).unwrap();
    let real = d.path().join("real");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(
        real.join("claude"),
        "#!/bin/sh\necho \"${CLAUDE_CODE_ENABLE_TELEMETRY-no} ${OTEL_EXPORTER_OTLP_ENDPOINT-no}\"\n",
    )
    .unwrap();
    set_mode(real.join("claude"), 0o755).unwrap();
    let run = |own: &[(&str, &str)]| {
        let out = std::process::Command::new(&shim)
            .env_clear()
            .env(
                "PATH",
                format!("{}:{}:/usr/bin:/bin", shim_dir.display(), real.display()),
            )
            .envs(own.iter().copied())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let settings = |host: &crate::plugin::Host| -> serde_json::Value {
        let p = host.get("claude").unwrap();
        let gen = crate::plugin::gen_paths(p.as_ref(), d.path());
        serde_json::from_slice(&std::fs::read(&gen["hook-settings"]).unwrap()).unwrap()
    };
    assert_eq!(settings(&host)["env"]["OTEL_LOGS_EXPORTER"], "none");
    assert_eq!(run(&[]), "no no");

    let launch = crate::plugin::TelemetryLaunch {
        endpoint: "http://127.0.0.1:4318".into(),
        signals: ["metrics".to_string(), "logs".to_string()].into(),
        ..Default::default()
    };
    assert!(host.set_telemetry(Some(launch.clone())));
    assert!(!host.set_telemetry(Some(launch)), "unchanged");
    host.write_shims(d.path(), &[]).unwrap();
    host.write_settings(d.path()).unwrap();
    assert_eq!(run(&[]), "1 http://127.0.0.1:4318");
    // Exported in the person's rc file, where the runner cannot see it.
    assert_eq!(run(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://mine")]), "no http://mine");

    let s = settings(&host);
    assert!(s["env"].get("OTEL_LOGS_EXPORTER").is_none(), "{s}");
    assert_eq!(s["env"]["CLAUDE_CODE_ENABLE_TELEMETRY"], "1", "metering stays on");
    assert_eq!(s["env"]["OTEL_EXPORTER_OTLP_HEADERS"], "Authorization=Bearer tok");
    assert!(host.otlp_env_for("claude").unwrap().get("OTEL_LOGS_EXPORTER").is_none());
    // A plugin without [telemetry] gets nothing; nor does the person's own telemetry.
    assert!(host.telemetry_env_for("codex").is_none());
    host.otlp_theirs.insert("claude".into());
    assert!(host.telemetry_env_for("claude").is_none());
    host.otlp_theirs.clear();
    // Off: the shim is the one before.
    assert!(host.set_telemetry(None));
    host.write_shims(d.path(), &[]).unwrap();
    assert_eq!(std::fs::read_to_string(&shim).unwrap(), before);
}
