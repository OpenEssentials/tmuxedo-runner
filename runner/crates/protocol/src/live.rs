//! Live view (docs/design/live-view.md, docs/protocol.md "Live view"): the
//! LIVE binary frame (kind 6), input events and the rules both sides share.
//! Held to `packages/protocol/fixtures/live.json` together with
//! `packages/protocol/src/live.ts`.
//!
//! ```text
//! kind 6 · flags bit2 KEY · req = codec tag · id = stream id ([A-Za-z0-9_-]{8,64})
//! offset = timestamp in µs since the stream opened · payload = one picture
//! ```
//!
//! The codec tag (the pane frame's `req` field, always 0 before video): 0 a
//! still picture in the stream's `still` MIME type (`image/bmp`), 1 VP8, 2
//! VP9, 3 H.264 (Annex B). Video is sent only to a viewer that listed the
//! codec in `live.open {codecs}` ([`pick_codec`]); a viewer that lists none
//! gets stills, exactly as before (D-LV8, docs/design/live-view.md §3.2).

use serde_json::Value;

use crate::codec::{encode_raw, parse_header, EncodeError, MAX_FRAME_BYTES};

/// The hello feature of a runner that serves live view.
pub const FEATURE: &str = "live";
/// The kind byte of a LIVE frame.
pub const KIND_LIVE: u8 = 6;
/// The picture decodes on its own.
pub const FLAG_KEY: u8 = 0x04;
/// Codec tag: a still picture (the stream's `still` MIME type).
pub const CODEC_STILL: u32 = 0;
/// Codec tag: VP8.
pub const CODEC_VP8: u32 = 1;
/// Codec tag: VP9.
pub const CODEC_VP9: u32 = 2;
/// Codec tag: H.264, Annex B.
pub const CODEC_H264: u32 = 3;
/// The video codecs a viewer may list in `live.open {codecs}`, best first,
/// with their tags and the WebCodecs codec string the viewer decodes with.
pub const VIDEO_CODECS: [(&str, u32, &str); 3] = [
    ("h264", CODEC_H264, "avc1.42E01F"),
    ("vp9", CODEC_VP9, "vp09.00.10.08"),
    ("vp8", CODEC_VP8, "vp8"),
];
/// The fewest milliseconds between two key frames a viewer asks for.
pub const KEYFRAME_MIN_MS: u64 = 500;

/// The codec a stream uses: the best of [`VIDEO_CODECS`] that the viewer
/// decodes and the runner encodes, else `None` (stills). Unknown names in
/// either list are ignored.
pub fn pick_codec(viewer: &[&str], runner: &[&str]) -> Option<&'static str> {
    VIDEO_CODECS
        .iter()
        .map(|c| c.0)
        .find(|c| viewer.contains(c) && runner.contains(c))
}

/// The tag of a video codec name.
pub fn codec_tag(name: &str) -> Option<u32> {
    VIDEO_CODECS.iter().find(|c| c.0 == name).map(|c| c.1)
}

/// The WebCodecs codec string of a video codec name.
pub fn codec_string(name: &str) -> Option<&'static str> {
    VIDEO_CODECS.iter().find(|c| c.0 == name).map(|c| c.2)
}

/// Adaptive picture (design §3.2, docs/protocol.md "Live view"): a viewer
/// tells the runner how big the picture shows (`live.open {fit}`,
/// `live.adapt {stream, fit, lag}`) and how far behind its pictures arrive;
/// the runner scales captures to fit and moves the frame rate between
/// [`FPS_MIN`] and [`FPS_MAX`] (never above the source's own rate).
pub const FPS_MIN: u32 = 5;
pub const FPS_MAX: u32 = 30;
/// The smallest and largest `fit` side a viewer may ask for (device pixels).
pub const FIT_MIN: u32 = 16;
pub const FIT_MAX: u32 = 16384;
/// The largest `lag` a viewer reports (ms).
pub const LAG_MAX_MS: u32 = 60_000;
/// Pictures arriving more than this late (ms) slow the stream down; under
/// [`LAG_LOW_MS`] it may speed up again.
pub const LAG_HIGH_MS: u32 = 400;
pub const LAG_LOW_MS: u32 = 150;
/// A viewer waits this long after the last resize before it reports the new
/// size, and reports its lag about this often (ms).
pub const ADAPT_DEBOUNCE_MS: u64 = 250;
pub const LAG_REPORT_MS: u64 = 2000;

/// The picture size for a `src_w`×`src_h` source shown in a `box_w`×`box_h`
/// box: the largest size of the same shape that fits, never above the
/// source; even sides (video planes) of at least 2 when it shrinks. Integer
/// maths, so both sides of the wire agree to the pixel.
pub fn fit_size(src_w: u32, src_h: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || (box_w >= src_w && box_h >= src_h) {
        return (src_w, src_h);
    }
    let (sw, sh, bw, bh) = (src_w as u64, src_h as u64, box_w as u64, box_h as u64);
    let (w, h) = if bw * sh <= bh * sw {
        (bw, sh * bw / sw)
    } else {
        (sw * bh / sh, bh)
    };
    let even = |v: u64| (v & !1).max(2) as u32;
    (even(w).min(src_w), even(h).min(src_h))
}

/// A `fit` value: `{width, height}`, whole numbers in
/// [`FIT_MIN`]..=[`FIT_MAX`]. `Some(None)` when absent or null.
pub fn parse_fit(v: Option<&Value>) -> Option<Option<(u32, u32)>> {
    let Some(v) = v.filter(|v| !v.is_null()) else {
        return Some(None);
    };
    let side = |k: &str| {
        v.get(k)?
            .as_u64()
            .filter(|n| (FIT_MIN as u64..=FIT_MAX as u64).contains(n))
            .map(|n| n as u32)
    };
    Some(Some((side("width")?, side("height")?)))
}

/// A `lag` value: whole milliseconds in 0..=[`LAG_MAX_MS`]. `Some(None)`
/// when absent or null.
pub fn parse_lag(v: Option<&Value>) -> Option<Option<u32>> {
    let Some(v) = v.filter(|v| !v.is_null()) else {
        return Some(None);
    };
    v.as_u64().filter(|n| *n <= LAG_MAX_MS as u64).map(|n| Some(n as u32))
}

/// The runner stops a stream nobody has watched for this long.
pub const IDLE_NO_VIEWER_MS: u64 = 2 * 60 * 1000;
/// The runner stops a stream nobody has sent input to for this long.
pub const IDLE_NO_INPUT_MS: u64 = 30 * 60 * 1000;
/// Most input events in one `live.input`.
pub const MAX_EVENTS: usize = 64;
/// Most characters of one `text` event.
pub const MAX_TEXT: usize = 256;
/// Most streams one runner keeps open.
pub const MAX_STREAMS: usize = 4;
/// Why the runner ended a stream (`live_end`).
pub const END_REASONS: [&str; 4] = ["closed", "idle_viewer", "idle_input", "source_gone"];

/// The Live tools add-on (design §6): inputs one agent may send a second.
pub const AGENT_INPUTS_PER_SECOND: u32 = 10;
/// Screenshots one agent may take a second.
pub const AGENT_SHOTS_PER_SECOND: u32 = 2;
/// The longest side of an agent's screenshot, in pixels.
pub const SCREENSHOT_MAX_PX: u32 = 1280;

/// Whether an agent's input may land on a stream: **Let agents control
/// this** is on and no person has taken control since.
pub fn agent_may_input(agents: bool, paused: bool) -> bool {
    agents && !paused
}

/// Most viewers one `live_viewers` names, and the longest name in it
/// (`LIVE_PRESENCE_MAX`, `LIVE_NAME_MAX` in live.ts).
pub const VIEWERS_MAX: usize = 32;
pub const VIEWER_NAME_MAX: usize = 80;

/// One socket watching a stream, as `live_viewers {who}` names it: a display
/// name (never an id or address) and whether it holds control (design §8).
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct LiveViewer {
    pub name: String,
    #[serde(default)]
    pub control: bool,
}

/// `who` fit to show on the machine: control characters gone, names cut to
/// [`VIEWER_NAME_MAX`] characters, empty names and anything past
/// [`VIEWERS_MAX`] dropped.
pub fn clean_viewers(who: Vec<LiveViewer>) -> Vec<LiveViewer> {
    who.into_iter()
        .filter_map(|v| {
            let name: String = v.name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            let name: String = name
                .trim()
                .chars()
                .take(VIEWER_NAME_MAX)
                .collect::<String>()
                .trim()
                .to_string();
            (!name.is_empty()).then_some(LiveViewer {
                name,
                control: v.control,
            })
        })
        .take(VIEWERS_MAX)
        .collect()
}

/// `[A-Za-z0-9_-]{8,64}`.
pub fn valid_stream_id(s: &str) -> bool {
    (8..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `[A-Za-z0-9_.:-]{1,128}`.
pub fn valid_source_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveFrame {
    pub stream: String,
    pub key: bool,
    /// The codec tag ([`CODEC_STILL`], [`CODEC_VP8`], …).
    pub codec: u32,
    /// Microseconds since the stream opened.
    pub timestamp_us: u64,
    pub payload: Vec<u8>,
}

impl LiveFrame {
    pub fn encode(&self) -> Result<Vec<u8>, EncodeError> {
        if !valid_stream_id(&self.stream) {
            return Err(EncodeError::PaneIdLength);
        }
        let flags = if self.key { FLAG_KEY } else { 0 };
        encode_raw(
            KIND_LIVE,
            flags,
            self.codec,
            &self.stream,
            self.timestamp_us,
            &self.payload,
        )
    }

    /// Parse a LIVE frame, or None for anything else.
    pub fn decode(buf: &[u8]) -> Option<LiveFrame> {
        if buf.len() > MAX_FRAME_BYTES {
            return None;
        }
        let (kind, flags, req, id, offset, start) = parse_header(buf)?;
        if kind != KIND_LIVE || flags & !FLAG_KEY != 0 || req > CODEC_H264 || !valid_stream_id(&id) {
            return None;
        }
        Some(LiveFrame {
            stream: id,
            key: flags & FLAG_KEY != 0,
            codec: req,
            timestamp_us: offset,
            payload: buf[start..].to_vec(),
        })
    }
}

/// One checked input event.
#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    Pointer {
        action: PointerAction,
        x: f64,
        y: f64,
        button: Option<u8>,
    },
    Scroll {
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    },
    Key {
        down: bool,
        key: String,
    },
    Text(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerAction {
    Down,
    Up,
    Move,
}

fn unit(v: Option<&Value>) -> Option<f64> {
    let f = v?.as_f64()?;
    (f.is_finite() && (0.0..=1.0).contains(&f)).then_some(f)
}

fn finite(v: Option<&Value>) -> Option<f64> {
    let f = v?.as_f64()?;
    (f.is_finite() && f.abs() <= 1e6).then_some(f)
}

/// Check one input event (the same rules as `parseLiveEvent`).
pub fn parse_event(v: &Value) -> Option<LiveEvent> {
    let o = v.as_object()?;
    match o.get("type")?.as_str()? {
        "pointer" => {
            let action = match o.get("action")?.as_str()? {
                "down" => PointerAction::Down,
                "up" => PointerAction::Up,
                "move" => PointerAction::Move,
                _ => return None,
            };
            let button = match o.get("button") {
                None => None,
                Some(b) => {
                    let b = b.as_u64()?;
                    if b > 4 {
                        return None;
                    }
                    Some(b as u8)
                }
            };
            Some(LiveEvent::Pointer {
                action,
                x: unit(o.get("x"))?,
                y: unit(o.get("y"))?,
                button,
            })
        }
        "scroll" => Some(LiveEvent::Scroll {
            x: unit(o.get("x"))?,
            y: unit(o.get("y"))?,
            dx: finite(o.get("dx"))?,
            dy: finite(o.get("dy"))?,
        }),
        "key" => {
            let down = match o.get("action")?.as_str()? {
                "down" => true,
                "up" => false,
                _ => return None,
            };
            let key = o.get("key")?.as_str()?;
            let n = key.encode_utf16().count();
            (1..=32).contains(&n).then(|| LiveEvent::Key {
                down,
                key: key.to_owned(),
            })
        }
        "text" => {
            let t = o.get("text")?.as_str()?;
            let n = t.encode_utf16().count();
            (1..=MAX_TEXT).contains(&n).then(|| LiveEvent::Text(t.to_owned()))
        }
        _ => None,
    }
}

/// One event in the wire format [`parse_event`] reads.
pub fn event_json(e: &LiveEvent) -> Value {
    match e {
        LiveEvent::Pointer { action, x, y, button } => {
            let action = match action {
                PointerAction::Down => "down",
                PointerAction::Up => "up",
                PointerAction::Move => "move",
            };
            let mut v = serde_json::json!({"type": "pointer", "action": action, "x": x, "y": y});
            if let Some(b) = button {
                v["button"] = (*b).into();
            }
            v
        }
        LiveEvent::Scroll { x, y, dx, dy } => serde_json::json!({"type": "scroll", "x": x, "y": y, "dx": dx, "dy": dy}),
        LiveEvent::Key { down, key } => {
            serde_json::json!({"type": "key", "action": if *down { "down" } else { "up" }, "key": key})
        }
        LiveEvent::Text(t) => serde_json::json!({"type": "text", "text": t}),
    }
}

/// Check a `live.input` event list: 1..=MAX_EVENTS valid events.
pub fn parse_events(v: &Value) -> Option<Vec<LiveEvent>> {
    let a = v.as_array()?;
    if a.is_empty() || a.len() > MAX_EVENTS {
        return None;
    }
    a.iter().map(parse_event).collect()
}

/// The stream pixel a normalised point lands on: round, then keep inside.
pub fn to_pixel(x: f64, y: f64, width: u32, height: u32) -> (u32, u32) {
    let f = |v: f64, n: u32| -> u32 {
        let max = n.saturating_sub(1) as f64;
        // JS Math.round rounds .5 up; floor(v + 0.5) matches it.
        (v * max + 0.5).floor().clamp(0.0, max) as u32
    };
    (f(x, width), f(y, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Value {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../packages/protocol/fixtures/live.json"
        ))
        .expect("fixture");
        serde_json::from_str(&text).expect("json")
    }

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn constants_match_the_fixture() {
        let fx = fixture();
        assert_eq!(fx["feature"], FEATURE);
        assert_eq!(fx["kind"], KIND_LIVE);
        assert_eq!(fx["keyFlag"], FLAG_KEY);
        assert_eq!(fx["idle"]["noViewerMs"], IDLE_NO_VIEWER_MS);
        assert_eq!(fx["idle"]["noInputMs"], IDLE_NO_INPUT_MS);
        assert_eq!(fx["limits"]["maxEvents"], MAX_EVENTS);
        assert_eq!(fx["limits"]["maxText"], MAX_TEXT);
        assert_eq!(fx["limits"]["maxStreams"], MAX_STREAMS);
        assert_eq!(fx["endReasons"], serde_json::json!(END_REASONS));
        assert_eq!(fx["agents"]["inputsPerSecond"], AGENT_INPUTS_PER_SECOND);
        assert_eq!(fx["agents"]["shotsPerSecond"], AGENT_SHOTS_PER_SECOND);
        assert_eq!(fx["agents"]["screenshotMaxPx"], SCREENSHOT_MAX_PX);
    }

    #[test]
    fn adapt_rules_match_the_fixture() {
        let a = &fixture()["adapt"];
        assert_eq!(a["fpsMin"], FPS_MIN);
        assert_eq!(a["fpsMax"], FPS_MAX);
        assert_eq!(a["fitMin"], FIT_MIN);
        assert_eq!(a["fitMax"], FIT_MAX);
        assert_eq!(a["lagMaxMs"], LAG_MAX_MS);
        assert_eq!(a["lagHighMs"], LAG_HIGH_MS);
        assert_eq!(a["lagLowMs"], LAG_LOW_MS);
        assert_eq!(a["debounceMs"], ADAPT_DEBOUNCE_MS);
        assert_eq!(a["reportMs"], LAG_REPORT_MS);
        let n = |v: &Value, i: usize| v[i].as_u64().unwrap() as u32;
        for c in a["fit"].as_array().unwrap() {
            let got = fit_size(n(&c["src"], 0), n(&c["src"], 1), n(&c["box"], 0), n(&c["box"], 1));
            assert_eq!(got, (n(&c["out"], 0), n(&c["out"], 1)), "{c}");
        }
        for c in a["fits"].as_array().unwrap() {
            let got = parse_fit(Some(&c["fit"]));
            assert_eq!(got.is_some(), c["ok"].as_bool().unwrap(), "{c}");
        }
        for c in a["lags"].as_array().unwrap() {
            assert_eq!(parse_lag(Some(&c["lag"])).is_some(), c["ok"].as_bool().unwrap(), "{c}");
        }
        assert_eq!(parse_fit(None), Some(None));
        assert_eq!(parse_lag(None), Some(None));
    }

    #[test]
    fn codec_choice_matches_the_fixture() {
        let fx = fixture();
        let v = &fx["video"];
        assert_eq!(v["tags"]["still"], CODEC_STILL);
        assert_eq!(v["keyframeMinMs"], KEYFRAME_MIN_MS);
        for (name, tag, s) in VIDEO_CODECS {
            assert_eq!(v["tags"][name], tag, "{name}");
            assert_eq!(v["codecStrings"][name], s, "{name}");
            assert_eq!(codec_tag(name), Some(tag));
            assert_eq!(codec_string(name), Some(s));
        }
        let names = |a: &Value| -> Vec<String> {
            a.as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap().to_owned())
                .collect()
        };
        for c in v["pick"].as_array().unwrap() {
            let (vw, rn) = (names(&c["viewer"]), names(&c["runner"]));
            let vw: Vec<&str> = vw.iter().map(String::as_str).collect();
            let rn: Vec<&str> = rn.iter().map(String::as_str).collect();
            assert_eq!(pick_codec(&vw, &rn), c["codec"].as_str(), "{c}");
        }
    }

    #[test]
    fn agent_input_rule_matches_the_fixture() {
        let fx = fixture();
        for c in fx["agents"]["input"].as_array().unwrap() {
            let got = agent_may_input(c["agents"].as_bool().unwrap(), c["paused"].as_bool().unwrap());
            assert_eq!(got, c["ok"].as_bool().unwrap(), "{c}");
        }
    }

    #[test]
    fn golden_frames_round_trip() {
        let fx = fixture();
        for c in fx["frames"].as_array().unwrap() {
            let buf = unhex(c["hex"].as_str().unwrap());
            let f = LiveFrame::decode(&buf).expect("decodes");
            assert_eq!(f.stream, c["stream"].as_str().unwrap());
            assert_eq!(f.key, c["key"].as_bool().unwrap());
            assert_eq!(f.codec, c["codec"].as_u64().unwrap() as u32);
            assert_eq!(
                f.timestamp_us,
                c["timestampUs"].as_str().unwrap().parse::<u64>().unwrap()
            );
            assert_eq!(f.payload, unhex(c["payloadHex"].as_str().unwrap()));
            assert_eq!(f.encode().unwrap(), buf);
            // Never mistaken for pane data.
            assert!(crate::codec::DataFrame::decode(&buf).is_none());
        }
        for c in fx["badFrames"].as_array().unwrap() {
            let buf = unhex(c["hex"].as_str().unwrap());
            assert!(LiveFrame::decode(&buf).is_none(), "{}", c["name"]);
        }
    }

    #[test]
    fn events_follow_the_fixture() {
        let fx = fixture();
        let valid = fx["events"]["valid"].as_array().unwrap();
        let invalid = fx["events"]["invalid"].as_array().unwrap();
        for e in valid {
            assert!(parse_event(e).is_some(), "{e}");
        }
        for e in invalid {
            assert!(parse_event(e).is_none(), "{e}");
        }
        assert_eq!(parse_events(&fx["events"]["valid"]).unwrap().len(), valid.len());
        assert!(parse_events(&serde_json::json!([])).is_none());
        let too_many = Value::Array(vec![valid[0].clone(); MAX_EVENTS + 1]);
        assert!(parse_events(&too_many).is_none());
        let long = serde_json::json!({"type": "text", "text": "x".repeat(MAX_TEXT + 1)});
        assert!(parse_event(&long).is_none());
    }

    #[test]
    fn pixels_match_the_fixture() {
        for p in fixture()["pixels"].as_array().unwrap() {
            let got = to_pixel(
                p["x"].as_f64().unwrap(),
                p["y"].as_f64().unwrap(),
                p["w"].as_u64().unwrap() as u32,
                p["h"].as_u64().unwrap() as u32,
            );
            assert_eq!(got.0 as u64, p["px"].as_u64().unwrap());
            assert_eq!(got.1 as u64, p["py"].as_u64().unwrap());
        }
    }

    #[test]
    fn text_frames() {
        use crate::frames::{parse_gateway, GatewayFrame, Parsed, RunnerFrame};
        match parse_gateway(r#"{"t":"live_viewers","stream":"ls_0123456789abcdef","n":0}"#) {
            Parsed::Frame(GatewayFrame::LiveViewers { stream, n, who }) => {
                assert_eq!((stream.as_str(), n, who.len()), ("ls_0123456789abcdef", 0, 0))
            }
            other => panic!("{other:?}"),
        }
        // Names are cleaned, not trusted: control characters, empties and length.
        let long = "x".repeat(200);
        let raw = format!(
            r#"{{"t":"live_viewers","stream":"ls_0123456789abcdef","n":3,"who":[{{"name":"Ana\u0007 ","control":true}},{{"name":"  "}},{{"name":"{long}"}}]}}"#
        );
        match parse_gateway(&raw) {
            Parsed::Frame(GatewayFrame::LiveViewers { who, .. }) => {
                assert_eq!(who.len(), 2);
                assert_eq!(
                    who[0],
                    LiveViewer {
                        name: "Ana".into(),
                        control: true
                    }
                );
                assert_eq!(who[1].name.chars().count(), VIEWER_NAME_MAX);
                assert!(!who[1].control);
            }
            other => panic!("{other:?}"),
        }
        let many: Vec<String> = (0..40).map(|i| format!(r#"{{"name":"v{i}"}}"#)).collect();
        let raw = format!(
            r#"{{"t":"live_viewers","stream":"ls_0123456789abcdef","n":40,"who":[{}]}}"#,
            many.join(",")
        );
        match parse_gateway(&raw) {
            Parsed::Frame(GatewayFrame::LiveViewers { who, .. }) => assert_eq!(who.len(), VIEWERS_MAX),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            parse_gateway(r#"{"t":"live_viewers","stream":"x","n":1}"#),
            Parsed::Invalid(_)
        ));
        let end = RunnerFrame::LiveEnd {
            stream: "ls_0123456789abcdef".into(),
            reason: "idle_viewer".into(),
        };
        assert_eq!(
            serde_json::to_value(&end).unwrap(),
            serde_json::json!({"t": "live_end", "stream": "ls_0123456789abcdef", "reason": "idle_viewer"})
        );
    }

    #[test]
    fn ids() {
        assert!(valid_stream_id("ls_0123456789abcdef"));
        assert!(!valid_stream_id("short"));
        assert!(!valid_stream_id("has space here"));
        assert!(valid_source_id("test:pattern"));
        assert!(!valid_source_id(""));
        assert!(!valid_source_id("a/b"));
    }

    #[test]
    fn events_round_trip_through_the_wire_format() {
        let all = [
            LiveEvent::Pointer {
                action: PointerAction::Down,
                x: 0.5,
                y: 0.25,
                button: Some(2),
            },
            LiveEvent::Pointer {
                action: PointerAction::Move,
                x: 0.0,
                y: 1.0,
                button: None,
            },
            LiveEvent::Scroll {
                x: 0.5,
                y: 0.5,
                dx: 0.0,
                dy: -3.0,
            },
            LiveEvent::Key {
                down: false,
                key: "Enter".into(),
            },
            LiveEvent::Text("héllo".into()),
        ];
        for e in all {
            assert_eq!(parse_event(&event_json(&e)), Some(e.clone()), "{e:?}");
        }
    }
}
