//! Live view, slice 1 (docs/design/live-view.md): the runner's live-session
//! manager. It answers `live.sources`, `live.open`, `live.input`,
//! `live.control` and `live.close`, renders pictures for streams somebody
//! watches (the gateway's `live_viewers`) and stops streams nobody watches
//! ([`LiveOptions::idle_no_viewer`]) or drives ([`LiveOptions::idle_no_input`]).
//!
//! Sources are live-source plugins (crate::live_source, design §7): the
//! manager opens them only through [`crate::live_source::Sources`] and holds
//! every rule itself (viewers, control, the agent grant, idle stops); a
//! plugin only draws pictures and receives the input the manager lets
//! through. The only source so far is the built-in test pattern
//! (`test:pattern`, `plugins/test-pattern`), on only behind
//! `TMUXEDO_LIVE_TEST_SOURCE=1` (or [`LiveOptions::test_source`] in tests): a
//! moving pattern that draws every pointer-down as a red dot, so a test can
//! see its input arrive. Pictures are 8-bit palettized BMP
//! (`image/bmp`): no encoder dependency, and every browser decodes them with
//! `createImageBitmap`.
//!
//! Video (D-LV8, crate::live_video): a viewer that lists codecs in
//! `live.open {codecs}` gets the best one this runner encodes (platform
//! H.264 once built, else VP8/VP9 through libvpx), else stills. A video
//! stream sends a key frame first, whenever another viewer joins and on
//! `live.keyframe`; if its encoder fails it goes on in stills. Each LIVE
//! frame carries its codec tag. Real capture sources come later.
//!
//! Adaptive picture (crate::live_adapt): pictures are scaled to the size the
//! viewer shows them at (`live.open {fit}`, `live.adapt {fit}`), and the frame
//! rate follows the conditions (dropped pictures, encode time, the viewer's
//! `live.adapt {lag}`) between the protocol's FPS_MIN and the source's rate.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::live_adapt::{self, RateCtl};
use crate::live_source::{Capture, Sources};
use crate::live_video::{self, VideoEncoder, I420};
use base64::Engine as _;
use serde_json::{json, Value};
use tmuxedo_protocol::live::{self as wire, LiveEvent, LiveFrame};

/// The test pattern's source id.
pub const TEST_SOURCE: &str = "test:pattern";
/// The test pattern's size.
pub const TEST_W: u32 = 320;
pub const TEST_H: u32 = 180;
pub(crate) const THUMB_W: u32 = 80;
pub(crate) const THUMB_H: u32 = 45;
/// Pictures per second of the test pattern.
pub const TEST_FPS: u32 = 5;
/// Pointer-downs remembered (and drawn) per stream.
pub const MAX_DOTS: usize = 32;
/// The palette index of an input dot: pure red, used by nothing else.
const DOT: u8 = 2;
/// The colour of an input dot.
pub const DOT_RGB: (u8, u8, u8) = (255, 0, 0);
const DOT_RADIUS: i32 = 4;

#[derive(Debug, Clone)]
pub struct LiveOptions {
    /// Serve the test pattern (`TMUXEDO_LIVE_TEST_SOURCE=1`).
    pub test_source: bool,
    /// Offer window share: this machine's windows, its screen and a
    /// virtual display (`TMUXEDO_LIVE_WINDOWS=1`, crate::live_window).
    pub windows: bool,
    /// Offer Android emulators, USB phones and iOS Simulators
    /// (`TMUXEDO_LIVE_DEVICES=1`, crate::live_devices).
    pub devices: bool,
    /// A stream nobody watches stops after this.
    pub idle_no_viewer: Duration,
    /// A stream nobody sends input to stops after this.
    pub idle_no_input: Duration,
    /// `live.input`, `live.control` and `live.agents` also on the local
    /// socket. Off on a real runner: there they come only through the
    /// gateway, which checks the owner and the step-up, so a program on the
    /// machine (an agent) cannot grant itself control. Tests turn it on.
    pub local_control: bool,
    /// Offer video when a viewer can decode it (`TMUXEDO_LIVE_VIDEO=0`
    /// turns it off: stills only).
    pub video: bool,
}

impl LiveOptions {
    pub fn from_env() -> Self {
        Self {
            test_source: tmuxedo_holder::env_os("LIVE_TEST_SOURCE").is_some_and(|v| v == "1"),
            windows: tmuxedo_holder::env_os("LIVE_WINDOWS").is_some_and(|v| v == "1"),
            devices: tmuxedo_holder::env_os("LIVE_DEVICES").is_some_and(|v| v == "1"),
            idle_no_viewer: Duration::from_millis(wire::IDLE_NO_VIEWER_MS),
            idle_no_input: Duration::from_millis(wire::IDLE_NO_INPUT_MS),
            local_control: false,
            video: tmuxedo_holder::env_os("LIVE_VIDEO").is_none_or(|v| v != "0"),
        }
    }

    /// Any source to offer: decides the `live` hello feature.
    pub fn enabled(&self) -> bool {
        self.test_source || self.windows || self.devices
    }
}

pub(crate) struct Stream {
    pub(crate) source: String,
    /// The plugin that serves the source.
    pub(crate) plugin: String,
    /// Its manifest has `live.input`. Without it no input reaches the
    /// capture, and neither a person nor agents can take control.
    pub(crate) input: bool,
    /// Its manifest has `live.devices`: `live.action` reaches the capture.
    pub(crate) devices: bool,
    capture: Box<dyn Capture>,
    opened: Instant,
    pub(crate) viewers: u32,
    /// Since when nobody watches (None while somebody does).
    unwatched_since: Option<Instant>,
    last_input: Instant,
    control: bool,
    /// **Let agents control this** (design §6, D-LV2): off by default, gone
    /// with the stream.
    pub(crate) agents: bool,
    /// A person took control after agents were let in: agent input waits
    /// until they hand it back (`live.control off`, or `live.agents on` again).
    pub(crate) paused: bool,
    next_frame: Instant,
    pub(crate) frames: u64,
    /// The video encoder (None: stills).
    video: Option<Box<dyn VideoEncoder>>,
    /// The next video picture must be a key frame.
    want_key: bool,
    /// When a viewer's key-frame request was last honoured.
    last_key_request: Option<Instant>,
    /// The last video timestamp, ms (they must rise).
    last_pts_ms: Option<u64>,
    /// The viewer's picture box in device pixels (`fit`); None: full size.
    fit: Option<(u32, u32)>,
    /// The frame rate, following the conditions.
    rate: RateCtl,
    /// The viewer's last `live.adapt {lag}` (ms) and when it came.
    lag: Option<(u32, Instant)>,
    /// The outbound queue dropped a picture since the last beat.
    dropped: bool,
}

impl Stream {
    /// A device action on this stream's capture (crate::live_devices).
    pub(crate) fn device_action(&mut self, action: &str, value: Option<&str>) -> Result<Option<Vec<u8>>, String> {
        self.capture.action(action, value)
    }

    /// Input lands (a person's or an agent's alike, already let through by
    /// the grant rules): passed to the plugin only if it has `live.input`.
    pub(crate) fn apply(&mut self, events: &[LiveEvent], now: Instant) {
        if self.input {
            self.capture.input(events);
        }
        self.last_input = now;
        // Show the input at once instead of on the next beat.
        self.next_frame = now;
    }

    /// Encode the current picture as video: `(codec tag, key, data)` chunks.
    /// Empty for a still stream, or while the encoder buffers. An encoder
    /// error drops the encoder: the stream goes on in stills.
    fn video_frames(&mut self, timestamp_us: u64) -> Vec<(u32, bool, Vec<u8>)> {
        if self.video.is_none() {
            return vec![];
        }
        let (w, h) = self.picture_size();
        let pic = match self.rgb() {
            Some((sw, sh, rgb)) => I420::from_rgb(w, h, &live_adapt::scale_rgb(&rgb, sw, sh, w, h)),
            None => I420::from_palette(w, h, &self.picture().2, &palette_rgb()),
        };
        let Some(enc) = self.video.as_mut() else { return vec![] };
        let tag = wire::codec_tag(enc.codec()).unwrap_or(wire::CODEC_STILL);
        // Timestamps must rise, even for two pictures in one millisecond.
        let pts = (timestamp_us / 1000).max(self.last_pts_ms.map_or(0, |p| p + 1));
        self.last_pts_ms = Some(pts);
        match enc.encode(&pic, pts, self.want_key) {
            Ok(chunks) => {
                if chunks.iter().any(|c| c.key) {
                    self.want_key = false;
                }
                chunks.into_iter().map(|c| (tag, c.key, c.data)).collect()
            }
            Err(_) => {
                self.video = None;
                vec![]
            }
        }
    }

    /// The size pictures go out at: the source fitted to the viewer's box.
    pub(crate) fn picture_size(&self) -> (u32, u32) {
        let (w, h) = self.capture.size();
        self.fit.map_or((w, h), |(bw, bh)| wire::fit_size(w, h, bw, bh))
    }

    /// The picture for viewers: scaled to [`Stream::picture_size`].
    fn picture(&self) -> (u32, u32, Vec<u8>) {
        let (w, h, px) = self.pixels();
        let (nw, nh) = self.picture_size();
        (nw, nh, live_adapt::scale_px(&px, w, h, nw, nh))
    }

    /// One still for viewers: the plugin's own encoding at full size, else
    /// a BMP of the scaled picture.
    fn still(&self) -> Vec<u8> {
        if self.picture_size() == self.capture.size() {
            return self.capture.encode(self.frames);
        }
        let (w, h, px) = self.picture();
        bmp8(w, h, &px)
    }

    /// The picture as it is now: palette indices, row-major, top row first.
    pub(crate) fn pixels(&self) -> (u32, u32, Vec<u8>) {
        let (w, h) = self.capture.size();
        (w, h, self.capture.pixels(self.frames))
    }

    /// The picture as it is now in true colour, when the source has it
    /// ([`Capture::rgb`]).
    pub(crate) fn rgb(&self) -> Option<(u32, u32, Vec<u8>)> {
        let (w, h) = self.capture.size();
        self.capture.rgb(self.frames).map(|rgb| (w, h, rgb))
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        self.capture.size()
    }
}

pub type LiveErr = (&'static str, String);

fn bad(code: &'static str, msg: impl Into<String>) -> LiveErr {
    (code, msg.into())
}

/// A source whose plugin lacks `live.input`: nobody takes control of it.
fn no_input(plugin: &str) -> LiveErr {
    bad(
        "input_unsupported",
        format!("this source only shows pictures: its plugin {plugin} does not take input"),
    )
}

pub struct LiveManager {
    pub opts: LiveOptions,
    pub(crate) streams: BTreeMap<String, Stream>,
    /// The Live tools' per-agent state (crate::live_tools).
    pub(crate) agents: crate::live_tools::Agents,
    /// The live-source plugins (crate::live_source).
    pub(crate) sources: Sources,
}

impl LiveManager {
    pub fn new(opts: LiveOptions) -> Self {
        let sources = Sources::builtin(&opts);
        Self::with_sources(opts, sources)
    }

    /// A manager over `sources` (tests plug in fake sources here).
    pub(crate) fn with_sources(opts: LiveOptions, sources: Sources) -> Self {
        Self {
            opts,
            streams: BTreeMap::new(),
            agents: Default::default(),
            sources,
        }
    }

    /// The latest input on any open stream of `source` (a device loan's idle clock, crate::device_lease).
    pub fn last_input_for(&self, source: &str) -> Option<Instant> {
        self.streams
            .values()
            .filter(|s| s.source == source)
            .map(|s| s.last_input)
            .max()
    }

    pub fn is_open(&self, stream: &str) -> bool {
        self.streams.contains_key(stream)
    }

    pub fn sources(&self) -> Value {
        let sources: Vec<Value> = self
            .sources
            .list()
            .into_iter()
            .map(|(p, s)| {
                let mut v = json!({
                    "id": s.id, "kind": s.kind, "name": s.name, "width": s.width, "height": s.height,
                    "input": p.takes_input(&s.id),
                });
                if let Some(a) = s.app {
                    v["app"] = json!(a);
                }
                if let Some(t) = s.thumbnail {
                    v["thumbnail"] = json!(format!(
                        "data:image/bmp;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(t)
                    ));
                }
                v
            })
            .collect();
        let mut out = json!({ "type": "live_sources", "sources": sources });
        let unavailable: Vec<Value> = self
            .sources
            .unavailable()
            .into_iter()
            .map(|(plugin, reason)| json!({ "plugin": plugin, "reason": reason }))
            .collect();
        if !unavailable.is_empty() {
            out["unavailable"] = json!(unavailable);
        }
        out
    }

    pub fn open(&mut self, p: &Value, now: Instant) -> Result<Value, LiveErr> {
        let source = p["source"]
            .as_str()
            .filter(|s| wire::valid_source_id(s))
            .ok_or_else(|| bad("invalid_params", "source must be a source id"))?;
        if let Some(q) = p.get("quality").filter(|q| !q.is_null()) {
            if !matches!(q.as_str(), Some("low" | "medium" | "high")) {
                return Err(bad("invalid_params", "quality is low, medium or high"));
            }
        }
        let not_found = || bad("source_not_found", format!("no live source {source}"));
        if !self.sources.list().iter().any(|(_, s)| s.id == source) {
            return Err(not_found());
        }
        if self.streams.len() >= wire::MAX_STREAMS {
            return Err(bad(
                "too_many_streams",
                format!("at most {} live streams at once", wire::MAX_STREAMS),
            ));
        }
        let fit = wire::parse_fit(p.get("fit"))
            .ok_or_else(|| bad("invalid_params", "fit is {width, height} in device pixels"))?;
        let opened = self.sources.open(source).ok_or_else(not_found)?;
        let (w, h) = opened.capture.size();
        let (still, fps) = (opened.capture.codec(), opened.capture.fps());
        let (pw, ph) = fit.map_or((w, h), |(bw, bh)| wire::fit_size(w, h, bw, bh));
        let video = self.video_for(p, pw, ph, fps)?;
        let id = format!("ls_{}", hex::encode(crate::util::random_bytes(8)));
        self.streams.insert(
            id.clone(),
            Stream {
                source: source.to_owned(),
                plugin: opened.plugin,
                input: opened.input,
                devices: opened.devices,
                capture: opened.capture,
                opened: now,
                viewers: 0,
                unwatched_since: Some(now),
                last_input: now,
                control: false,
                agents: false,
                paused: false,
                next_frame: now,
                frames: 0,
                want_key: true,
                last_key_request: None,
                last_pts_ms: None,
                video: None,
                fit,
                rate: RateCtl::new(fps),
                lag: None,
                dropped: false,
            },
        );
        let mut out = json!({
            "type": "live_stream", "stream": id, "source": source, "width": w, "height": h,
            "codec": still, "still": still, "fps": fps, "control": false,
        });
        if let Some(enc) = video {
            let name = enc.codec();
            out["codec"] = json!(wire::codec_string(name).unwrap_or(name));
            out["video"] = json!(name);
            if let Some(s) = self.streams.get_mut(&id) {
                s.video = Some(enc);
            }
        }
        Ok(out)
    }

    /// `live.open {codecs}`: the video encoder for the best codec both the
    /// viewer and this runner know, or None (stills). Absent or empty
    /// `codecs` (an older viewer) means stills.
    fn video_for(&self, p: &Value, w: u32, h: u32, fps: u32) -> Result<Option<Box<dyn VideoEncoder>>, LiveErr> {
        let viewer: Vec<&str> = match p.get("codecs").filter(|c| !c.is_null()) {
            None => vec![],
            Some(Value::Array(a)) if a.len() <= 8 => a
                .iter()
                .map(|c| c.as_str().filter(|c| (1..=16).contains(&c.len())))
                .collect::<Option<_>>()
                .ok_or_else(|| bad("invalid_params", "codecs is a list of codec names"))?,
            Some(_) => return Err(bad("invalid_params", "codecs is a list of up to 8 codec names")),
        };
        if !self.opts.video || viewer.is_empty() {
            return Ok(None);
        }
        let runner = live_video::available();
        Ok(wire::pick_codec(&viewer, &runner).and_then(|c| live_video::open(c, w, h, fps)))
    }

    /// `live.keyframe {stream}`: a viewer could not decode (or just joined):
    /// the next picture is a key frame, sent now. Honoured at most every
    /// [`wire::KEYFRAME_MIN_MS`]; `key` says whether this one was.
    pub fn keyframe(&mut self, p: &Value, now: Instant) -> Result<Value, LiveErr> {
        let (id, s) = self.stream_mut(p)?;
        let min = Duration::from_millis(wire::KEYFRAME_MIN_MS);
        let honour = s.video.is_some() && s.last_key_request.is_none_or(|t| now.duration_since(t) >= min);
        if honour {
            s.last_key_request = Some(now);
            s.want_key = true;
            s.next_frame = now;
        }
        Ok(json!({ "type": "live_keyframe", "stream": id, "key": honour }))
    }

    /// `live.adapt {stream, fit?, lag?}`: the viewer's picture box (on
    /// resize) and how late its pictures arrive. Answers the picture size and
    /// frame rate the stream sends now.
    pub fn adapt(&mut self, p: &Value, now: Instant) -> Result<Value, LiveErr> {
        let fit = wire::parse_fit(p.get("fit"))
            .ok_or_else(|| bad("invalid_params", "fit is {width, height} in device pixels"))?;
        let lag = wire::parse_lag(p.get("lag")).ok_or_else(|| bad("invalid_params", "lag is whole milliseconds"))?;
        let (id, s) = self.stream_mut(p)?;
        if let Some(fit) = fit {
            let before = s.picture_size();
            s.fit = Some(fit);
            if s.picture_size() != before {
                // Show the new size at once; the encoder restarts on a key frame.
                s.want_key = true;
                s.next_frame = now;
            }
        }
        if let Some(lag) = lag {
            s.lag = Some((lag, now));
        }
        let (w, h) = s.picture_size();
        Ok(json!({ "type": "live_adapt", "stream": id, "width": w, "height": h, "fps": s.rate.fps() }))
    }

    /// The runner's outbound queue dropped pictures: every watched stream
    /// slows down on its next beat, and a video stream starts again from a
    /// key frame (its viewers missed a delta).
    pub fn note_dropped(&mut self) {
        for s in self.streams.values_mut().filter(|s| s.viewers > 0) {
            s.dropped = true;
            if s.video.is_some() {
                s.want_key = true;
            }
        }
    }

    fn stream_mut(&mut self, p: &Value) -> Result<(String, &mut Stream), LiveErr> {
        let id = p["stream"]
            .as_str()
            .filter(|s| wire::valid_stream_id(s))
            .ok_or_else(|| bad("invalid_params", "stream must be a stream id"))?
            .to_owned();
        match self.streams.get_mut(&id) {
            Some(s) => Ok((id, s)),
            None => Err(bad("stream_not_found", format!("no live stream {id}"))),
        }
    }

    pub fn control(&mut self, p: &Value) -> Result<Value, LiveErr> {
        let on = p["on"]
            .as_bool()
            .ok_or_else(|| bad("invalid_params", "on must be true or false"))?;
        let (id, s) = self.stream_mut(p)?;
        if on && !s.input {
            return Err(no_input(&s.plugin));
        }
        s.control = on;
        // A person taking control pauses the agents; giving it back resumes them.
        s.paused = on && s.agents;
        if !on {
            s.capture.release();
        }
        Ok(json!({ "type": "live_control", "stream": id, "control": on }))
    }

    /// `live.agents {stream, on}`: the **Let agents control this** switch.
    /// The gateway lets only the owner holding control (with a step-up
    /// ticket) turn it on. On also hands control to the agents (unpauses).
    pub fn set_agents(&mut self, p: &Value) -> Result<Value, LiveErr> {
        let on = p["on"]
            .as_bool()
            .ok_or_else(|| bad("invalid_params", "on must be true or false"))?;
        let (id, s) = self.stream_mut(p)?;
        if on && !s.input {
            return Err(no_input(&s.plugin));
        }
        s.agents = on;
        s.paused = false;
        Ok(json!({ "type": "live_agents", "stream": id, "agents": on }))
    }

    /// The grant rule's runner half: input only while control is on.
    pub fn input(&mut self, p: &Value, now: Instant) -> Result<Value, LiveErr> {
        let events = wire::parse_events(&p["events"])
            .ok_or_else(|| bad("invalid_params", "events must be 1 to 64 input events"))?;
        let (id, s) = self.stream_mut(p)?;
        if !s.control {
            return Err(bad("control_required", "take control of the stream first"));
        }
        s.apply(&events, now);
        Ok(json!({ "type": "live_input", "stream": id, "accepted": events.len() }))
    }

    /// `live.action {stream, action, value?}`: a device action (Home, Open
    /// URL, …), only for a devices source and only while a person holds
    /// control.
    pub fn action(&mut self, p: &Value) -> Result<Value, LiveErr> {
        let action = p["action"]
            .as_str()
            .filter(|a| (1..=32).contains(&a.len()) && a.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
            .ok_or_else(|| bad("invalid_params", "action must be a device action name"))?
            .to_string();
        let value = match p.get("value") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .filter(|v| v.len() <= 512)
                    .ok_or_else(|| bad("invalid_params", "value must be text of at most 512 bytes"))?
                    .to_string(),
            ),
        };
        let (id, s) = self.stream_mut(p)?;
        if !s.devices {
            return Err(bad("not_supported", "this source has no device actions"));
        }
        if !s.control {
            return Err(bad("control_required", "take control of the stream first"));
        }
        let png = s
            .capture
            .action(&action, value.as_deref())
            .map_err(|why| bad("not_supported", why))?;
        let mut out = json!({ "type": "live_action", "stream": id, "action": action });
        if let Some(png) = png {
            // A screenshot: full size, at most live_devices::SHOT_MAX bytes before base64.
            use base64::Engine as _;
            out["png"] = json!(base64::engine::general_purpose::STANDARD.encode(png));
        }
        Ok(out)
    }

    pub fn close(&mut self, p: &Value) -> Result<Value, LiveErr> {
        let (id, _) = self.stream_mut(p)?;
        self.streams.remove(&id);
        self.agents.forget_streams(&self.streams);
        Ok(json!({ "type": "live_closed", "stream": id }))
    }

    /// The gateway's `live_viewers {stream, n}`.
    pub fn set_viewers(&mut self, stream: &str, n: u32, now: Instant) {
        if let Some(s) = self.streams.get_mut(stream) {
            if n > s.viewers {
                // A new viewer cannot decode deltas: start it on a key frame.
                s.want_key = true;
            }
            s.viewers = n;
            if n == 0 {
                s.unwatched_since.get_or_insert(now);
            } else {
                s.unwatched_since = None;
                s.next_frame = now;
            }
        }
    }

    /// The gateway went away: nobody watches anything until it says otherwise.
    pub fn gateway_lost(&mut self, now: Instant) {
        for s in self.streams.values_mut() {
            s.viewers = 0;
            s.unwatched_since.get_or_insert(now);
        }
    }

    /// The streams that are open, for the gateway after a reconnect.
    pub fn streams(&self) -> Vec<String> {
        self.streams.keys().cloned().collect()
    }

    /// Stop idle streams and render the pictures that are due. Returns the
    /// LIVE frames to send and the streams that ended (with the reason).
    /// Any stream open (its pictures and idle checks need `tick`).
    pub fn has_streams(&self) -> bool {
        !self.streams.is_empty()
    }

    pub fn tick(&mut self, now: Instant) -> (Vec<Vec<u8>>, Vec<(String, &'static str)>) {
        let mut ended = vec![];
        for (id, s) in &self.streams {
            if s.unwatched_since
                .is_some_and(|t| now.duration_since(t) >= self.opts.idle_no_viewer)
            {
                ended.push((id.clone(), "idle_viewer"));
            } else if now.duration_since(s.last_input) >= self.opts.idle_no_input {
                ended.push((id.clone(), "idle_input"));
            }
        }
        for (id, _) in &ended {
            self.streams.remove(id);
        }
        self.agents.forget_streams(&self.streams);
        let mut frames = vec![];
        for (id, s) in self.streams.iter_mut() {
            // The host rule: pictures go out only while somebody watches.
            if s.viewers == 0 || now < s.next_frame {
                continue;
            }
            let timestamp_us = now.duration_since(s.opened).as_micros() as u64;
            let started = Instant::now();
            let mut out = s.video_frames(timestamp_us);
            if out.is_empty() && s.video.is_none() {
                out.push((wire::CODEC_STILL, true, s.still()));
            }
            // The frame rate follows drops, encode time and the viewer's lag.
            let sig = live_adapt::signal(s.dropped, started.elapsed(), s.rate.fps(), s.lag, now);
            s.dropped = false;
            s.rate.observe(now, sig);
            s.next_frame = now + s.rate.interval();
            s.frames += 1;
            for (codec, key, payload) in out {
                let f = LiveFrame {
                    stream: id.clone(),
                    key,
                    codec,
                    timestamp_us,
                    payload,
                };
                if let Ok(b) = f.encode() {
                    frames.push(b);
                }
            }
        }
        (frames, ended)
    }
}

/// The test pattern's palette: 0 black, 1 white, 2 the dot's red, 3.. bars.
const PALETTE: [(u8, u8, u8); 11] = [
    (0, 0, 0),
    (255, 255, 255),
    DOT_RGB,
    (40, 60, 120),
    (30, 110, 140),
    (40, 130, 80),
    (120, 130, 50),
    (140, 90, 40),
    (110, 60, 130),
    (70, 70, 80),
    (200, 200, 210),
];
const BARS: u8 = 7;

/// One test-pattern picture as an 8-bit BMP: diagonal bars that slide with
/// `frame`, a bouncing white block, a white cross at the pointer and a red
/// dot (drawn last) at every remembered pointer-down.
pub fn render_test(w: u32, h: u32, frame: u64, dots: &[(u32, u32)], pointer: Option<(u32, u32)>) -> Vec<u8> {
    bmp8(w, h, &test_pixels(w, h, frame, dots, pointer))
}

/// The test pattern's palette as RGB triples (for a PNG's PLTE).
pub fn palette_rgb() -> Vec<u8> {
    PALETTE.iter().flat_map(|&(r, g, b)| [r, g, b]).collect()
}

/// [`render_test`]'s picture as palette indices, row-major, top row first.
pub fn test_pixels(w: u32, h: u32, frame: u64, dots: &[(u32, u32)], pointer: Option<(u32, u32)>) -> Vec<u8> {
    let (wi, hi) = (w as i32, h as i32);
    let mut px = vec![0u8; (w * h) as usize];
    let shift = (frame * 4) as i64;
    let band = (w / 8).max(1) as i64;
    for y in 0..hi {
        for x in 0..wi {
            let k = ((x as i64 + y as i64 + shift) / band).rem_euclid(BARS as i64) as u8;
            px[(y * wi + x) as usize] = 3 + k;
        }
    }
    let put = |x: i32, y: i32, c: u8, px: &mut Vec<u8>| {
        if (0..wi).contains(&x) && (0..hi).contains(&y) {
            px[(y * wi + x) as usize] = c;
        }
    };
    // A block that bounces left and right, so motion is obvious.
    let side = (h / 6).max(2) as i32;
    let span = (wi - side).max(1) as i64;
    let t = (frame as i64 * 6) % (2 * span);
    let bx = if t < span { t } else { 2 * span - t } as i32;
    let by = hi / 6;
    for y in by..by + side {
        for x in bx..bx + side {
            put(x, y, 1, &mut px);
        }
    }
    if let Some((cx, cy)) = pointer {
        for d in -6..=6 {
            put(cx as i32 + d, cy as i32, 1, &mut px);
            put(cx as i32, cy as i32 + d, 1, &mut px);
        }
    }
    for &(dx, dy) in dots {
        for y in -DOT_RADIUS..=DOT_RADIUS {
            for x in -DOT_RADIUS..=DOT_RADIUS {
                if x * x + y * y <= DOT_RADIUS * DOT_RADIUS {
                    put(dx as i32 + x, dy as i32 + y, DOT, &mut px);
                }
            }
        }
    }
    px
}

/// An uncompressed bottom-up 8-bit BMP of `px` (row-major, top row first).
pub fn bmp8(w: u32, h: u32, px: &[u8]) -> Vec<u8> {
    let stride = (w as usize).div_ceil(4) * 4;
    let palette_len = 256 * 4;
    let offset = 14 + 40 + palette_len;
    let size = offset + stride * h as usize;
    let mut b = Vec::with_capacity(size);
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&(size as u32).to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&(offset as u32).to_le_bytes());
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&(w as i32).to_le_bytes());
    b.extend_from_slice(&(h as i32).to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&8u16.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    b.extend_from_slice(&((stride * h as usize) as u32).to_le_bytes());
    b.extend_from_slice(&2835u32.to_le_bytes());
    b.extend_from_slice(&2835u32.to_le_bytes());
    b.extend_from_slice(&256u32.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    for i in 0..256 {
        let (r, g, bl) = PALETTE.get(i).copied().unwrap_or((0, 0, 0));
        b.extend_from_slice(&[bl, g, r, 0]);
    }
    for y in (0..h as usize).rev() {
        let row = &px[y * w as usize..(y + 1) * w as usize];
        b.extend_from_slice(row);
        b.extend(std::iter::repeat_n(0u8, stride - w as usize));
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> LiveOptions {
        LiveOptions {
            test_source: true,
            windows: false,
            devices: false,
            idle_no_viewer: Duration::from_secs(120),
            idle_no_input: Duration::from_secs(1800),
            local_control: true,
            video: true,
        }
    }

    /// The colour of pixel (x, y) of an 8-bit BMP made by [`bmp8`].
    fn pixel(bmp: &[u8], x: u32, y: u32) -> (u8, u8, u8) {
        let w = i32::from_le_bytes(bmp[18..22].try_into().unwrap()) as usize;
        let h = i32::from_le_bytes(bmp[22..26].try_into().unwrap()) as usize;
        let off = u32::from_le_bytes(bmp[10..14].try_into().unwrap()) as usize;
        let stride = w.div_ceil(4) * 4;
        let idx = bmp[off + (h - 1 - y as usize) * stride + x as usize] as usize;
        let p = 54 + idx * 4;
        (bmp[p + 2], bmp[p + 1], bmp[p])
    }

    fn open(m: &mut LiveManager, now: Instant) -> String {
        let r = m.open(&json!({"source": TEST_SOURCE}), now).unwrap();
        r["stream"].as_str().unwrap().to_owned()
    }

    #[test]
    fn sources_only_with_the_test_flag() {
        let off = LiveManager::new(LiveOptions {
            test_source: false,
            ..opts()
        });
        assert_eq!(off.sources()["sources"], json!([]));
        let mut off = off;
        assert_eq!(
            off.open(&json!({"source": TEST_SOURCE}), Instant::now()).unwrap_err().0,
            "source_not_found"
        );
        let on = LiveManager::new(opts());
        let s = &on.sources()["sources"][0];
        assert_eq!(s["id"], TEST_SOURCE);
        assert!(s["thumbnail"].as_str().unwrap().starts_with("data:image/bmp;base64,Qk"));
    }

    /// A manager over one fake source (crate::live_source::tests::Fake).
    fn with_fake(
        caps: &str,
        list: Vec<crate::live_source::SourceInfo>,
    ) -> (LiveManager, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use crate::live_source::{tests::fake, Plugged};
        let f = fake(caps, "\"window\"", list);
        let inputs = f.inputs.clone();
        let plugins = vec![Plugged::new(Box::new(f), "builtin").unwrap()];
        (LiveManager::with_sources(opts(), Sources { plugins }), inputs)
    }

    #[test]
    fn a_source_without_live_input_never_gets_input_or_control() {
        use crate::live_source::tests::info;
        use std::sync::atomic::Ordering::SeqCst;
        let (mut m, inputs) = with_fake("\"live.capture\"", vec![info("window:7", "window")]);
        assert_eq!(
            m.sources()["sources"],
            json!([{"id": "window:7", "kind": "window", "name": "window:7", "width": 64, "height": 32, "input": false}])
        );
        let t0 = Instant::now();
        let r = m.open(&json!({"source": "window:7"}), t0).unwrap();
        assert_eq!(
            (r["width"].clone(), r["height"].clone(), r["fps"].clone()),
            (json!(64), json!(32), json!(5))
        );
        let id = r["stream"].as_str().unwrap().to_owned();
        let on = json!({"stream": id, "on": true});
        assert_eq!(m.control(&on).unwrap_err().0, "input_unsupported");
        assert_eq!(m.set_agents(&on).unwrap_err().0, "input_unsupported");
        let click = json!({"stream": id, "events": [{"type": "pointer", "action": "down", "x": 0.5, "y": 0.5}]});
        assert_eq!(m.input(&click, t0).unwrap_err().0, "control_required");
        // Giving control back is always allowed.
        m.control(&json!({"stream": id, "on": false})).unwrap();
        // Even input the manager applied by mistake never reaches the plugin.
        let ev = wire::parse_events(&click["events"]).unwrap();
        m.streams.get_mut(&id).unwrap().apply(&ev, t0);
        assert_eq!(inputs.load(SeqCst), 0);
        // Its pictures still go out while watched, and only then.
        assert!(m.tick(t0).0.is_empty());
        m.set_viewers(&id, 1, t0);
        assert_eq!(m.tick(t0).0.len(), 1);
        // A source the plugin does not list (or the host filtered) cannot be opened.
        assert_eq!(
            m.open(&json!({"source": "window:8"}), t0).unwrap_err().0,
            "source_not_found"
        );
    }

    #[test]
    fn with_live_input_input_reaches_the_plugin_only_under_control() {
        use crate::live_source::tests::info;
        use std::sync::atomic::Ordering::SeqCst;
        let mut own = info("window:1", "window");
        own.pid = Some(std::process::id());
        let (mut m, inputs) = with_fake(
            "\"live.capture\", \"live.input\"",
            vec![own, info("window:2", "window")],
        );
        assert_eq!(
            m.sources()["sources"].as_array().unwrap().len(),
            1,
            "never one of tmuxedo's own windows"
        );
        assert_eq!(m.sources()["sources"][0]["input"], true);
        let t0 = Instant::now();
        assert_eq!(
            m.open(&json!({"source": "window:1"}), t0).unwrap_err().0,
            "source_not_found"
        );
        let id = m.open(&json!({"source": "window:2"}), t0).unwrap()["stream"]
            .as_str()
            .unwrap()
            .to_owned();
        let click = json!({"stream": id, "events": [{"type": "pointer", "action": "down", "x": 0.5, "y": 0.5}]});
        assert_eq!(m.input(&click, t0).unwrap_err().0, "control_required");
        assert_eq!(inputs.load(SeqCst), 0);
        m.control(&json!({"stream": id, "on": true})).unwrap();
        m.input(&click, t0).unwrap();
        assert_eq!(inputs.load(SeqCst), 1);
        m.control(&json!({"stream": id, "on": false})).unwrap();
        assert_eq!(m.input(&click, t0).unwrap_err().0, "control_required");
        assert_eq!(inputs.load(SeqCst), 1);
    }

    #[test]
    fn the_bmp_is_well_formed() {
        let b = render_test(TEST_W, TEST_H, 3, &[], None);
        assert_eq!(&b[..2], b"BM");
        assert_eq!(u32::from_le_bytes(b[2..6].try_into().unwrap()) as usize, b.len());
        assert_eq!(b.len(), 14 + 40 + 1024 + 320 * 180);
        // Odd widths pad rows to four bytes.
        assert_eq!(bmp8(3, 2, &[0; 6]).len(), 14 + 40 + 1024 + 4 * 2);
    }

    #[test]
    fn input_needs_control_and_lands_on_the_mapped_pixel() {
        let mut m = LiveManager::new(opts());
        let t0 = Instant::now();
        let id = open(&mut m, t0);
        let click = json!({"stream": id, "events": [{"type": "pointer", "action": "down", "x": 0.25, "y": 0.5}]});
        assert_eq!(m.input(&click, t0).unwrap_err().0, "control_required");
        m.control(&json!({"stream": id, "on": true})).unwrap();
        assert_eq!(m.input(&click, t0).unwrap()["accepted"], 1);
        m.set_viewers(&id, 1, t0);
        let (frames, ended) = m.tick(t0);
        assert!(ended.is_empty());
        assert_eq!(frames.len(), 1);
        let f = LiveFrame::decode(&frames[0]).unwrap();
        assert_eq!(f.stream, id);
        assert!(f.key);
        assert_eq!(pixel(&f.payload, 80, 90), DOT_RGB);
        // Nothing else in the picture is the dot's colour.
        let plain = render_test(TEST_W, TEST_H, 0, &[], Some((10, 10)));
        for y in 0..TEST_H {
            for x in 0..TEST_W {
                assert_ne!(pixel(&plain, x, y), DOT_RGB);
            }
        }
        // Control off: input is refused again.
        m.control(&json!({"stream": id, "on": false})).unwrap();
        assert_eq!(m.input(&click, t0).unwrap_err().0, "control_required");
    }

    /// `live.action` reaches only a devices source, under control (crate::live_devices).
    #[test]
    fn device_actions_need_a_device_and_control() {
        let mut m = LiveManager::new(opts());
        let t0 = Instant::now();
        let id = m.open(&json!({"source": TEST_SOURCE}), t0).unwrap()["stream"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(
            m.action(&json!({"stream": id, "action": "Home!"})).unwrap_err().0,
            "invalid_params"
        );
        assert_eq!(
            m.action(&json!({"stream": id, "action": "home", "value": 3}))
                .unwrap_err()
                .0,
            "invalid_params"
        );
        assert_eq!(
            m.action(&json!({"stream": "ls_0000000000000000", "action": "home"}))
                .unwrap_err()
                .0,
            "stream_not_found"
        );
        // The test pattern is no device, control or not.
        assert_eq!(
            m.action(&json!({"stream": id, "action": "home"})).unwrap_err().0,
            "not_supported"
        );
        m.control(&json!({"stream": id, "on": true})).unwrap();
        assert_eq!(
            m.action(&json!({"stream": id, "action": "home"})).unwrap_err().0,
            "not_supported"
        );
        // A devices stream without control is refused before the device hears of it.
        m.streams.get_mut(&id).unwrap().devices = true;
        m.control(&json!({"stream": id, "on": false})).unwrap();
        assert_eq!(
            m.action(&json!({"stream": id, "action": "home"})).unwrap_err().0,
            "control_required"
        );
        m.control(&json!({"stream": id, "on": true})).unwrap();
        let (code, why) = m.action(&json!({"stream": id, "action": "home"})).unwrap_err();
        assert_eq!(
            (code, why.as_str()),
            ("not_supported", "this source has no device actions")
        );
    }

    #[test]
    fn bad_params_and_unknown_streams() {
        let mut m = LiveManager::new(opts());
        let t0 = Instant::now();
        assert_eq!(m.open(&json!({}), t0).unwrap_err().0, "invalid_params");
        assert_eq!(
            m.open(&json!({"source": TEST_SOURCE, "quality": "ultra"}), t0)
                .unwrap_err()
                .0,
            "invalid_params"
        );
        let id = open(&mut m, t0);
        m.control(&json!({"stream": id, "on": true})).unwrap();
        let bad_ev = json!({"stream": id, "events": [{"type": "pointer", "action": "down", "x": 2, "y": 0}]});
        assert_eq!(m.input(&bad_ev, t0).unwrap_err().0, "invalid_params");
        assert_eq!(
            m.close(&json!({"stream": "ls_0000000000000000"})).unwrap_err().0,
            "stream_not_found"
        );
        assert_eq!(m.close(&json!({"stream": id})).unwrap()["type"], "live_closed");
        assert!(!m.is_open(&id));
    }

    #[test]
    fn at_most_four_streams() {
        let mut m = LiveManager::new(opts());
        let t0 = Instant::now();
        for _ in 0..wire::MAX_STREAMS {
            open(&mut m, t0);
        }
        assert_eq!(
            m.open(&json!({"source": TEST_SOURCE}), t0).unwrap_err().0,
            "too_many_streams"
        );
    }

    #[test]
    fn frames_only_while_watched_and_at_the_frame_rate() {
        let mut m = LiveManager::new(opts());
        let t0 = Instant::now();
        let id = open(&mut m, t0);
        assert!(m.tick(t0).0.is_empty(), "nobody watches yet");
        m.set_viewers(&id, 2, t0);
        assert_eq!(m.tick(t0).0.len(), 1);
        assert!(m.tick(t0 + Duration::from_millis(50)).0.is_empty());
        assert_eq!(m.tick(t0 + Duration::from_millis(200)).0.len(), 1);
        m.set_viewers(&id, 0, t0 + Duration::from_millis(300));
        assert!(m.tick(t0 + Duration::from_millis(500)).0.is_empty());
    }

    #[test]
    fn idle_stops() {
        let mut m = LiveManager::new(opts());
        let t0 = Instant::now();
        // Nobody ever watches: stopped after two minutes, not before.
        let a = open(&mut m, t0);
        assert!(m.tick(t0 + Duration::from_secs(119)).1.is_empty());
        assert_eq!(
            m.tick(t0 + Duration::from_secs(120)).1,
            vec![(a.clone(), "idle_viewer")]
        );
        assert!(!m.is_open(&a));

        // Watched but never driven: stopped after thirty minutes.
        let b = open(&mut m, t0);
        m.set_viewers(&b, 1, t0);
        assert!(m.tick(t0 + Duration::from_secs(1799)).1.is_empty());
        // Input resets the clock.
        m.control(&json!({"stream": b, "on": true})).unwrap();
        let mv = json!({"stream": b, "events": [{"type": "pointer", "action": "move", "x": 0.5, "y": 0.5}]});
        m.input(&mv, t0 + Duration::from_secs(1799)).unwrap();
        assert!(m.tick(t0 + Duration::from_secs(1800)).1.is_empty());
        assert_eq!(
            m.tick(t0 + Duration::from_secs(1799 + 1800)).1,
            vec![(b.clone(), "idle_input")]
        );

        // The viewer leaves (or the gateway drops): the two-minute clock starts then.
        let c = open(&mut m, t0);
        m.set_viewers(&c, 1, t0);
        let t1 = t0 + Duration::from_secs(600);
        m.gateway_lost(t1);
        assert!(m.tick(t1 + Duration::from_secs(119)).1.is_empty());
        m.set_viewers(&c, 1, t1 + Duration::from_secs(119));
        assert!(m.tick(t1 + Duration::from_secs(300)).1.is_empty());
        m.set_viewers(&c, 0, t1 + Duration::from_secs(300));
        assert_eq!(m.tick(t1 + Duration::from_secs(420)).1, vec![(c, "idle_viewer")]);
    }

    /// A stand-in encoder: one chunk per picture, a key frame when asked
    /// (or first); fails on picture `fail_at`.
    struct FakeEnc {
        n: u64,
        fail_at: u64,
    }
    impl VideoEncoder for FakeEnc {
        fn codec(&self) -> &'static str {
            "vp8"
        }
        fn encode(&mut self, _: &I420, _: u64, key: bool) -> Result<Vec<live_video::Chunk>, String> {
            self.n += 1;
            if self.n == self.fail_at {
                return Err("broken".into());
            }
            Ok(vec![live_video::Chunk {
                key: key || self.n == 1,
                data: vec![self.n as u8],
            }])
        }
    }

    fn decode_all(frames: &[Vec<u8>]) -> Vec<(u32, bool)> {
        frames
            .iter()
            .map(|b| LiveFrame::decode(b).map(|f| (f.codec, f.key)).unwrap())
            .collect()
    }

    #[test]
    fn codecs_are_checked_and_unknown_ones_mean_stills() {
        let mut m = LiveManager::new(opts());
        let t0 = Instant::now();
        for bad_codecs in [json!("vp8"), json!([1]), json!([""]), json!(vec!["vp8"; 9])] {
            let e = m
                .open(&json!({"source": TEST_SOURCE, "codecs": bad_codecs}), t0)
                .unwrap_err();
            assert_eq!(e.0, "invalid_params");
        }
        for still in [json!(null), json!([]), json!(["av1", "theora"])] {
            let r = m.open(&json!({"source": TEST_SOURCE, "codecs": still}), t0).unwrap();
            assert_eq!(r["codec"], "image/bmp");
            assert_eq!(r["still"], "image/bmp");
            assert!(r.get("video").is_none());
            m.close(&json!({"stream": r["stream"]})).unwrap();
        }
        // Switched off: stills even for a codec this runner has.
        let mut off = LiveManager::new(LiveOptions { video: false, ..opts() });
        let r = off
            .open(&json!({"source": TEST_SOURCE, "codecs": ["vp8", "vp9"]}), t0)
            .unwrap();
        assert!(r.get("video").is_none());
    }

    #[test]
    fn a_still_stream_says_no_to_keyframes() {
        let mut m = LiveManager::new(opts());
        let t0 = Instant::now();
        let id = open(&mut m, t0);
        let r = m.keyframe(&json!({"stream": id}), t0).unwrap();
        assert_eq!(r, json!({"type": "live_keyframe", "stream": id, "key": false}));
        assert_eq!(
            m.keyframe(&json!({"stream": "ls_00"}), t0).unwrap_err().0,
            "invalid_params"
        );
        let gone = m.keyframe(&json!({"stream": "ls_0011223344556677"}), t0).unwrap_err();
        assert_eq!(gone.0, "stream_not_found");
        m.set_viewers(&id, 1, t0);
        assert_eq!(decode_all(&m.tick(t0).0), vec![(wire::CODEC_STILL, true)]);
    }

    #[test]
    fn video_keys_on_open_new_viewer_and_request_then_falls_back_to_stills() {
        let mut m = LiveManager::new(opts());
        let t0 = Instant::now();
        let id = open(&mut m, t0);
        m.streams.get_mut(&id).unwrap().video = Some(Box::new(FakeEnc { n: 0, fail_at: 7 }));
        let step = Duration::from_millis(200);
        let at = |k: u32| t0 + step * k;

        m.set_viewers(&id, 1, at(0));
        assert_eq!(
            decode_all(&m.tick(at(0)).0),
            vec![(wire::CODEC_VP8, true)],
            "key on open"
        );
        assert_eq!(decode_all(&m.tick(at(1)).0), vec![(wire::CODEC_VP8, false)]);
        m.set_viewers(&id, 2, at(2));
        assert_eq!(
            decode_all(&m.tick(at(2)).0),
            vec![(wire::CODEC_VP8, true)],
            "key for a new viewer"
        );
        m.set_viewers(&id, 1, at(3));
        assert_eq!(
            decode_all(&m.tick(at(3)).0),
            vec![(wire::CODEC_VP8, false)],
            "no key when one leaves"
        );

        // On request, at once; a second request within the limit is refused.
        let r = m
            .keyframe(&json!({"stream": id}), at(3) + Duration::from_millis(10))
            .unwrap();
        assert_eq!(r["key"], true);
        assert_eq!(
            m.keyframe(&json!({"stream": id}), at(3) + Duration::from_millis(20))
                .unwrap()["key"],
            false
        );
        let f = m.tick(at(3) + Duration::from_millis(10)).0;
        assert_eq!(decode_all(&f), vec![(wire::CODEC_VP8, true)], "key on request");
        assert!(m.keyframe(&json!({"stream": id}), at(6)).unwrap()["key"] == true);
        m.tick(at(6));

        // Timestamps rise and frames still stop while nobody watches.
        m.set_viewers(&id, 0, at(7));
        assert!(m.tick(at(7)).0.is_empty());

        // The encoder breaks (picture 7): the stream goes on in stills.
        m.set_viewers(&id, 1, at(8));
        assert_eq!(
            decode_all(&m.tick(at(8)).0),
            vec![(wire::CODEC_STILL, true)],
            "a still in its place"
        );
        assert_eq!(decode_all(&m.tick(at(9)).0), vec![(wire::CODEC_STILL, true)]);
        assert_eq!(m.keyframe(&json!({"stream": id}), at(10)).unwrap()["key"], false);
    }
}
