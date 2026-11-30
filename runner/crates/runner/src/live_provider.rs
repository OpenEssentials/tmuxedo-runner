//! Window share through a **capture provider** (docs/design/live-view.md §4,
//! macOS): Screen Recording and Accessibility attach to the binary that asks,
//! so on a Mac the signed tmuxedo app captures windows (ScreenCaptureKit) and
//! posts input (CGEvent), and hands both to the runner over `live.sock`, next
//! to `runner.sock` and shared the same way (crate::local::socket_group).
//!
//! The socket speaks messages of one JSON line each; a message with
//! `"bytes": n` is followed by exactly n raw bytes. One provider at a time:
//! a new connection replaces the old one.
//!
//! Provider → runner:
//! - `{"t":"sources","sources":[{id,name,app?,pid?,width,height}],"unavailable":[…]}`
//!   — everything it can share now (sent on connect and whenever it
//!   changes). Ids are `window:p-…`; any other id is dropped.
//! - `{"t":"frame","source","width","height","format":"bgra"|"rgb","bytes":n}`
//!   + the pixels, tightly packed, top row first — only for an open source.
//!
//! Runner → provider:
//! - `{"t":"list"}` — someone looks at the picker: send `sources` again.
//! - `{"t":"open","source","width","height","fps"}` — start capturing,
//!   pictures at most that size.
//! - `{"t":"input","source","events":[…]}` — `live.input` events the host
//!   let through (crate::live), in the wire format of tmuxedo_protocol::live.
//! - `{"t":"release","source"}` — control was handed back: let go of
//!   anything held down.
//! - `{"t":"close","source"}` — stop capturing.
//!
//! The host rules (crate::live_source) apply as to any source: tmuxedo's own
//! windows are never listed or opened, and input only reaches a source while
//! somebody holds control.

use crate::platform::LocalStream as UnixStream;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tmuxedo_protocol::live::LiveEvent;

use crate::live_source::{Capture, SourceInfo};
use crate::live_window::{fit, rgb_to_palette, scale_rgb, still, LastPicture, FPS, MAX_H, MAX_W};

/// The socket's file name, beside `runner.sock`.
pub const SOCKET_NAME: &str = "live.sock";
/// Every provider source id starts with this.
pub const ID_PREFIX: &str = "window:p-";
/// The longest JSON line accepted.
const MAX_LINE: usize = 1 << 20;
/// The biggest picture accepted (4K, four bytes a pixel).
const MAX_PICTURE: usize = 3840 * 2160 * 4;
/// Sources listed at most.
const MAX_SOURCES: usize = 64;
/// A provider that does not read its socket for this long is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

/// Shown when nothing provides windows on a Mac.
pub const NO_PROVIDER: &str =
    "Open the tmuxedo Mac app to share this Mac's windows (it asks for Screen Recording once).";

struct Picture {
    width: u32,
    height: u32,
    rgb: Arc<Vec<u8>>,
}

#[derive(Default)]
struct Hub {
    /// The connected provider: its number and the writing half.
    conn: Option<(u64, UnixStream)>,
    next: u64,
    sources: Vec<SourceInfo>,
    unavailable: Vec<String>,
    /// The newest picture of each open source.
    pictures: HashMap<String, Picture>,
}

/// The runner's end of `live.sock`.
#[derive(Clone, Default)]
pub struct ProviderHub {
    inner: Arc<Mutex<Hub>>,
}

impl ProviderHub {
    /// Listen on `path` (replacing a stale socket file).
    pub fn listen(path: &Path) -> std::io::Result<ProviderHub> {
        let _ = std::fs::remove_file(path);
        let listener = crate::platform::bind_local(path)?;
        share(path)?;
        let hub = ProviderHub::default();
        let h = hub.clone();
        std::thread::Builder::new()
            .name("live-provider".into())
            .spawn(move || {
                for conn in listener.incoming().flatten() {
                    h.accept(conn);
                }
            })?;
        Ok(hub)
    }

    /// A provider connected: it replaces any other.
    fn accept(&self, conn: UnixStream) {
        let Ok(writer) = conn.try_clone() else { return };
        let _ = writer.set_write_timeout(Some(WRITE_TIMEOUT));
        let n = {
            let mut g = self.lock();
            g.next += 1;
            let n = g.next;
            if let Some((_, old)) = g.conn.replace((n, writer)) {
                let _ = old.shutdown(std::net::Shutdown::Both);
            }
            g.sources.clear();
            g.unavailable.clear();
            g.pictures.clear();
            n
        };
        let h = self.clone();
        let _ = std::thread::Builder::new()
            .name("live-provider-conn".into())
            .spawn(move || {
                let mut r = BufReader::new(conn);
                while let Some((head, body)) = read_message(&mut r) {
                    h.on_message(n, &head, body);
                }
                h.gone(n);
            });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Hub> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn on_message(&self, n: u64, head: &Value, body: Vec<u8>) {
        let mut g = self.lock();
        if g.conn.as_ref().map(|c| c.0) != Some(n) {
            return;
        }
        match head["t"].as_str() {
            Some("sources") => {
                g.sources = parse_sources(&head["sources"]);
                g.unavailable = head["unavailable"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str())
                            .take(4)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let listed: Vec<String> = g.sources.iter().map(|s| s.id.clone()).collect();
                g.pictures.retain(|id, _| listed.contains(id));
            }
            Some("frame") => {
                if let Some((id, p)) = parse_frame(head, &body) {
                    if g.sources.iter().any(|s| s.id == id) {
                        g.pictures.insert(id, p);
                    }
                }
            }
            _ => {}
        }
    }

    /// Provider `n` went away: what it offered goes with it.
    fn gone(&self, n: u64) {
        let mut g = self.lock();
        if g.conn.as_ref().map(|c| c.0) == Some(n) {
            g.conn = None;
            g.sources.clear();
            g.unavailable.clear();
            g.pictures.clear();
        }
    }

    /// Send `msg` to the provider; a provider that cannot take it is dropped.
    fn send(&self, msg: Value) {
        let mut g = self.lock();
        let Some((_, w)) = g.conn.as_mut() else { return };
        let mut line = msg.to_string();
        line.push('\n');
        if w.write_all(line.as_bytes()).is_err() {
            let _ = w.shutdown(std::net::Shutdown::Both);
            g.conn = None;
        }
    }

    pub fn connected(&self) -> bool {
        self.lock().conn.is_some()
    }

    /// What the provider offers, and why some of it is not offered (asks it
    /// for a fresh list for next time).
    pub fn sources(&self) -> (Vec<SourceInfo>, Vec<String>) {
        if !self.connected() {
            return (vec![], vec![]);
        }
        self.send(json!({"t": "list"}));
        let g = self.lock();
        (g.sources.clone(), g.unavailable.clone())
    }

    /// Start capturing `id`, if the provider listed it.
    pub fn open(&self, id: &str) -> Option<Box<dyn Capture>> {
        let (w, h) = {
            let g = self.lock();
            g.conn.as_ref()?;
            let s = g.sources.iter().find(|s| s.id == id)?;
            fit(s.width, s.height, MAX_W, MAX_H)
        };
        self.send(json!({"t": "open", "source": id, "width": w, "height": h, "fps": FPS}));
        Some(Box::new(ProviderCapture {
            hub: self.clone(),
            id: id.to_string(),
            size: (w, h),
            last: LastPicture::default(),
        }))
    }

    /// The newest picture of `id` at `size`, or black before the first.
    fn picture(&self, id: &str, (w, h): (u32, u32)) -> Vec<u8> {
        let g = self.lock();
        match g.pictures.get(id) {
            Some(p) if (p.width, p.height) == (w, h) => p.rgb.to_vec(),
            Some(p) => scale_rgb(&p.rgb, p.width, p.height, w, h),
            None => vec![0; (w * h * 3) as usize],
        }
    }
}

/// `live.sock` beside `runner.sock`, shared like it.
pub fn socket_path() -> PathBuf {
    let runner = crate::paths::runner_socket();
    crate::platform::sibling_endpoint(&runner, SOCKET_NAME, crate::platform::pipe::Endpoint::Live)
}

fn share(path: &Path) -> std::io::Result<()> {
    match crate::local::socket_group() {
        Some(group) => {
            crate::platform::chown_group(path, &group)?;
            crate::platform::set_mode(path, 0o660)
        }
        None => crate::platform::set_mode(path, 0o600),
    }
}

/// The runner's hub: on macOS (or with `TMUXEDO_LIVE_PROVIDER=1`) it listens
/// on [`socket_path`] from the first time window share is built. None where
/// nothing provides windows, or when the socket cannot be bound.
pub fn global() -> Option<ProviderHub> {
    static HUB: OnceLock<Option<ProviderHub>> = OnceLock::new();
    HUB.get_or_init(|| {
        let on = cfg!(target_os = "macos") || tmuxedo_holder::env_var("LIVE_PROVIDER").as_deref() == Some("1");
        if !on {
            return None;
        }
        let path = socket_path();
        match ProviderHub::listen(&path) {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("live: cannot listen on {}: {e}", path.display());
                None
            }
        }
    })
    .clone()
}

/// One message: a JSON line, then its `bytes` if it has any. None at the end
/// of the stream or on anything malformed (the connection is then dropped).
fn read_message(r: &mut impl BufRead) -> Option<(Value, Vec<u8>)> {
    let mut line = Vec::new();
    let n = r.by_ref().take(MAX_LINE as u64 + 1).read_until(b'\n', &mut line).ok()?;
    if n == 0 || n > MAX_LINE {
        return None;
    }
    let head: Value = serde_json::from_slice(&line).ok()?;
    let len = match head.get("bytes") {
        None => 0,
        Some(b) => usize::try_from(b.as_u64()?).ok().filter(|&n| n <= MAX_PICTURE)?,
    };
    let mut body = vec![0; len];
    r.read_exact(&mut body).ok()?;
    Some((head, body))
}

fn parse_sources(v: &Value) -> Vec<SourceInfo> {
    let Some(a) = v.as_array() else { return vec![] };
    a.iter()
        .filter_map(|s| {
            let id = s["id"].as_str()?;
            if !id.starts_with(ID_PREFIX) || !tmuxedo_protocol::live::valid_source_id(id) {
                return None;
            }
            let dim = |k: &str| {
                s[k].as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| (1..=16384).contains(&n))
            };
            let name: String = s["name"].as_str().unwrap_or("Window").chars().take(120).collect();
            Some(SourceInfo {
                id: id.to_string(),
                kind: "window".into(),
                name,
                width: dim("width")?,
                height: dim("height")?,
                app: s["app"].as_str().map(|a| a.chars().take(120).collect()),
                pid: s["pid"].as_u64().and_then(|p| u32::try_from(p).ok()),
                thumbnail: None,
            })
        })
        .take(MAX_SOURCES)
        .collect()
}

fn parse_frame(head: &Value, body: &[u8]) -> Option<(String, Picture)> {
    let id = head["source"].as_str()?.to_string();
    let w = u32::try_from(head["width"].as_u64()?).ok().filter(|&n| n > 0)?;
    let h = u32::try_from(head["height"].as_u64()?).ok().filter(|&n| n > 0)?;
    let px = (w as usize).checked_mul(h as usize)?;
    let rgb = match head["format"].as_str()? {
        "bgra" if body.len() == px.checked_mul(4)? => body.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect(),
        "rgb" if body.len() == px.checked_mul(3)? => body.to_vec(),
        _ => return None,
    };
    Some((
        id,
        Picture {
            width: w,
            height: h,
            rgb: Arc::new(rgb),
        },
    ))
}

/// One window the provider captures.
struct ProviderCapture {
    hub: ProviderHub,
    id: String,
    size: (u32, u32),
    last: LastPicture,
}

impl ProviderCapture {
    fn picture(&self, frame: u64) -> Arc<Vec<u8>> {
        self.last.get(frame, || self.hub.picture(&self.id, self.size))
    }
}

impl Capture for ProviderCapture {
    fn size(&self) -> (u32, u32) {
        self.size
    }
    fn codec(&self) -> &'static str {
        "image/png"
    }
    fn fps(&self) -> u32 {
        FPS
    }
    fn pixels(&self, frame: u64) -> Vec<u8> {
        rgb_to_palette(&self.picture(frame))
    }
    fn rgb(&self, frame: u64) -> Option<Vec<u8>> {
        Some(self.picture(frame).to_vec())
    }
    fn encode(&self, frame: u64) -> Vec<u8> {
        let (w, h) = self.size;
        still(w, h, &self.picture(frame))
    }
    fn input(&mut self, events: &[LiveEvent]) {
        let events: Vec<Value> = events.iter().map(tmuxedo_protocol::live::event_json).collect();
        self.hub
            .send(json!({"t": "input", "source": self.id, "events": events}));
    }
    fn release(&mut self) {
        self.hub.send(json!({"t": "release", "source": self.id}));
    }
}

impl Drop for ProviderCapture {
    fn drop(&mut self) {
        self.hub.send(json!({"t": "close", "source": self.id}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use tmuxedo_protocol::live::PointerAction;

    /// A provider playing the Mac app.
    struct Fake {
        w: UnixStream,
        r: BufReader<UnixStream>,
    }

    impl Fake {
        fn connect(path: &Path) -> Fake {
            let s = UnixStream::connect(path).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            Fake {
                r: BufReader::new(s.try_clone().unwrap()),
                w: s,
            }
        }
        fn say(&mut self, head: Value, body: &[u8]) {
            let mut line = head.to_string();
            line.push('\n');
            self.w.write_all(line.as_bytes()).unwrap();
            self.w.write_all(body).unwrap();
        }
        fn hear(&mut self) -> Value {
            let mut l = String::new();
            self.r.read_line(&mut l).unwrap();
            serde_json::from_str(&l).unwrap()
        }
        /// The next message that is not a `list` request.
        fn hear_not_list(&mut self) -> Value {
            loop {
                let v = self.hear();
                if v["t"] != "list" {
                    return v;
                }
            }
        }
    }

    fn wait(what: &str, f: impl Fn() -> bool) {
        for _ in 0..200 {
            if f() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    fn hub() -> (tempfile::TempDir, PathBuf, ProviderHub) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(SOCKET_NAME);
        let h = ProviderHub::listen(&p).unwrap();
        (d, p, h)
    }

    fn list(f: &mut Fake) {
        f.say(
            json!({"t": "sources", "sources": [
                {"id": "window:p-42", "name": "Simulator — iPhone 16", "app": "com.apple.iphonesimulator", "pid": 7, "width": 2000, "height": 1000},
                {"id": "window:7", "name": "not a provider id", "width": 10, "height": 10},
                {"id": "window:p-43", "name": "no size"}
            ], "unavailable": ["Allow Accessibility to drive windows."]}),
            &[],
        );
    }

    #[test]
    fn a_provider_lists_windows_streams_pictures_and_takes_input() {
        let (_d, path, hub) = hub();
        assert_eq!(hub.sources(), (vec![], vec![]));
        let mut f = Fake::connect(&path);
        list(&mut f);
        wait("the list", || !hub.sources().0.is_empty());
        let (src, why) = hub.sources();
        assert_eq!(src.len(), 1, "only well-formed provider ids: {src:?}");
        assert_eq!(src[0].id, "window:p-42");
        assert_eq!(src[0].kind, "window");
        assert_eq!(src[0].app.as_deref(), Some("com.apple.iphonesimulator"));
        assert_eq!(why, ["Allow Accessibility to drive windows."]);

        assert!(hub.open("window:p-99").is_none(), "a source it did not list");
        let mut cap = hub.open("window:p-42").unwrap();
        let (w, h) = cap.size();
        assert_eq!((w, h), fit(2000, 1000, MAX_W, MAX_H));
        let open = f.hear_not_list();
        assert_eq!(
            open,
            json!({"t": "open", "source": "window:p-42", "width": w, "height": h, "fps": FPS})
        );
        // Black until the first picture.
        assert!(cap.rgb(0).unwrap().iter().all(|&b| b == 0));

        // A 2×1 BGRA picture: red, then blue.
        f.say(
            json!({"t": "frame", "source": "window:p-42", "width": 2, "height": 1, "format": "bgra", "bytes": 8}),
            &[0, 0, 255, 255, 255, 0, 0, 255],
        );
        wait("the picture", || hub.picture("window:p-42", (w, h))[..3] == [255, 0, 0]);
        let rgb = cap.rgb(2).unwrap();
        assert_eq!(rgb.len(), (w * h * 3) as usize);
        assert_eq!(rgb[rgb.len() - 3..], [0, 0, 255]);
        assert!(!cap.encode(3).is_empty());

        cap.input(&[LiveEvent::Pointer {
            action: PointerAction::Down,
            x: 0.5,
            y: 0.25,
            button: Some(0),
        }]);
        let input = f.hear_not_list();
        assert_eq!(input["t"], "input");
        assert_eq!(input["source"], "window:p-42");
        assert_eq!(input["events"][0]["x"], 0.5);
        cap.release();
        assert_eq!(f.hear_not_list(), json!({"t": "release", "source": "window:p-42"}));
        drop(cap);
        assert_eq!(f.hear_not_list(), json!({"t": "close", "source": "window:p-42"}));
    }

    #[test]
    fn bad_frames_are_ignored_and_bad_messages_drop_the_provider() {
        let (_d, path, hub) = hub();
        let mut f = Fake::connect(&path);
        list(&mut f);
        wait("the list", || !hub.sources().0.is_empty());
        let cap = hub.open("window:p-42").unwrap();
        // Wrong length for the size, an unlisted source, an unknown format: ignored.
        f.say(
            json!({"t": "frame", "source": "window:p-42", "width": 2, "height": 2, "format": "bgra", "bytes": 4}),
            &[9; 4],
        );
        f.say(
            json!({"t": "frame", "source": "window:p-1", "width": 1, "height": 1, "format": "rgb", "bytes": 3}),
            &[9; 3],
        );
        f.say(
            json!({"t": "frame", "source": "window:p-42", "width": 1, "height": 1, "format": "yuv", "bytes": 3}),
            &[9; 3],
        );
        list(&mut f);
        std::thread::sleep(Duration::from_millis(50));
        assert!(cap.rgb(0).unwrap().iter().all(|&b| b == 0));
        // A body bigger than any picture: the provider is dropped, and what it offered goes.
        f.say(
            json!({"t": "frame", "source": "window:p-42", "bytes": MAX_PICTURE + 1}),
            &[],
        );
        wait("the drop", || !hub.connected());
        assert_eq!(hub.sources(), (vec![], vec![]));
    }

    #[test]
    fn a_new_provider_replaces_the_old_one() {
        let (_d, path, hub) = hub();
        let mut a = Fake::connect(&path);
        list(&mut a);
        wait("a's list", || !hub.sources().0.is_empty());
        let _b = Fake::connect(&path);
        wait("b replaces a", || hub.sources().0.is_empty() && hub.connected());
        // a was shut: it reads the end of the stream.
        let mut l = String::new();
        loop {
            l.clear();
            if a.r.read_line(&mut l).unwrap_or(0) == 0 {
                break;
            }
        }
        drop(_b);
        wait("b gone", || !hub.connected());
    }

    #[test]
    fn window_share_offers_the_providers_windows_but_never_tmuxedos_own() {
        use crate::live_source::{LiveSource, Plugged};
        use crate::live_window::{Desk, WindowShare};
        let (_d, path, hub) = hub();
        let ws = WindowShare::new(Desk::from_env(None, None), None).with_provider(Some(hub.clone()));
        let plugged = Plugged::new(Box::new(ws), "builtin").unwrap();
        let mut f = Fake::connect(&path);
        f.say(
            json!({"t": "sources", "sources": [
                {"id": "window:p-1", "name": "Simulator", "app": "com.apple.iphonesimulator", "width": 400, "height": 800},
                {"id": "window:p-2", "name": "tmuxedo", "app": "dev.tmuxedo.mac", "width": 400, "height": 300}
            ], "unavailable": []}),
            &[],
        );
        wait("the list", || hub.sources().0.len() == 2);
        let listed: Vec<String> = plugged.sources().into_iter().map(|s| s.id).collect();
        assert_eq!(listed, ["window:p-1"]);
        assert!(plugged.unavailable().is_empty(), "{:?}", plugged.unavailable());
        // Nothing else is shared on this desk once the provider has gone.
        drop(f);
        wait("the provider gone", || !hub.connected());
        let ws = WindowShare::new(Desk::from_env(None, None), None).with_provider(Some(hub));
        assert!(ws.sources().is_empty());
    }
}
