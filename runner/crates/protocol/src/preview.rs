//! Live previews (docs/protocol.md "Live previews"): PREVIEW frames (binary
//! kind 7) and the preview text frames.
//!
//! Held to `packages/protocol/fixtures/preview.json` together with
//! `packages/protocol/src/preview.ts`.

use serde_json::{json, Value};

/// Runner hello feature.
pub const FEATURE: &str = "preview";
/// Binary frame kind.
pub const KIND_PREVIEW: u8 = 7;
/// Largest payload of one PREVIEW frame.
pub const MAX_PAYLOAD: usize = 256 * 1024;
/// Bytes a sender may have unacknowledged on one stream.
pub const WINDOW: u64 = 1024 * 1024;
/// A receiver acknowledges at least this often.
pub const ACK_EVERY: u64 = 256 * 1024;
/// Streams open at once per offered port.
pub const MAX_STREAMS: usize = 20;
/// New streams a second per offered port.
pub const RATE: u32 = 100;
/// Bytes from the dev server per HTTP stream (50 MB).
pub const MAX_RESPONSE_BYTES: u64 = 50_000_000;
/// Why a stream ended.
pub const END_REASONS: [&str; 5] = ["closed", "too_large", "idle", "gone", "error"];

const HEADER_FIXED: usize = 1 + 1 + 4 + 1 + 8;

/// A session (pane id) as the protocol allows it.
pub fn valid_session(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'.' | b'-'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewFrame {
    pub stream: u32,
    pub session: String,
    pub offset: u64,
    pub payload: Vec<u8>,
}

impl PreviewFrame {
    /// Encode; `None` when a field is out of range (never panics).
    pub fn encode(&self) -> Option<Vec<u8>> {
        if self.stream == 0 || !valid_session(&self.session) || self.payload.len() > MAX_PAYLOAD {
            return None;
        }
        let id = self.session.as_bytes();
        let mut out = Vec::with_capacity(HEADER_FIXED + id.len() + self.payload.len());
        out.push(KIND_PREVIEW);
        out.push(0);
        out.extend_from_slice(&self.stream.to_be_bytes());
        out.push(id.len() as u8);
        out.extend_from_slice(id);
        out.extend_from_slice(&self.offset.to_be_bytes());
        out.extend_from_slice(&self.payload);
        Some(out)
    }

    /// Decode a PREVIEW frame; `None` for anything else. Never panics.
    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < HEADER_FIXED + 1 || buf[0] != KIND_PREVIEW || buf[1] != 0 {
            return None;
        }
        let stream = u32::from_be_bytes([buf[2], buf[3], buf[4], buf[5]]);
        let id_len = buf[6] as usize;
        if stream == 0 || id_len == 0 || buf.len() < HEADER_FIXED + id_len {
            return None;
        }
        if buf.len() - HEADER_FIXED - id_len > MAX_PAYLOAD {
            return None;
        }
        let session = std::str::from_utf8(&buf[7..7 + id_len]).ok()?;
        if !valid_session(session) {
            return None;
        }
        let mut off = [0u8; 8];
        off.copy_from_slice(&buf[7 + id_len..15 + id_len]);
        Some(Self {
            stream,
            session: session.to_string(),
            offset: u64::from_be_bytes(off),
            payload: buf[HEADER_FIXED + id_len..].to_vec(),
        })
    }
}

/// Cheap check: is this binary frame a PREVIEW frame?
pub fn is_preview_frame(buf: &[u8]) -> bool {
    buf.first() == Some(&KIND_PREVIEW)
}

/// A preview text frame from the gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewCtl {
    Open {
        stream: u32,
        session: String,
        port: u16,
        ws: bool,
    },
    Ack {
        stream: u32,
        offset: u64,
    },
    End {
        stream: u32,
        reason: String,
    },
}

impl PreviewCtl {
    /// Parse a gateway text frame; `None` when it is not a (valid) preview frame.
    pub fn parse(text: &str) -> Option<Self> {
        if !text.contains("\"preview_") {
            return None;
        }
        let v: Value = serde_json::from_str(text).ok()?;
        let stream = v.get("stream")?.as_u64().filter(|s| *s >= 1 && *s <= u32::MAX as u64)? as u32;
        match v.get("t")?.as_str()? {
            "preview_open" => {
                let session = v.get("session")?.as_str().filter(|s| valid_session(s))?.to_string();
                let port = v.get("port")?.as_u64().filter(|p| (1..=65535).contains(p))? as u16;
                let ws = v.get("ws").and_then(Value::as_bool).unwrap_or(false);
                Some(Self::Open {
                    stream,
                    session,
                    port,
                    ws,
                })
            }
            "preview_ack" => Some(Self::Ack {
                stream,
                offset: v.get("offset")?.as_u64()?,
            }),
            "preview_end" => {
                let r = v.get("reason").and_then(Value::as_str).unwrap_or("error");
                let reason = if END_REASONS.contains(&r) { r } else { "error" };
                Some(Self::End {
                    stream,
                    reason: reason.to_string(),
                })
            }
            _ => None,
        }
    }
}

/// `preview_available`. `place` (the pane's folder name, [`clean_place`]) and
/// `asked` (an agent asked the person to look) are left out when absent / false.
pub fn available(session: &str, port: u16, name: &str, place: Option<&str>, asked: bool) -> String {
    let mut v = json!({"t": "preview_available", "session": session, "port": port, "name": name});
    if let Some(p) = place.and_then(clean_place) {
        v["place"] = json!(p);
    }
    if asked {
        v["asked"] = json!(true);
    }
    v.to_string()
}

/// A place as the protocol allows it: the last part of a folder path,
/// printable, at most 64 characters; `None` when there is nothing left.
pub fn clean_place(path: &str) -> Option<String> {
    let last = path.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let c: String = last
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    (!c.is_empty() && c.chars().count() <= 64).then_some(c)
}
pub fn gone(session: &str, port: u16) -> String {
    json!({"t": "preview_gone", "session": session, "port": port}).to_string()
}
pub fn opened(stream: u32, code: Option<&str>) -> String {
    match code {
        None => json!({"t": "preview_opened", "stream": stream, "ok": true}).to_string(),
        Some(c) => json!({"t": "preview_opened", "stream": stream, "ok": false, "code": c}).to_string(),
    }
}
pub fn ack(stream: u32, offset: u64) -> String {
    json!({"t": "preview_ack", "stream": stream, "offset": offset}).to_string()
}
pub fn end(stream: u32, reason: &str) -> String {
    json!({"t": "preview_end", "stream": stream, "reason": reason}).to_string()
}

/// The name shown on the chip: the package script that started the server
/// (`npm run dev` → `dev`; `pnpm`, `yarn`, `bun` too) found in `argvs` (the
/// owner's and its parents' command lines, nearest first), else the owner's
/// process name, else `port <n>`. Printable, at most 40 characters.
pub fn display_name(argvs: &[Vec<String>], comm: &str, port: u16) -> String {
    let base = |s: &str| s.rsplit('/').next().unwrap_or(s).to_string();
    for argv in argvs {
        let Some(first) = argv.first() else { continue };
        let tool = base(first);
        let rest: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
        // `node /usr/lib/node_modules/npm/bin/npm-cli.js run dev` too.
        let (tool, rest) = if (tool == "node" || tool == "bun")
            && rest
                .first()
                .is_some_and(|a| a.contains("npm") || a.contains("pnpm") || a.contains("yarn"))
        {
            let script = base(rest[0]);
            let t = ["pnpm", "yarn", "npm"]
                .into_iter()
                .find(|t| script.contains(t))
                .unwrap_or("npm");
            (t.to_string(), rest[1..].to_vec())
        } else {
            (tool, rest)
        };
        if !matches!(tool.as_str(), "npm" | "pnpm" | "yarn" | "bun") {
            continue;
        }
        let mut it = rest.iter().filter(|a| !a.starts_with('-'));
        let script = match it.next() {
            Some(&"run") | Some(&"run-script") => it.next().copied(),
            Some(s) if tool != "npm" => Some(*s),
            Some(&"start") => Some("start"),
            _ => None,
        };
        if let Some(s) = script {
            return clean(s, port);
        }
    }
    // The owner's executable, not its thread name: Node renames its main
    // thread to "MainThread", which is what /proc/<pid>/stat reports.
    match argvs.first().and_then(|a| a.first()).map(|a| base(a)) {
        Some(exe) if !exe.trim().is_empty() => clean(&exe, port),
        _ => clean(comm, port),
    }
}

fn clean(s: &str, port: u16) -> String {
    let c: String = s
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(40)
        .collect();
    if c.is_empty() {
        format!("port {port}")
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../packages/protocol/fixtures/preview.json"
        ))
        .expect("fixture");
        serde_json::from_str(&text).expect("json")
    }

    #[test]
    fn limits_match_the_fixture() {
        let l = &fixture()["limits"];
        assert_eq!(l["maxPayload"], MAX_PAYLOAD as u64);
        assert_eq!(l["window"], WINDOW);
        assert_eq!(l["ackEvery"], ACK_EVERY);
        assert_eq!(l["maxStreams"], MAX_STREAMS as u64);
        assert_eq!(l["rate"], RATE as u64);
        assert_eq!(l["maxResponseBytes"], MAX_RESPONSE_BYTES);
    }

    #[test]
    fn golden_frames_both_ways() {
        for f in fixture()["frames"].as_array().unwrap() {
            let frame = PreviewFrame {
                stream: f["stream"].as_u64().unwrap() as u32,
                session: f["session"].as_str().unwrap().into(),
                offset: f["offset"].as_u64().unwrap(),
                payload: f["payload"].as_str().unwrap().as_bytes().to_vec(),
            };
            let bytes = hex::decode(f["hex"].as_str().unwrap()).unwrap();
            assert_eq!(frame.encode().unwrap(), bytes);
            assert_eq!(PreviewFrame::decode(&bytes).unwrap(), frame);
        }
        for b in fixture()["bad"].as_array().unwrap() {
            let bytes = hex::decode(b["hex"].as_str().unwrap()).unwrap();
            assert!(PreviewFrame::decode(&bytes).is_none(), "{}", b["why"]);
        }
    }

    #[test]
    fn oversized_payloads_are_refused() {
        let f = PreviewFrame {
            stream: 1,
            session: "w1:p1".into(),
            offset: 0,
            payload: vec![0; MAX_PAYLOAD + 1],
        };
        assert!(f.encode().is_none());
        let mut ok = PreviewFrame {
            payload: vec![0; MAX_PAYLOAD],
            ..f
        }
        .encode()
        .unwrap();
        ok.push(0);
        assert!(PreviewFrame::decode(&ok).is_none());
    }

    #[test]
    fn gateway_frames_parse() {
        for v in fixture()["text"]["valid"].as_array().unwrap() {
            let text = v.to_string();
            match v["t"].as_str().unwrap() {
                "preview_open" => assert_eq!(
                    PreviewCtl::parse(&text),
                    Some(PreviewCtl::Open {
                        stream: 1,
                        session: "w1:p1".into(),
                        port: 5173,
                        ws: false
                    })
                ),
                "preview_ack" => assert_eq!(
                    PreviewCtl::parse(&text),
                    Some(PreviewCtl::Ack {
                        stream: 1,
                        offset: 262144
                    })
                ),
                "preview_end" => assert_eq!(
                    PreviewCtl::parse(&text),
                    Some(PreviewCtl::End {
                        stream: 1,
                        reason: "closed".into()
                    })
                ),
                _ => {}
            }
        }
        assert!(PreviewCtl::parse(r#"{"t":"preview_open","stream":1,"session":"w1:p1","port":0}"#).is_none());
        assert!(PreviewCtl::parse(r#"{"t":"preview_open","stream":0,"session":"w1:p1","port":80}"#).is_none());
        assert!(PreviewCtl::parse(r#"{"t":"preview_open","stream":1,"session":"a b","port":80}"#).is_none());
        assert_eq!(
            PreviewCtl::parse(r#"{"t":"preview_end","stream":2,"reason":"???"}"#),
            Some(PreviewCtl::End {
                stream: 2,
                reason: "error".into()
            })
        );
    }

    #[test]
    fn runner_frames_match_the_fixture_shapes() {
        let want: Vec<Value> = fixture()["text"]["valid"].as_array().unwrap().clone();
        let have = [
            available("w1:p1", 5173, "dev", None, false),
            available("w1:p2", 6006, "storybook", Some("/home/me/src/shop/"), true),
            gone("w1:p1", 5173),
            opened(1, None),
            opened(2, Some("not_offered")),
            ack(1, 262144),
            end(1, "closed"),
        ];
        for h in have {
            let v: Value = serde_json::from_str(&h).unwrap();
            assert!(want.contains(&v), "{h}");
        }
    }

    #[test]
    fn places() {
        assert_eq!(clean_place("/home/me/src/shop").as_deref(), Some("shop"));
        assert_eq!(clean_place("shop/").as_deref(), Some("shop"));
        assert_eq!(clean_place("/"), None);
        assert_eq!(clean_place("/x/a\u{7}b").as_deref(), Some("ab"));
        assert_eq!(clean_place(&"x".repeat(65)), None);
        let v: Value = serde_json::from_str(&available("w1:p1", 80, "x", Some("/"), false)).unwrap();
        assert!(v.get("place").is_none() && v.get("asked").is_none());
    }

    #[test]
    fn names() {
        for n in fixture()["names"].as_array().unwrap() {
            let argv: Vec<String> = n["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap().to_string())
                .collect();
            let port = n.get("port").and_then(Value::as_u64).unwrap_or(5173) as u16;
            assert_eq!(
                display_name(&[argv], n["comm"].as_str().unwrap(), port),
                n["want"].as_str().unwrap()
            );
        }
        let npm_cli = vec![
            "node".to_string(),
            "/usr/lib/node_modules/npm/bin/npm-cli.js".into(),
            "run".into(),
            "web".into(),
        ];
        assert_eq!(
            display_name(&[vec!["node".into(), "vite".into()], npm_cli], "node", 1),
            "web"
        );
        assert_eq!(display_name(&[], "a\u{7}b", 1), "ab");
    }
}
