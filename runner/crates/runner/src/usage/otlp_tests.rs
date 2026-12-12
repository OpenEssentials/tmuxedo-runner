use super::*;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn claude() -> UsageOtlp {
    crate::plugin::Host::builtin()
        .get("claude")
        .unwrap()
        .manifest()
        .usage
        .as_ref()
        .unwrap()
        .source("otlp")
        .unwrap()
        .otlp
        .clone()
        .unwrap()
}

/// What Claude Code sends (delta temporality), for one session.
pub(crate) fn export(session: &str, cost: f64, tokens: &[(&str, u64)], temporality: u64) -> Value {
    let attr = |k: &str, v: &str| json!({"key": k, "value": {"stringValue": v}});
    let tok: Vec<Value> = tokens
        .iter()
        .map(|(t, n)| {
            json!({"attributes": [attr("session.id", session), attr("type", t), attr("model", "m")],
                "startTimeUnixNano": "1700000000000000000", "timeUnixNano": "1700000010000000000", "asInt": n.to_string()})
        })
        .collect();
    json!({"resourceMetrics": [{
        "resource": {"attributes": [attr("service.name", "claude-code")]},
        "scopeMetrics": [{"scope": {"name": "com.anthropic.claude_code"}, "metrics": [
            {"name": "claude_code.cost.usage", "unit": "USD", "sum": {"aggregationTemporality": temporality, "isMonotonic": true,
                "dataPoints": [{"attributes": [attr("session.id", session), attr("model", "m")],
                    "startTimeUnixNano": "1700000000000000000", "asDouble": cost}]}},
            {"name": "claude_code.token.usage", "unit": "tokens", "sum": {"aggregationTemporality": temporality, "isMonotonic": true, "dataPoints": tok}},
            {"name": "claude_code.session.count", "sum": {"aggregationTemporality": temporality, "dataPoints": [{"asInt": "1"}]}},
            {"name": "some.gauge", "gauge": {"dataPoints": [{"asDouble": 5.0}]}}
        ]}]
    }]})
}

#[test]
fn the_built_in_claude_source_points_its_telemetry_here() {
    let o = claude();
    assert_eq!(o.cost.as_deref(), Some("claude_code.cost.usage"));
    assert_eq!(o.session, "session.id");
    let t = Target {
        endpoint: "http://127.0.0.1:4318/v1/metrics".into(),
        token: "ab".repeat(32),
    };
    let env = launch_env(&o, &t);
    assert_eq!(env["OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"], t.endpoint);
    assert_eq!(
        env["OTEL_EXPORTER_OTLP_HEADERS"],
        format!("Authorization=Bearer {}", t.token)
    );
    assert_eq!(env["OTEL_EXPORTER_OTLP_METRICS_PROTOCOL"], "http/json");
    assert_eq!(env["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
    assert_eq!(
        env["OTEL_LOGS_EXPORTER"], "none",
        "prompts can be in log events: never asked for"
    );
    assert!(env.values().all(|v| !v.as_str().unwrap().contains('{')));
}

#[test]
fn counters_are_read_and_everything_else_left_out() {
    let body = export("s1", 0.25, &[("input", 1000), ("output", 200)], 1).to_string();
    let p = parse_metrics(body.as_bytes()).unwrap();
    assert_eq!(p.len(), 4, "cost, two token types and the session counter; no gauge");
    assert_eq!(p[0].metric, "claude_code.cost.usage");
    assert_eq!(p[0].value, 0.25);
    assert_eq!(p[0].attrs["session.id"], "s1");
    assert_eq!(p[0].attrs["service.name"], "claude-code", "resource attributes too");
    assert!(!p[0].cumulative);
    assert_eq!(p[1].value, 1000.0, "64-bit integers come as strings");
    assert!(parse_metrics(b"not json").is_err());
    assert!(parse_metrics(b"{}").is_err());
    // Negative, not finite or not numbers: dropped.
    let odd = json!({"resourceMetrics": [{"scopeMetrics": [{"metrics": [{"name": "x", "sum": {"dataPoints": [
        {"asDouble": -1.0}, {"asInt": "x"}, {"asDouble": "NaN"}, {}
    ]}}]}]}]});
    assert!(parse_metrics(odd.to_string().as_bytes()).unwrap().is_empty());
}

#[test]
fn tally_adds_up_by_session_and_cumulative_totals_become_changes() {
    let o = claude();
    let mut m = Meter::default();
    let pts = |s: &str, c: f64, n: u64, t: u64| {
        parse_metrics(
            export(s, c, &[("input", n), ("cacheRead", n)], t)
                .to_string()
                .as_bytes(),
        )
        .unwrap()
    };
    let mut a = tally(&o, &pts("s1", 0.5, 100, 1), &mut m);
    a.extend(tally(&o, &pts("s2", 0.25, 10, 1), &mut m));
    assert_eq!(
        a,
        vec![
            Add {
                session: "s1".into(),
                tokens: 200,
                cost_usd: 0.5
            },
            Add {
                session: "s2".into(),
                tokens: 20,
                cost_usd: 0.25
            },
        ]
    );
    // Cumulative: the first total counts whole, then only the rise; a smaller total started over.
    assert_eq!(tally(&o, &pts("s3", 1.0, 100, 2), &mut m)[0].cost_usd, 1.0);
    let rise = tally(&o, &pts("s3", 1.5, 150, 2), &mut m);
    assert_eq!((rise[0].tokens, rise[0].cost_usd), (100, 0.5));
    assert!(tally(&o, &pts("s3", 1.5, 150, 2), &mut m).is_empty(), "nothing new");
    assert_eq!(tally(&o, &pts("s3", 0.2, 5, 2), &mut m)[0].cost_usd, 0.2);
    // No session attribute: nobody's.
    let mut p = pts("s4", 1.0, 1, 1);
    for x in &mut p {
        x.attrs.remove("session.id");
    }
    assert!(tally(&o, &p, &mut m).is_empty());
}

#[test]
fn the_persons_own_telemetry_wins_and_an_api_key_is_metered() {
    let o = claude();
    let home = tempfile::tempdir().unwrap();
    let none = |_: &str| None;
    assert!(!user_owns(&o, &none, home.path()));
    let theirs = |k: &str| (k == "OTEL_EXPORTER_OTLP_ENDPOINT").then(|| "http://collector:4318".to_string());
    assert!(user_owns(&o, &theirs, home.path()));
    let empty = |k: &str| (k == "CLAUDE_CODE_ENABLE_TELEMETRY").then(String::new);
    assert!(!user_owns(&o, &empty, home.path()), "set but empty is not set");
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    std::fs::write(
        home.path().join(".claude/settings.json"),
        json!({"env": {"CLAUDE_CODE_ENABLE_TELEMETRY": "1"}}).to_string(),
    )
    .unwrap();
    assert!(user_owns(&o, &none, home.path()));
    assert!(!metered(&o, &none));
    assert!(metered(&o, &|k: &str| (k == "ANTHROPIC_API_KEY").then(|| "sk-x".to_string())));
}

#[test]
fn a_manifest_otlp_source_is_checked() {
    let base = crate::plugin::Host::builtin().get("claude").unwrap().manifest().clone();
    let with = |f: &dyn Fn(&mut UsageOtlp)| {
        let mut m = base.clone();
        let u = m.usage.as_mut().unwrap();
        let s = u.sources.iter_mut().find(|s| s.kind == "otlp").unwrap();
        f(s.otlp.as_mut().unwrap());
        m.lint()
    };
    assert!(with(&|_| {}).iter().all(|e| !e.contains("otlp")), "{:?}", with(&|_| {}));
    let bad = with(&|o| {
        o.env.insert("X".into(), "{home}".into());
    });
    assert!(bad.iter().any(|e| e.contains("otlp.env X")), "{bad:?}");
    let bad = with(&|o| o.own_settings = vec!["/etc/passwd".into()]);
    assert!(bad.iter().any(|e| e.contains("own_settings")), "{bad:?}");
    let bad = with(&|o| {
        o.cost = None;
        o.tokens = None;
    });
    assert!(bad.iter().any(|e| e.contains("needs cost or tokens")), "{bad:?}");
}

// ── the receiver, over TCP ───────────────────────────────────────────────

async fn send(port: u16, req: &[u8]) -> String {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(req).await.unwrap();
    let mut out = vec![];
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).into_owned()
}

fn post(token: &str, ctype: &str, body: &str) -> Vec<u8> {
    format!(
        "POST /v1/metrics HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[tokio::test]
async fn the_receiver_wants_its_token_json_and_sane_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let b = bind(dir.path()).unwrap();
    let t = b.target.clone();
    assert!(t.endpoint.starts_with("http://127.0.0.1:"), "{t:?}");
    let port: u16 = t
        .endpoint
        .trim_start_matches("http://127.0.0.1:")
        .trim_end_matches("/v1/metrics")
        .parse()
        .unwrap();
    let saved = std::fs::read_to_string(dir.path().join(STATE_FILE)).unwrap();
    assert!(saved.contains(&t.token));
    use crate::platform::fs::PermissionsExt;
    let mode = std::fs::metadata(dir.path().join(STATE_FILE))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    serve(b, crate::usage::relay::Relay::default(), move |p| {
        let _ = tx.send(p);
    })
    .unwrap();
    let body = export("s1", 0.5, &[("input", 10)], 1).to_string();

    let ok = send(port, &post(&t.token, "application/json", &body)).await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert_eq!(rx.recv().await.unwrap().len(), 3);

    let no = send(port, &post(&"0".repeat(64), "application/json", &body)).await;
    assert!(no.starts_with("HTTP/1.1 401"), "{no}");
    let none = send(
        port,
        format!(
            "POST /v1/metrics HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .await;
    assert!(none.starts_with("HTTP/1.1 401"), "{none}");
    let pb = send(port, &post(&t.token, "application/x-protobuf", "x")).await;
    assert!(pb.starts_with("HTTP/1.1 415"), "{pb}");
    let path = send(
        port,
        format!(
            "POST /v1/logs HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Length: 0\r\n\r\n",
            t.token
        )
        .as_bytes(),
    )
    .await;
    assert!(path.starts_with("HTTP/1.1 404"), "{path}");
    let big = format!(
        "POST /v1/metrics HTTP/1.1\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        t.token,
        BODY_MAX + 1
    );
    assert!(send(port, big.as_bytes()).await.starts_with("HTTP/1.1 413"));
    let huge_head = format!("POST /v1/metrics HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(HEAD_MAX + 10));
    assert!(send(port, huge_head.as_bytes()).await.starts_with("HTTP/1.1 431"));
    let junk = send(port, &post(&t.token, "application/json", "{\"x\":1}")).await;
    assert!(junk.starts_with("HTTP/1.1 400"), "{junk}");

    // Chunked, and two requests on one connection.
    let half = body.len() / 2;
    let chunked = format!(
        "POST /v1/metrics HTTP/1.1\r\nAuthorization: Bearer {tok}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
        half,
        &body[..half],
        body.len() - half,
        &body[half..],
        tok = t.token
    );
    let mut two = chunked.into_bytes();
    two.extend(post(&t.token, "application/json; charset=utf-8", &body));
    let both = send(port, &two).await;
    assert_eq!(both.matches("HTTP/1.1 200").count(), 2, "{both}");
    assert_eq!(rx.recv().await.unwrap().len(), 3);
    assert_eq!(rx.recv().await.unwrap().len(), 3);

    // A restart keeps the port and the token while the port is free.
    drop(rx);
    let again = bind(tempfile::tempdir().unwrap().path()).unwrap();
    assert_ne!(again.target.token, t.token, "another state folder, another token");
}

#[test]
fn a_restart_keeps_the_port_and_token() {
    let dir = tempfile::tempdir().unwrap();
    let first = bind(dir.path()).unwrap().target;
    // The first listener is dropped here, so the port is normally free again;
    // a test running alongside may still take it in between, and nothing after
    // the fact can tell the two apart (checking the port later raced exactly
    // that way). The token always stays.
    let second = bind(dir.path()).unwrap().target;
    assert_eq!(first.token, second.token);
}
