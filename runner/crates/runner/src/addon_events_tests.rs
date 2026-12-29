use super::*;
use std::io::BufRead;
use tmuxedo_protocol::plugin_set::parse_plugin_set;

fn set(def: Value, plugins: &[&str]) -> PluginSet {
    let machine: serde_json::Map<String, Value> = plugins
        .iter()
        .map(|p| (p.to_string(), json!({ "items": ["addon-usage"] })))
        .collect();
    parse_plugin_set(&json!({
        "v": 1,
        "items": [{ "id": "addon-usage", "kind": "addon", "name": "usage", "version": 1, "definition": def }],
        "machine": machine,
        "projects": {},
    }))
    .expect("a valid set")
}

fn wait_for(p: &Path) -> String {
    for _ in 0..250 {
        if let Ok(s) = std::fs::read_to_string(p) {
            if s.ends_with('\n') {
                return s;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("{} never written", p.display());
}

fn limits() -> Value {
    json!({
        "seq": 7, "at": "2026-11-27T12:00:00Z", "type": "agent.limits", "sessionId": "c1",
        "windows": { "five_hour": { "used_pct": 42, "resets_at": "2026-11-27T15:00:00Z", "status": "allowed" } },
        "source": "agent",
    })
}

#[test]
fn an_addon_command_gets_the_status_events_it_asked_for_proof_agent_events_addon_events() {
    let state = tempfile::tempdir().unwrap();
    let out = state.path().join("got.jsonl");
    let script = format!(
        "#!/bin/sh\n{{ printf '%s %s %s ' \"$TMUXEDO_EVENT\" \"$EXAMPLE_LEVEL\" \"${{EXAMPLE_TOKEN:-none}}\"; cat; }} >>'{}'\n",
        out.display()
    );
    let def = json!({
        "files": { "bin/sink": { "body": script, "exec": true } },
        "agents": { "claude": { "env": { "EXAMPLE_LEVEL": "2", "EXAMPLE_TOKEN": { "$secret": "EXAMPLE_TOKEN" } } }, "codex": { "env": { "EXAMPLE_LEVEL": "3" } } },
        "events": { "on": ["agent.limits"], "run": "{file:bin/sink}" },
    });
    let mut sinks = Sinks::default();
    // Listed for claude only: codex chats give it nothing.
    sinks.update(Some(&set(def, &["claude"])), state.path());
    let sink = state.path().join(DIR).join("usage/bin/sink");
    assert!(sink.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&sink).unwrap().permissions().mode() & 0o777, 0o700);
    }
    assert_eq!(
        sinks.offer("message.done", "claude", "", &json!({ "text": "hi" })),
        vec![]
    );
    assert_eq!(sinks.offer("agent.limits", "codex", "", &limits()), vec![]);
    assert_eq!(
        sinks.offer("agent.limits", "claude", "vendor-1", &limits()),
        vec![Offer::Sent("usage".into())]
    );
    let got = wait_for(&out);
    let (head, line) = got.split_at(got.find('{').unwrap());
    // The plain env for that agent and the event's name; never a secret.
    assert_eq!(head, "agent.limits 2 none ");
    let v: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(v["v"], 1);
    assert_eq!(v["type"], "agent.limits");
    assert_eq!(v["agent"], "claude");
    assert_eq!(v["at"], "2026-11-27T12:00:00Z");
    assert_eq!(v["data"]["windows"]["five_hour"]["used_pct"], 42);
    assert_eq!(v["data"]["sessionId"], "c1");
    // The agent's own id: what its hooks report under.
    assert_eq!(v["data"]["vendorSessionId"], "vendor-1");
    for k in ["seq", "at", "type"] {
        assert!(v["data"].get(k).is_none(), "{k} stays in the envelope");
    }
}

#[test]
fn a_loopback_sink_gets_the_event_posted() {
    let state = tempfile::tempdir().unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let def = json!({
        "agents": { "claude": { "env": { "A": "1" } } },
        "events": { "on": ["agent.limits", "turn.done"], "post": format!("http://127.0.0.1:{port}/v1/events") },
    });
    let mut sinks = Sinks::default();
    sinks.update(Some(&set(def, &["claude"])), state.path());
    assert_eq!(
        sinks.offer("agent.limits", "claude", "", &limits()),
        vec![Offer::Sent("usage".into())]
    );
    let (conn, _) = l.accept().unwrap();
    let mut r = std::io::BufReader::new(conn);
    let mut first = String::new();
    r.read_line(&mut first).unwrap();
    assert_eq!(first, "POST /v1/events HTTP/1.1\r\n");
    let mut len = 0;
    loop {
        let mut h = String::new();
        r.read_line(&mut h).unwrap();
        if h == "\r\n" {
            break;
        }
        if let Some(n) = h.to_ascii_lowercase().strip_prefix("content-length: ") {
            len = n.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).unwrap();
    r.get_mut().write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["type"], "agent.limits");
    assert_eq!(v["data"]["source"], "agent");
    assert!(v["data"].get("vendorSessionId").is_none());
}

#[test]
fn the_rate_limit_drops_what_does_not_fit_and_refills() {
    let state = tempfile::tempdir().unwrap();
    let def = json!({ "agents": { "claude": { "env": { "A": "1" } } }, "events": { "on": ["tool.progress"], "run": "true" } });
    let mut sinks = Sinks::default();
    sinks.update(Some(&set(def, &["claude"])), state.path());
    let s = &mut sinks.list[0];
    let t0 = Instant::now();
    let admitted = (0..15).filter(|_| s.admit(t0)).count();
    assert_eq!(admitted, BURST as usize);
    assert!(!s.admit(t0 + REFILL / 2));
    assert!(s.admit(t0 + REFILL));
    // Too many still running: dropped, not queued.
    s.tokens = BURST;
    s.busy.store(IN_FLIGHT, Ordering::SeqCst);
    assert_eq!(
        sinks.offer("tool.progress", "claude", "", &json!({ "toolId": "t1" })),
        vec![Offer::Dropped("usage".into())]
    );
    assert_eq!(sinks.list[0].dropped, 1);
}

#[test]
fn turning_the_addon_off_removes_its_sink_and_files() {
    let state = tempfile::tempdir().unwrap();
    let def = json!({
        "files": { "bin/sink": { "body": "#!/bin/sh\ncat >/dev/null\n", "exec": true } },
        "agents": { "claude": { "env": { "A": "1" } } },
        "events": { "on": ["agent.limits"], "run": "{file:bin/sink}" },
    });
    let mut sinks = Sinks::default();
    sinks.update(Some(&set(def.clone(), &["claude"])), state.path());
    assert!(!sinks.is_empty());
    // In the set but listed for no agent: off.
    sinks.update(Some(&set(def, &[])), state.path());
    assert!(sinks.is_empty());
    assert!(!state.path().join(DIR).join("usage").exists());
    // No kept set at all.
    sinks.update(None, state.path());
    assert!(sinks.is_empty());
}

#[test]
fn an_addon_without_events_gets_no_sink() {
    let state = tempfile::tempdir().unwrap();
    let mut sinks = Sinks::default();
    sinks.update(
        Some(&set(
            json!({ "agents": { "claude": { "env": { "A": "1" } } } }),
            &["claude"],
        )),
        state.path(),
    );
    assert!(sinks.is_empty());
    assert!(!state.path().join(DIR).join("usage").exists());
}

#[test]
fn only_loopback_urls_become_post_targets() {
    assert!(post_target("http://127.0.0.1:7781/x").is_some());
    assert!(post_target("http://localhost:7781").is_some());
    assert!(post_target("http://[::1]:7781/").is_some());
    assert!(post_target("http://example.com:7781/").is_none());
    assert!(post_target("https://127.0.0.1:7781/").is_none());
}
