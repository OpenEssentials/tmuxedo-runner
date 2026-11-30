//! The Live tools add-on (docs/design/live-view.md §6): what an agent may do
//! with a live stream, through the `live-mcp` MCP server (crate::live_mcp),
//! which forwards each tool call to the runner as the local-only method
//! `live.tool {tool, args, agent}`.
//!
//! Seeing is not controlling:
//! - a screenshot only of a source a viewer has open, or that the person let
//!   agents control;
//! - input only while **Let agents control this** is on for that stream
//!   (`live.agents`), and not while a person has taken control since;
//! - per agent at most [`wire::AGENT_INPUTS_PER_SECOND`] inputs and
//!   [`wire::AGENT_SHOTS_PER_SECOND`] screenshots a second.
//!
//! Coordinates are screenshot pixels: they map back to source pixels through
//! the size of that agent's last screenshot of the source.

use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::time::Instant;

use base64::Engine as _;
use serde_json::{json, Value};
use tmuxedo_protocol::live::{self as wire, LiveEvent, PointerAction};

use crate::live::{palette_rgb, LiveErr, LiveManager, Stream};

/// The tools the MCP server lists, in order.
pub const TOOLS: [&str; 9] = [
    "live_sources",
    "live_screenshot",
    "live_tap",
    "live_swipe",
    "live_type",
    "live_key",
    "live_scroll",
    "live_wait_idle",
    "live_device_action",
];

/// Most agents remembered at once (each MCP server is one).
const MAX_AGENTS: usize = 64;
/// Points in a swipe between its ends.
const SWIPE_STEPS: u32 = 8;

fn bad(code: &'static str, msg: impl Into<String>) -> LiveErr {
    (code, msg.into())
}

/// A token bucket: `rate` a second, bursts of at most `rate`.
#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn new(rate: u32, now: Instant) -> Self {
        Bucket {
            tokens: rate as f64,
            at: now,
        }
    }

    fn take(&mut self, rate: u32, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        self.tokens = (self.tokens + dt * rate as f64).min(rate as f64);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Debug)]
struct Agent {
    inputs: Bucket,
    shots: Bucket,
    used: Instant,
    /// Per source: the size of the last screenshot, for mapping coordinates.
    shot_size: HashMap<String, (u32, u32)>,
    /// The source of the last screenshot: input without a source goes there.
    last_source: Option<String>,
}

/// Every agent's limits and screenshot sizes, keyed by the caller.
#[derive(Debug, Default)]
pub struct Agents {
    by: HashMap<String, Agent>,
}

impl Agents {
    fn get(&mut self, key: &str, now: Instant) -> &mut Agent {
        if !self.by.contains_key(key) && self.by.len() >= MAX_AGENTS {
            if let Some(old) = self.by.iter().min_by_key(|(_, a)| a.used).map(|(k, _)| k.clone()) {
                self.by.remove(&old);
            }
        }
        let a = self.by.entry(key.to_owned()).or_insert_with(|| Agent {
            inputs: Bucket::new(wire::AGENT_INPUTS_PER_SECOND, now),
            shots: Bucket::new(wire::AGENT_SHOTS_PER_SECOND, now),
            used: now,
            shot_size: HashMap::new(),
            last_source: None,
        });
        a.used = now;
        a
    }

    /// Streams closed: forget sizes of sources no stream shows any more.
    pub(crate) fn forget_streams(&mut self, streams: &BTreeMap<String, Stream>) {
        for a in self.by.values_mut() {
            a.shot_size.retain(|src, _| streams.values().any(|s| &s.source == src));
            if a.last_source
                .as_ref()
                .is_some_and(|src| !streams.values().any(|s| &s.source == src))
            {
                a.last_source = None;
            }
        }
    }
}

/// What a tool call did: the answer for the agent, and the input to audit.
#[derive(Debug)]
pub struct ToolDone {
    pub result: Value,
    /// `(stream, tool)` when input landed (sent to the gateway as `live_agent`).
    pub input: Option<(String, String)>,
}

fn text(t: impl Into<String>) -> ToolDone {
    ToolDone {
        result: json!({ "type": "live_tool", "text": t.into() }),
        input: None,
    }
}

/// A screenshot pixel's coordinate, from the tool's arguments.
fn coord(args: &Value, k: &str) -> Result<f64, LiveErr> {
    args[k]
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 100_000.0)
        .ok_or_else(|| bad("invalid_params", format!("{k} must be a pixel of the screenshot")))
}

/// The size of a screenshot of a `w`×`h` picture whose long side is at most
/// `max_px`.
pub fn shot_size(w: u32, h: u32, max_px: u32) -> (u32, u32) {
    let long = w.max(h);
    if long <= max_px {
        return (w, h);
    }
    let sw = ((w as u64 * max_px as u64) / long as u64).max(1) as u32;
    let sh = ((h as u64 * max_px as u64) / long as u64).max(1) as u32;
    (sw, sh)
}

/// Nearest-neighbour downscale of an indexed picture so its long side is at
/// most `max_px`: screenshot pixel `i` shows source pixel `floor(i * W / w)`.
pub fn downscale(w: u32, h: u32, px: &[u8], max_px: u32) -> (u32, u32, Vec<u8>) {
    if w.max(h) <= max_px {
        return (w, h, px.to_vec());
    }
    let (sw, sh) = shot_size(w, h, max_px);
    let mut out = Vec::with_capacity((sw * sh) as usize);
    for y in 0..sh {
        let sy = (y as u64 * h as u64 / sh as u64) as usize;
        for x in 0..sw {
            let sx = (x as u64 * w as u64 / sw as u64) as usize;
            out.push(px[sy * w as usize + sx]);
        }
    }
    (sw, sh, out)
}

/// The source pixel under screenshot pixel (`x`, `y`) of a `sw`×`sh`
/// screenshot of a `w`×`h` source, as the normalised point `live.input`
/// takes (which [`wire::to_pixel`] maps back to exactly that pixel).
pub fn map_point(x: f64, y: f64, (sw, sh): (u32, u32), (w, h): (u32, u32)) -> (f64, f64) {
    let f = |v: f64, s: u32, n: u32| -> f64 {
        let p = ((v.floor() * n as f64) / s as f64)
            .floor()
            .clamp(0.0, n.saturating_sub(1) as f64);
        if n <= 1 {
            0.0
        } else {
            p / (n - 1) as f64
        }
    };
    (f(x, sw, w), f(y, sh, h))
}

/// An 8-bit indexed PNG of the test pattern's palette.
pub fn png_indexed(w: u32, h: u32, px: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = vec![];
    {
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(png::ColorType::Indexed);
        e.set_depth(png::BitDepth::Eight);
        e.set_palette(palette_rgb());
        let mut wr = e.write_header().map_err(|e| e.to_string())?;
        wr.write_image_data(px).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

impl LiveManager {
    /// The stream an agent may look at for `source`: open and watched, or
    /// with agents let in.
    fn seen(&self, source: &str) -> Option<(&String, &Stream)> {
        let all: Vec<_> = self.streams.iter().filter(|(_, s)| s.source == source).collect();
        all.iter()
            .find(|(_, s)| s.agents)
            .or_else(|| all.iter().find(|(_, s)| s.viewers > 0))
            .copied()
    }

    /// `live.tool {tool, args, agent}` from the local socket. `key` names the
    /// caller for its limits (the MCP server's process); `welcomed` is
    /// whether the gateway is there to audit input.
    pub fn tool(&mut self, p: &Value, key: &str, welcomed: bool, now: Instant) -> Result<ToolDone, LiveErr> {
        let tool = p["tool"].as_str().unwrap_or("");
        let args = if p["args"].is_object() {
            &p["args"]
        } else {
            &Value::Null
        };
        match tool {
            "live_sources" => Ok(self.tool_sources()),
            "live_device_action" => self.tool_device_action(args, key, welcomed, now),
            "live_screenshot" => self.tool_screenshot(args, key, now),
            "live_fingerprint" => self.tool_fingerprint(args, key, now),
            "live_tap" | "live_swipe" | "live_type" | "live_key" | "live_scroll" => {
                self.tool_input(tool, args, key, welcomed, now)
            }
            _ => Err(bad("invalid_params", format!("unknown tool: {tool:.40}"))),
        }
    }

    fn tool_sources(&self) -> ToolDone {
        let mut out = vec![];
        for s in self.sources()["sources"].as_array().into_iter().flatten() {
            let id = s["id"].as_str().unwrap_or("");
            let mine: Vec<_> = self.streams.values().filter(|st| st.source == id).collect();
            out.push(json!({
                "source": id,
                "name": s["name"],
                "width": s["width"],
                "height": s["height"],
                "watched": mine.iter().any(|st| st.viewers > 0),
                "agentsMayControl": mine.iter().any(|st| st.agents),
                "paused": mine.iter().any(|st| st.agents && st.paused),
            }));
        }
        ToolDone {
            result: json!({ "type": "live_tool", "sources": out }),
            input: None,
        }
    }

    fn source_arg(&mut self, args: &Value, key: &str, now: Instant) -> Result<String, LiveErr> {
        if let Some(s) = args["source"].as_str() {
            if !wire::valid_source_id(s) {
                return Err(bad("invalid_params", "source must be a source id"));
            }
            return Ok(s.to_owned());
        }
        if let Some(s) = self.agents.get(key, now).last_source.clone() {
            return Ok(s);
        }
        let granted: Vec<_> = self
            .streams
            .values()
            .filter(|s| s.agents)
            .map(|s| s.source.clone())
            .collect();
        match granted.as_slice() {
            [one] => Ok(one.clone()),
            _ => Err(bad("invalid_params", "name the source (see live_sources)")),
        }
    }

    fn tool_screenshot(&mut self, args: &Value, key: &str, now: Instant) -> Result<ToolDone, LiveErr> {
        let source = self.source_arg(args, key, now)?;
        let max_px = match args.get("max_px").filter(|v| !v.is_null()) {
            None => wire::SCREENSHOT_MAX_PX,
            Some(v) => v
                .as_u64()
                .filter(|n| *n >= 16)
                .ok_or_else(|| bad("invalid_params", "max_px must be a whole number of pixels, at least 16"))?
                .min(wire::SCREENSHOT_MAX_PX as u64) as u32,
        };
        let Some((_, s)) = self.seen(&source) else {
            return Err(not_seen());
        };
        let (w, h) = s.size();
        let rgb = s.rgb();
        let a = self.agents.get(key, now);
        if !a.shots.take(wire::AGENT_SHOTS_PER_SECOND, now) {
            return Err(bad("rate_limited", "at most 2 screenshots a second"));
        }
        let (sw, sh, png) = match rgb {
            // True colour (window share): averaged down, a full-colour PNG.
            Some((_, _, rgb)) => {
                let (sw, sh) = shot_size(w, h, max_px);
                let small = crate::live_window::scale_rgb(&rgb, w, h, sw, sh);
                (sw, sh, crate::live_window::png_rgb(sw, sh, &small))
            }
            None => {
                let (_, _, px) = self.seen(&source).map(|(_, s)| s.pixels()).ok_or_else(not_seen)?;
                let (sw, sh, small) = downscale(w, h, &px, max_px);
                (sw, sh, png_indexed(sw, sh, &small))
            }
        };
        let png = png.map_err(|e| bad("internal", e))?;
        let a = self.agents.get(key, now);
        a.shot_size.insert(source.clone(), (sw, sh));
        a.last_source = Some(source.clone());
        Ok(ToolDone {
            result: json!({
                "type": "live_tool",
                "source": source,
                "width": sw,
                "height": sh,
                "png": base64::engine::general_purpose::STANDARD.encode(png),
            }),
            input: None,
        })
    }

    /// A cheap digest of the picture (for `live_wait_idle`; not rate-limited,
    /// held to the same rule as a screenshot).
    fn tool_fingerprint(&mut self, args: &Value, key: &str, now: Instant) -> Result<ToolDone, LiveErr> {
        let source = self.source_arg(args, key, now)?;
        let Some((_, s)) = self.seen(&source) else {
            return Err(not_seen());
        };
        let px = s.rgb().map_or_else(|| s.pixels().2, |(_, _, rgb)| rgb);
        let mut h = std::collections::hash_map::DefaultHasher::new();
        px.hash(&mut h);
        Ok(ToolDone {
            result: json!({ "type": "live_tool", "fingerprint": format!("{:016x}", h.finish()) }),
            input: None,
        })
    }

    fn tool_input(
        &mut self,
        tool: &str,
        args: &Value,
        key: &str,
        welcomed: bool,
        now: Instant,
    ) -> Result<ToolDone, LiveErr> {
        let (id, source) = self.agent_stream(args, key, welcomed, now)?;
        let s = &self.streams[&id];
        let src_size = s.size();
        let a = self.agents.get(key, now);
        let shot = a.shot_size.get(&source).copied().unwrap_or(src_size);
        let at = |x: f64, y: f64| map_point(x, y, shot, src_size);
        self.tool_events(tool, args, key, id, source, at, now)
    }

    /// The stream an agent may drive for the named source: agents let in,
    /// no person holding it, and the runner online (so the input is audited).
    fn agent_stream(
        &mut self,
        args: &Value,
        key: &str,
        welcomed: bool,
        now: Instant,
    ) -> Result<(String, String), LiveErr> {
        let source = self.source_arg(args, key, now)?;
        let granted = self.streams.iter().find(|(_, s)| s.source == source && s.agents);
        let Some((id, s)) = granted else {
            return Err(bad(
                "control_off",
                "the person has not let agents control this; ask them to switch on Let agents control this in the live view",
            ));
        };
        if !wire::agent_may_input(s.agents, s.paused) {
            return Err(bad(
                "paused",
                "a person has taken control; wait until they hand it back",
            ));
        }
        if !welcomed {
            return Err(bad(
                "offline",
                "the runner is not connected, so agent input cannot be recorded",
            ));
        }
        Ok((id.clone(), source))
    }

    /// `live_device_action {source?, action, value?}`: a device's own action
    /// (crate::live_devices), under the same grant as agent input.
    fn tool_device_action(
        &mut self,
        args: &Value,
        key: &str,
        welcomed: bool,
        now: Instant,
    ) -> Result<ToolDone, LiveErr> {
        let action = args["action"]
            .as_str()
            .filter(|a| (1..=32).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
            .ok_or_else(|| bad("invalid_params", "action must be a device action such as home"))?
            .to_owned();
        match action.as_str() {
            "screenshot" => return Err(bad("not_supported", "use live_screenshot for a picture")),
            // A build to install is a person's choice in the viewer, not an agent's.
            "install" => return Err(bad("not_supported", "installing a build is for a person in the viewer")),
            _ => {}
        }
        let value = args["value"].as_str().filter(|v| v.len() <= 512).map(str::to_owned);
        let (id, source) = self.agent_stream(args, key, welcomed, now)?;
        if !self.streams[&id].devices {
            return Ok(text("no device actions for this source"));
        }
        let a = self.agents.get(key, now);
        if !a.inputs.take(wire::AGENT_INPUTS_PER_SECOND, now) {
            return Err(bad("rate_limited", "at most 10 inputs a second"));
        }
        a.last_source = Some(source);
        let s = self.streams.get_mut(&id).expect("found above");
        s.device_action(&action, value.as_deref())
            .map_err(|why| bad("not_supported", why))?;
        Ok(ToolDone {
            result: json!({ "type": "live_tool", "text": format!("done ({action})") }),
            input: Some((id, "live_device_action".to_owned())),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn tool_events(
        &mut self,
        tool: &str,
        args: &Value,
        key: &str,
        id: String,
        source: String,
        at: impl Fn(f64, f64) -> (f64, f64),
        now: Instant,
    ) -> Result<ToolDone, LiveErr> {
        let a = self.agents.get(key, now);
        let ptr = |action, (x, y): (f64, f64)| LiveEvent::Pointer {
            action,
            x,
            y,
            button: Some(0),
        };
        let events = match tool {
            "live_tap" => {
                let p = at(coord(args, "x")?, coord(args, "y")?);
                vec![ptr(PointerAction::Down, p), ptr(PointerAction::Up, p)]
            }
            "live_swipe" => {
                let (x1, y1, x2, y2) = (
                    coord(args, "x1")?,
                    coord(args, "y1")?,
                    coord(args, "x2")?,
                    coord(args, "y2")?,
                );
                let mut v = vec![ptr(PointerAction::Down, at(x1, y1))];
                for i in 1..SWIPE_STEPS {
                    let t = i as f64 / SWIPE_STEPS as f64;
                    v.push(ptr(PointerAction::Move, at(x1 + (x2 - x1) * t, y1 + (y2 - y1) * t)));
                }
                v.push(ptr(PointerAction::Up, at(x2, y2)));
                v
            }
            "live_type" => {
                let t = args["text"].as_str().unwrap_or("");
                let n = t.encode_utf16().count();
                if !(1..=wire::MAX_TEXT).contains(&n) {
                    return Err(bad(
                        "invalid_params",
                        format!("text must be 1 to {} characters", wire::MAX_TEXT),
                    ));
                }
                vec![LiveEvent::Text(t.to_owned())]
            }
            "live_key" => {
                let k = args["key"].as_str().unwrap_or("");
                if !(1..=32).contains(&k.encode_utf16().count()) {
                    return Err(bad("invalid_params", "key must be a key name such as Enter"));
                }
                vec![
                    LiveEvent::Key {
                        down: true,
                        key: k.to_owned(),
                    },
                    LiveEvent::Key {
                        down: false,
                        key: k.to_owned(),
                    },
                ]
            }
            _ => {
                let (x, y) = at(coord(args, "x")?, coord(args, "y")?);
                let d = |k: &str| {
                    args[k]
                        .as_f64()
                        .filter(|v| v.is_finite() && v.abs() <= 1e6)
                        .ok_or_else(|| bad("invalid_params", format!("{k} must be a number of pixels")))
                };
                vec![LiveEvent::Scroll {
                    x,
                    y,
                    dx: d("dx")?,
                    dy: d("dy")?,
                }]
            }
        };
        if !a.inputs.take(wire::AGENT_INPUTS_PER_SECOND, now) {
            return Err(bad("rate_limited", "at most 10 inputs a second"));
        }
        a.last_source = Some(source);
        let n = events.len();
        if let Some(s) = self.streams.get_mut(&id) {
            s.apply(&events, now);
        }
        Ok(ToolDone {
            result: json!({ "type": "live_tool", "text": format!("done ({n} events)") }),
            input: Some((id, tool.to_owned())),
        })
    }
}

fn not_seen() -> LiveErr {
    bad(
        "not_watched",
        "nobody has this source open and agents were not let in; ask the person to open it in the live view",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::{LiveOptions, DOT_RGB, TEST_H, TEST_SOURCE, TEST_W};
    use std::time::Duration;

    fn mgr() -> LiveManager {
        LiveManager::new(LiveOptions {
            test_source: true,
            windows: false,
            devices: false,
            idle_no_viewer: Duration::from_secs(120),
            idle_no_input: Duration::from_secs(1800),
            local_control: true,
            video: true,
        })
    }

    fn open(m: &mut LiveManager, now: Instant) -> String {
        let r = m.open(&json!({"source": TEST_SOURCE}), now).unwrap();
        r["stream"].as_str().unwrap().to_owned()
    }

    fn call(m: &mut LiveManager, tool: &str, args: Value, now: Instant) -> Result<ToolDone, LiveErr> {
        m.tool(&json!({"tool": tool, "args": args, "agent": "p1"}), "pid:1", true, now)
    }

    fn decode(r: &Value) -> (u32, u32, Vec<u8>, Vec<u8>) {
        let b = base64::engine::general_purpose::STANDARD
            .decode(r["png"].as_str().unwrap())
            .unwrap();
        let d = png::Decoder::new(std::io::Cursor::new(b));
        let mut rd = d.read_info().unwrap();
        let mut buf = vec![0; rd.output_buffer_size()];
        let info = rd.next_frame(&mut buf).unwrap();
        buf.truncate(info.buffer_size());
        let pal = rd.info().palette.as_ref().unwrap().to_vec();
        (info.width, info.height, buf, pal)
    }

    fn rgb(img: &(u32, u32, Vec<u8>, Vec<u8>), x: u32, y: u32) -> (u8, u8, u8) {
        let i = img.2[(y * img.0 + x) as usize] as usize * 3;
        (img.3[i], img.3[i + 1], img.3[i + 2])
    }

    #[test]
    fn grant_off_refuses_input_and_on_lets_it_land_with_a_dot() {
        let t = Instant::now();
        let mut m = mgr();
        let id = open(&mut m, t);
        m.set_viewers(&id, 1, t);
        let e = call(&mut m, "live_tap", json!({"source": TEST_SOURCE, "x": 10, "y": 10}), t).unwrap_err();
        assert_eq!(e.0, "control_off");
        m.set_agents(&json!({"stream": id, "on": true})).unwrap();
        let r = call(&mut m, "live_tap", json!({"source": TEST_SOURCE, "x": 100, "y": 50}), t).unwrap();
        assert_eq!(r.input, Some((id.clone(), "live_tap".into())));
        let shot = call(&mut m, "live_screenshot", json!({"source": TEST_SOURCE}), t).unwrap();
        let img = decode(&shot.result);
        assert_eq!((img.0, img.1), (TEST_W, TEST_H));
        assert_eq!(rgb(&img, 100, 50), DOT_RGB);
        // Unaudited input is never let through.
        let e = m
            .tool(
                &json!({"tool": "live_tap", "args": {"x": 1, "y": 1}}),
                "pid:1",
                false,
                t,
            )
            .unwrap_err();
        assert_eq!(e.0, "offline");
        // Off again, and gone with the stream.
        m.set_agents(&json!({"stream": id, "on": false})).unwrap();
        assert_eq!(
            call(&mut m, "live_key", json!({"key": "Enter"}), t).unwrap_err().0,
            "control_off"
        );
        m.set_agents(&json!({"stream": id, "on": true})).unwrap();
        m.close(&json!({"stream": id})).unwrap();
        let id2 = open(&mut m, t);
        m.set_viewers(&id2, 1, t);
        let e = call(&mut m, "live_tap", json!({"source": TEST_SOURCE, "x": 1, "y": 1}), t).unwrap_err();
        assert_eq!(e.0, "control_off");
    }

    #[test]
    fn a_person_taking_control_pauses_agents_until_handed_back() {
        let t = Instant::now();
        let mut m = mgr();
        let id = open(&mut m, t);
        m.set_agents(&json!({"stream": id, "on": true})).unwrap();
        let tap = json!({"source": TEST_SOURCE, "x": 5, "y": 5});
        call(&mut m, "live_tap", tap.clone(), t).unwrap();
        m.control(&json!({"stream": id, "on": true})).unwrap();
        assert_eq!(call(&mut m, "live_tap", tap.clone(), t).unwrap_err().0, "paused");
        let s = call(&mut m, "live_sources", json!({}), t).unwrap();
        assert_eq!(s.result["sources"][0]["paused"], true);
        // Handing back: control off (or the switch on again).
        m.control(&json!({"stream": id, "on": false})).unwrap();
        call(&mut m, "live_tap", tap.clone(), t).unwrap();
        m.control(&json!({"stream": id, "on": true})).unwrap();
        assert_eq!(call(&mut m, "live_tap", tap.clone(), t).unwrap_err().0, "paused");
        m.set_agents(&json!({"stream": id, "on": true})).unwrap();
        call(&mut m, "live_tap", tap, t).unwrap();
    }

    #[test]
    fn screenshots_only_of_what_is_watched_or_granted() {
        let t = Instant::now();
        let mut m = mgr();
        let src = json!({"source": TEST_SOURCE});
        assert_eq!(
            call(&mut m, "live_screenshot", src.clone(), t).unwrap_err().0,
            "not_watched"
        );
        let id = open(&mut m, t);
        assert_eq!(
            call(&mut m, "live_screenshot", src.clone(), t).unwrap_err().0,
            "not_watched"
        );
        assert_eq!(
            call(&mut m, "live_fingerprint", src.clone(), t).unwrap_err().0,
            "not_watched"
        );
        m.set_viewers(&id, 1, t);
        call(&mut m, "live_screenshot", src.clone(), t).unwrap();
        m.set_viewers(&id, 0, t);
        m.set_agents(&json!({"stream": id, "on": true})).unwrap();
        call(&mut m, "live_screenshot", src, t + Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn rate_limits_per_agent() {
        let t = Instant::now();
        let mut m = mgr();
        let id = open(&mut m, t);
        m.set_agents(&json!({"stream": id, "on": true})).unwrap();
        let tap = json!({"source": TEST_SOURCE, "x": 1, "y": 1});
        for _ in 0..10 {
            call(&mut m, "live_tap", tap.clone(), t).unwrap();
        }
        assert_eq!(call(&mut m, "live_tap", tap.clone(), t).unwrap_err().0, "rate_limited");
        // Another agent has its own budget.
        m.tool(&json!({"tool": "live_tap", "args": tap}), "pid:2", true, t)
            .unwrap();
        // A tenth of a second later one more.
        let t2 = t + Duration::from_millis(100);
        call(&mut m, "live_key", json!({"key": "a"}), t2).unwrap();
        assert_eq!(
            call(&mut m, "live_key", json!({"key": "a"}), t2).unwrap_err().0,
            "rate_limited"
        );
        let src = json!({"source": TEST_SOURCE});
        call(&mut m, "live_screenshot", src.clone(), t).unwrap();
        call(&mut m, "live_screenshot", src.clone(), t).unwrap();
        assert_eq!(
            call(&mut m, "live_screenshot", src.clone(), t).unwrap_err().0,
            "rate_limited"
        );
        call(&mut m, "live_screenshot", src, t + Duration::from_millis(500)).unwrap();
    }

    #[test]
    fn png_size_is_capped() {
        let px = vec![1u8; 4000 * 1000];
        let (w, h, small) = downscale(4000, 1000, &px, 1280);
        assert_eq!((w, h), (1280, 320));
        let png = png_indexed(w, h, &small).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        let t = Instant::now();
        let mut m = mgr();
        let id = open(&mut m, t);
        m.set_viewers(&id, 1, t);
        // Asking for more than the cap gets the cap; the test source is smaller.
        let r = call(
            &mut m,
            "live_screenshot",
            json!({"source": TEST_SOURCE, "max_px": 5000}),
            t,
        )
        .unwrap();
        assert_eq!(
            (r.result["width"].clone(), r.result["height"].clone()),
            (json!(TEST_W), json!(TEST_H))
        );
        let r = call(
            &mut m,
            "live_screenshot",
            json!({"source": TEST_SOURCE, "max_px": 160}),
            t,
        )
        .unwrap();
        let img = decode(&r.result);
        assert_eq!((img.0, img.1), (160, 90));
        let e = call(
            &mut m,
            "live_screenshot",
            json!({"source": TEST_SOURCE, "max_px": 2}),
            t + Duration::from_secs(1),
        );
        assert_eq!(e.unwrap_err().0, "invalid_params");
    }

    #[test]
    fn coordinates_map_from_screenshot_to_source_pixels() {
        assert_eq!(map_point(0.0, 0.0, (160, 90), (320, 180)), (0.0, 0.0));
        let (x, y) = map_point(40.0, 45.0, (160, 90), (320, 180));
        assert_eq!(wire::to_pixel(x, y, 320, 180), (80, 90));
        let (x, y) = map_point(9999.0, 9999.0, (160, 90), (320, 180));
        assert_eq!(wire::to_pixel(x, y, 320, 180), (319, 179));
        let t = Instant::now();
        let mut m = mgr();
        let id = open(&mut m, t);
        m.set_agents(&json!({"stream": id, "on": true})).unwrap();
        call(
            &mut m,
            "live_screenshot",
            json!({"source": TEST_SOURCE, "max_px": 160}),
            t,
        )
        .unwrap();
        // No source: the one from the last screenshot, in its pixels.
        call(&mut m, "live_tap", json!({"x": 40, "y": 45}), t).unwrap();
        let full = call(&mut m, "live_screenshot", json!({"source": TEST_SOURCE}), t).unwrap();
        assert_eq!(rgb(&decode(&full.result), 80, 90), DOT_RGB);
    }

    #[test]
    fn the_other_tools() {
        let t = Instant::now();
        let mut m = mgr();
        // Device actions need the same grant as input.
        assert_eq!(
            call(&mut m, "live_device_action", json!({"action": "reboot"}), t)
                .unwrap_err()
                .0,
            "invalid_params"
        );
        // A picture is live_screenshot's; a build to install is a person's choice.
        for a in ["screenshot", "install"] {
            assert_eq!(
                call(&mut m, "live_device_action", json!({"action": a}), t)
                    .unwrap_err()
                    .0,
                "not_supported"
            );
        }
        let s = call(&mut m, "live_sources", json!({}), t).unwrap();
        assert_eq!(s.result["sources"][0]["source"], TEST_SOURCE);
        assert_eq!(s.result["sources"][0]["agentsMayControl"], false);
        assert!(s.result["sources"][0].get("thumbnail").is_none());
        assert_eq!(call(&mut m, "nope", json!({}), t).unwrap_err().0, "invalid_params");
        let id = open(&mut m, t);
        m.set_agents(&json!({"stream": id, "on": true})).unwrap();
        let r = call(
            &mut m,
            "live_device_action",
            json!({"source": TEST_SOURCE, "action": "home"}),
            t,
        )
        .unwrap();
        assert_eq!(r.result["text"], "no device actions for this source");
        assert_eq!(
            call(
                &mut m,
                "live_device_action",
                json!({"source": TEST_SOURCE, "action": "Home!"}),
                t
            )
            .unwrap_err()
            .0,
            "invalid_params"
        );
        let sw = call(&mut m, "live_swipe", json!({"x1": 0, "y1": 0, "x2": 100, "y2": 100}), t).unwrap();
        assert_eq!(sw.result["text"], "done (9 events)");
        call(&mut m, "live_type", json!({"text": "hi"}), t).unwrap();
        assert_eq!(
            call(&mut m, "live_type", json!({"text": ""}), t).unwrap_err().0,
            "invalid_params"
        );
        call(&mut m, "live_scroll", json!({"x": 5, "y": 5, "dx": 0, "dy": 40}), t).unwrap();
        assert_eq!(
            call(&mut m, "live_tap", json!({"x": -1, "y": 0}), t).unwrap_err().0,
            "invalid_params"
        );
    }
}
