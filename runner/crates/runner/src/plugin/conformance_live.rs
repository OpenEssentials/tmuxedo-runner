//! The `live` section of the plugin conformance suite (docs/design/
//! live-view.md §7, §9), for `kind = "live-source"` packages. It replaces
//! the agent steps (screens, hooks, cli) for a live source:
//!
//! - **live/admit** — the host admits the source (a clean live-source
//!   manifest, allowed at this tier). Live sources are built in only in v1,
//!   so a package without built-in code fails here with the reason.
//! - **live/sources** — it lists at least one source, or says why nothing
//!   can be shared here ([`crate::live_source::LiveSource::unavailable`],
//!   e.g. window share on a machine without a display), and the host
//!   refuses none of them (declared kind, `<kind>:` id, not one of
//!   tmuxedo's own windows).
//! - **live/capture** — the first source opens; picture size, codec, frame
//!   rate, pixels and the encoded picture agree with what it listed.
//! - **live/host rules** — driven through the real live manager: no picture
//!   without a viewer, no input before control, and control (and the agent
//!   grant) refused outright without `live.input`. Control is granted and
//!   a click sent only to a `test` source: a real window on the machine
//!   running the suite is never driven.
//! - **live/input echo** — a `test` source draws a pointer-down as the dot
//!   colour where it landed (the test pattern's promise, design §9).

use super::conformance::Report;
use super::manifest::{Manifest, LIVE_DEVICES, LIVE_INPUT};
use crate::live::{LiveManager, LiveOptions};
use crate::live_source::{builtin_code, Plugged, Sources};
use serde_json::json;
use std::time::{Duration, Instant};
use tmuxedo_protocol::live::{self as wire, LiveEvent, LiveFrame, PointerAction};

/// The palette index the test pattern draws an input dot with.
const DOT_INDEX: u8 = 2;

/// Run the live section for `m` (its lint is already in `r`).
pub(super) fn run(m: &Manifest, r: &mut Report) {
    let admit = |m: &Manifest| -> Result<Plugged, String> {
        let code = builtin_code(&m.id).ok_or_else(|| {
            let mut why = m.tier_refusals("local");
            why.insert(0, format!("no built-in code for live source {}", m.id));
            why.join("; ")
        })?;
        if code.manifest() != m {
            return Err("the package's plugin.toml is not the manifest built into this runner".into());
        }
        Plugged::new(code, "builtin")
    };
    let plugged = match admit(m) {
        Ok(p) => {
            r.push("live/admit", Ok(format!("input {}, devices {}", p.input, p.devices)));
            p
        }
        Err(e) => {
            r.push("live/admit", Err(e));
            return;
        }
    };
    r.push("live/sources", sources(&plugged));
    r.push("live/capture", capture(m));
    r.push("live/host rules", host_rules(m));
    if m.live.as_ref().is_some_and(|l| l.kinds.iter().any(|k| k == "test")) {
        r.push("live/input echo", echo(m));
    }
}

fn sources(p: &Plugged) -> Result<String, String> {
    let code = builtin_code(&p.id).ok_or("no built-in code")?;
    let me = std::process::id();
    let listed = code.sources();
    let refused: Vec<String> = listed
        .iter()
        .filter_map(|s| p.refuse(s, me).map(|why| format!("{}: {why}", s.id)))
        .collect();
    if !refused.is_empty() {
        return Err(format!("the host refuses {}", refused.join(", ")));
    }
    if listed.is_empty() {
        let why = code.unavailable();
        if !why.is_empty() {
            return Ok(format!("none here: {}", why.join(" ")));
        }
        // A devices source lists what is booted or plugged in: a machine
        // with the tools and no device lists nothing.
        if p.devices {
            return Ok("none here: nothing is booted or plugged in".into());
        }
        return Err("no source listed (a built-in source lists at least one where it runs)".into());
    }
    for s in &listed {
        if let Some(t) = &s.thumbnail {
            if !t.starts_with(b"BM") {
                return Err(format!("{}: the thumbnail is not image/bmp", s.id));
            }
        }
    }
    Ok(format!("{} source(s)", listed.len()))
}

fn capture(m: &Manifest) -> Result<String, String> {
    let mut code = builtin_code(&m.id).ok_or("no built-in code")?;
    let listed: Vec<_> = code.sources().into_iter().take(1).collect();
    for s in &listed {
        let c = code.open(&s.id).ok_or_else(|| format!("{} did not open", s.id))?;
        let (w, h) = c.size();
        if (w, h) != (s.width, s.height) {
            return Err(format!("{}: listed {}x{}, opened {w}x{h}", s.id, s.width, s.height));
        }
        if c.codec().is_empty() {
            return Err(format!("{}: no codec", s.id));
        }
        if !(1..=60).contains(&c.fps()) {
            return Err(format!("{}: {} frames a second (1 to 60)", s.id, c.fps()));
        }
        let px = c.pixels(0);
        if px.len() != (w * h) as usize {
            return Err(format!("{}: {} pixels for {w}x{h}", s.id, px.len()));
        }
        if c.encode(0).is_empty() {
            return Err(format!("{}: an empty picture", s.id));
        }
    }
    Ok(format!("{} opened", listed.len()))
}

/// The host rules, through the live manager with only this plugin in it.
fn host_rules(m: &Manifest) -> Result<String, String> {
    let code = builtin_code(&m.id).ok_or("no built-in code")?;
    let Some(first) = code.sources().into_iter().next() else {
        return match code.unavailable().is_empty() && !m.has(LIVE_DEVICES) {
            true => Err("no source".into()),
            false => Ok("nothing to share here".into()),
        };
    };
    let (source, test) = (first.id, first.kind == "test");
    let opts = LiveOptions {
        test_source: false,
        windows: false,
        devices: false,
        idle_no_viewer: Duration::from_millis(wire::IDLE_NO_VIEWER_MS),
        idle_no_input: Duration::from_millis(wire::IDLE_NO_INPUT_MS),
        local_control: true,
        video: true,
    };
    let plugins = vec![Plugged::new(code, "builtin")?];
    let mut lm = LiveManager::with_sources(opts, Sources { plugins });
    let t0 = Instant::now();
    let opened = lm.open(&json!({ "source": source }), t0).map_err(|e| e.1)?;
    let id = opened["stream"].as_str().unwrap_or_default().to_owned();
    if !lm.tick(t0).0.is_empty() {
        return Err("a picture went out with nobody watching".into());
    }
    let click = json!({"stream": id, "events": [{"type": "pointer", "action": "down", "x": 0.5, "y": 0.5}]});
    match lm.input(&click, t0) {
        Err(("control_required", _)) => {}
        other => return Err(format!("input before control: {other:?}")),
    }
    let on = json!({"stream": id, "on": true});
    if m.has(LIVE_INPUT) {
        if test {
            lm.control(&on).map_err(|e| e.1)?;
            lm.input(&click, t0).map_err(|e| e.1)?;
        }
    } else {
        for (what, res) in [("control", lm.control(&on)), ("the agent grant", lm.set_agents(&on))] {
            if !matches!(res, Err(("input_unsupported", _))) {
                return Err(format!("{what} on a source without live.input: {res:?}"));
            }
        }
    }
    lm.set_viewers(&id, 1, t0);
    let frames = lm.tick(t0).0;
    let f = frames
        .first()
        .and_then(|b| LiveFrame::decode(b))
        .ok_or("no picture with a viewer")?;
    if f.stream != id || f.payload.is_empty() {
        return Err("the picture is not for the stream, or empty".into());
    }
    Ok("no picture unwatched, no input without control".into())
}

fn echo(m: &Manifest) -> Result<String, String> {
    if !m.has(LIVE_INPUT) {
        return Err("a test source must take input (live.input) to echo it".into());
    }
    let mut code = builtin_code(&m.id).ok_or("no built-in code")?;
    let s = code
        .sources()
        .into_iter()
        .find(|s| s.kind == "test")
        .ok_or("no test source listed")?;
    let mut c = code.open(&s.id).ok_or("it did not open")?;
    let (w, h) = c.size();
    c.input(&[LiveEvent::Pointer {
        action: PointerAction::Down,
        x: 0.25,
        y: 0.5,
        button: None,
    }]);
    let (x, y) = wire::to_pixel(0.25, 0.5, w, h);
    let px = c.pixels(1);
    if px.get((y * w + x) as usize) == Some(&DOT_INDEX) {
        Ok(format!("dot at {x},{y}"))
    } else {
        Err(format!("no dot at {x},{y} after a pointer-down"))
    }
}
