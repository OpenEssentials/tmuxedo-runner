//! Window share on Wayland (docs/design/live-view.md §4): the
//! xdg-desktop-portal **ScreenCast** and **RemoteDesktop** interfaces over
//! D-Bus, frames over PipeWire.
//!
//! Wayland lets no client read another's windows; the portal is the
//! sanctioned way. It shows the desktop's own picker (window or screen),
//! which is the consent step: nothing is shared until the person at the
//! machine picks. The picker's restore token (ScreenCast version 4 and
//! later, RemoteDesktop version 2 and later) is kept in the runner's state
//! directory ([`TOKEN_FILE`], mode 0600) and replaced after every pick, as
//! the portal hands out a new one each time, so a later open, even after a
//! restart, does not ask again.
//!
//! - **Listed** as one source, [`PORTAL_ID`] ("Choose a window or screen"),
//!   next to any XWayland windows the X11 slice lists.
//! - **Opened** without blocking the API: a thread runs the portal requests
//!   (the picker may stay open for a while) and then reads frames; until the
//!   first frame the picture is black, and it stays black when the person
//!   cancels the picker.
//! - **Frames**: the portal hands over a PipeWire remote (a file
//!   descriptor) and a node id. GStreamer's `pipewiresrc` reads it in a
//!   `gst-launch-1.0` child (nothing linked into the runner), scaled and
//!   letterboxed to the fixed picture size, packed RGB on its stdout; the
//!   newest frame feeds the same still/video path as X11
//!   ([`crate::live_source::Capture::rgb`]).
//! - **Input**: where the portal offers RemoteDesktop with a keyboard or
//!   pointer, the session is a remote-desktop one (the same picker also asks
//!   to allow control) and viewer input goes through its `Notify*` methods:
//!   absolute pointer motion in the stream's own coordinates (the picture's
//!   letterbox undone), evdev buttons, discrete wheel steps and keysyms.
//!   Held buttons and keys are let go when control is handed back or the
//!   share closes. Without RemoteDesktop (or when it fails) the share is
//!   ScreenCast only and input is dropped.
//!
//! The portal requests go through [`PortalBus`] (zbus behind the `wayland`
//! cargo feature; a mock in the tests). Without the feature, or without the
//! portal or GStreamer, the window-share plugin says why in
//! `live.sources.unavailable`.

use crate::platform::OwnedFd;
use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::live_source::{Capture, SourceInfo};
use crate::live_window::{rgb_to_palette, still, LastPicture, FPS, MAX_H, MAX_W};
use tmuxedo_protocol::live::LiveEvent;

/// The source the picker offers on Wayland.
pub const PORTAL_ID: &str = "window:portal";
/// Its name in the picker.
pub const PORTAL_NAME: &str = "Choose a window or screen";

/// ScreenCast `types`: a monitor, a window.
pub const SOURCE_MONITOR: u32 = 1;
pub const SOURCE_WINDOW: u32 = 2;
/// `cursor_mode`: drawn into the picture.
pub const CURSOR_EMBEDDED: u32 = 2;
/// `persist_mode`: until the person revokes it (version 4 and later).
pub const PERSIST_UNTIL_REVOKED: u32 = 2;
/// RemoteDesktop device `types`.
pub const DEVICE_KEYBOARD: u32 = 1;
pub const DEVICE_POINTER: u32 = 2;
/// Where the restore tokens are kept, in the runner's state directory.
pub const TOKEN_FILE: &str = "live-portal.json";
/// A probe of the portal is reused for this long.
const PROBE_TTL: Duration = Duration::from_secs(30);

/// No screen-cast portal on the session bus.
pub const NO_PORTAL: &str =
    "This Wayland desktop has no screen-cast portal (xdg-desktop-portal with a ScreenCast backend), so its own windows and screens cannot be shared.";
/// No GStreamer, or no PipeWire plugin for it.
pub const NO_GSTREAMER: &str =
    "Sharing on Wayland needs GStreamer with its PipeWire plugin (gst-launch-1.0 and pipewiresrc), which is not installed.";

// ── detection ────────────────────────────────────────────────────────────

/// Is this a Wayland session (`WAYLAND_DISPLAY` set, or
/// `XDG_SESSION_TYPE=wayland`)?
pub fn is_wayland(wayland_display: Option<&str>, session_type: Option<&str>) -> bool {
    wayland_display.is_some_and(|v| !v.trim().is_empty())
        || session_type.is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"))
}

// ── the portal, as a trait seam ──────────────────────────────────────────

/// What the ScreenCast interface offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Probe {
    pub version: u32,
    /// `AvailableSourceTypes` ([`SOURCE_MONITOR`] | [`SOURCE_WINDOW`] | …).
    pub source_types: u32,
    /// `AvailableCursorModes`.
    pub cursor_modes: u32,
    /// The RemoteDesktop interface's `version` (0: not offered).
    pub remote_version: u32,
    /// Its `AvailableDeviceTypes` ([`DEVICE_KEYBOARD`] | [`DEVICE_POINTER`] | …).
    pub device_types: u32,
}

impl Probe {
    /// Can a share take input (RemoteDesktop with a keyboard or pointer)?
    pub fn remote(&self) -> bool {
        self.remote_version > 0 && self.device_types & (DEVICE_KEYBOARD | DEVICE_POINTER) != 0
    }
}

/// One PipeWire stream the portal started.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PwStream {
    pub node: u32,
    pub size: Option<(i32, i32)>,
    pub source_type: Option<u32>,
}

/// A value in a portal `Response`, as far as this reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Val {
    U(u32),
    S(String),
    Streams(Vec<PwStream>),
    Other,
}

pub type Results = HashMap<String, Val>;

/// A portal method that answers through a `Request` object. `remote`:
/// the RemoteDesktop interface's method rather than ScreenCast's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    CreateSession {
        token: String,
        session_token: String,
        remote: bool,
    },
    SelectSources {
        session: String,
        token: String,
        types: u32,
        cursor_mode: Option<u32>,
        persist_mode: Option<u32>,
        restore_token: Option<String>,
    },
    /// RemoteDesktop only.
    SelectDevices {
        session: String,
        token: String,
        types: u32,
        persist_mode: Option<u32>,
        restore_token: Option<String>,
    },
    Start {
        session: String,
        token: String,
        remote: bool,
    },
}

impl Call {
    /// The `handle_token` (the last element of the Request's path).
    pub fn token(&self) -> &str {
        match self {
            Call::CreateSession { token, .. }
            | Call::SelectSources { token, .. }
            | Call::SelectDevices { token, .. }
            | Call::Start { token, .. } => token,
        }
    }
}

/// The D-Bus side: zbus in the runner, a mock in the tests.
pub trait PortalBus: Send {
    /// The ScreenCast interface's properties, or why it is not there.
    fn probe(&mut self) -> Result<Probe, String>;
    /// Make `call` and wait for its `Response`: (code, results).
    fn request(&mut self, call: &Call) -> Result<(u32, Results), String>;
    /// `OpenPipeWireRemote` for a started session.
    fn open_pipewire_remote(&mut self, session: &str) -> Result<OwnedFd, String>;
    /// One RemoteDesktop `Notify*` call on a started remote session whose
    /// stream is PipeWire node `node`.
    fn notify(&mut self, session: &str, node: u32, input: &PortalIn) -> Result<(), String>;
}

/// One input event as the RemoteDesktop portal takes it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PortalIn {
    /// The pointer to (x, y) in the stream's own coordinates
    /// (`NotifyPointerMotionAbsolute`).
    Motion(f64, f64),
    /// A Linux evdev button code, pressed or not (`NotifyPointerButton`).
    Button(i32, bool),
    /// Wheel steps on an axis (0 vertical, 1 horizontal; positive is down or
    /// right) (`NotifyPointerAxisDiscrete`).
    Axis(u32, i32),
    /// A keysym, pressed or not (`NotifyKeyboardKeysym`).
    Key(i32, bool),
}

/// Linux evdev button codes.
pub const BTN_LEFT: i32 = 0x110;
pub const BTN_RIGHT: i32 = 0x111;
pub const BTN_MIDDLE: i32 = 0x112;
pub const BTN_SIDE: i32 = 0x113;
pub const BTN_EXTRA: i32 = 0x114;

/// The DOM button (0 main, 1 middle, 2 secondary, 3 back, 4 forward) as an
/// evdev code.
pub fn evdev_button(b: Option<u8>) -> i32 {
    match b.unwrap_or(0) {
        1 => BTN_MIDDLE,
        2 => BTN_RIGHT,
        3 => BTN_SIDE,
        4 => BTN_EXTRA,
        _ => BTN_LEFT,
    }
}

/// A point normalised over the `pic` picture → the stream's own
/// coordinates. The picture letterboxes the stream (GStreamer's
/// `add-borders`), so the borders are taken off first; a point on a border
/// lands on the nearest edge. None for a stream without a size.
pub fn to_stream(x: f64, y: f64, pic: (u32, u32), stream: (i32, i32)) -> Option<(f64, f64)> {
    let (sw, sh) = (stream.0 as f64, stream.1 as f64);
    let (pw, ph) = (pic.0.max(1) as f64, pic.1.max(1) as f64);
    if sw < 1.0 || sh < 1.0 {
        return None;
    }
    let scale = (pw / sw).min(ph / sh);
    let (ox, oy) = ((pw - sw * scale) / 2.0, (ph - sh * scale) / 2.0);
    let sx = ((x * pw - ox) / scale).clamp(0.0, sw - 1.0);
    let sy = ((y * ph - oy) / scale).clamp(0.0, sh - 1.0);
    Some((sx, sy))
}

/// Viewer input (normalised over the `pic` picture) as RemoteDesktop
/// events for a stream of size `stream`. Pointer events need the stream's
/// size and are dropped without it; keys and text never do.
pub fn map_portal_input(events: &[LiveEvent], pic: (u32, u32), stream: Option<(i32, i32)>) -> Vec<PortalIn> {
    use crate::live_window::{char_keysym, keysym_for, scroll_clicks};
    use tmuxedo_protocol::live::PointerAction;
    let at = |x: f64, y: f64| {
        stream
            .and_then(|s| to_stream(x, y, pic, s))
            .map(|(x, y)| PortalIn::Motion(x, y))
    };
    let mut out = vec![];
    for e in events {
        match e {
            LiveEvent::Pointer { action, x, y, button } => {
                let Some(m) = at(*x, *y) else { continue };
                out.push(m);
                match action {
                    PointerAction::Down => out.push(PortalIn::Button(evdev_button(*button), true)),
                    PointerAction::Up => out.push(PortalIn::Button(evdev_button(*button), false)),
                    PointerAction::Move => {}
                }
            }
            LiveEvent::Scroll { x, y, dx, dy } => {
                let Some(m) = at(*x, *y) else { continue };
                out.push(m);
                for (axis, d) in [(0u32, *dy), (1, *dx)] {
                    let n = scroll_clicks(d) as i32;
                    if n > 0 {
                        out.push(PortalIn::Axis(axis, if d < 0.0 { -n } else { n }));
                    }
                }
            }
            LiveEvent::Key { down, key } => {
                if let Some(k) = keysym_for(key) {
                    out.push(PortalIn::Key(k as i32, *down));
                }
            }
            LiveEvent::Text(t) => {
                for c in t.chars() {
                    let k = char_keysym(c) as i32;
                    out.push(PortalIn::Key(k, true));
                    out.push(PortalIn::Key(k, false));
                }
            }
        }
    }
    out
}

/// The restore tokens kept between picks (and runner restarts). Each
/// interface has its own: a ScreenCast token does not restore a
/// RemoteDesktop session.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Tokens {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screencast: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_desktop: Option<String>,
}

impl Tokens {
    /// The tokens in `path`; none when it is missing or unreadable.
    pub fn load(path: &Path) -> Tokens {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Write them to `path` (0600).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        crate::config::write_private(path, &text)
    }
}

/// Opens a [`PortalBus`] (a session-bus connection).
pub type Connect = Arc<dyn Fn() -> Result<Box<dyn PortalBus>, String> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowError {
    /// The person closed the picker.
    Cancelled,
    Failed(String),
}

/// A started screen cast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    pub session: String,
    pub stream: PwStream,
    pub restore_token: Option<String>,
    /// A RemoteDesktop session.
    pub remote: bool,
    /// The devices the person allowed ([`DEVICE_KEYBOARD`] | [`DEVICE_POINTER`]);
    /// 0 for a ScreenCast session.
    pub devices: u32,
}

/// A `Response` code: 0 success, 1 cancelled by the person, else ended.
pub fn response(code: u32, results: Results) -> Result<Results, FlowError> {
    match code {
        0 => Ok(results),
        1 => Err(FlowError::Cancelled),
        n => Err(FlowError::Failed(format!("the portal ended the request ({n})"))),
    }
}

/// A fresh `handle_token` (a valid object-path element).
pub fn new_token(kind: &str) -> String {
    format!("tmuxedo_{kind}_{}", hex::encode(crate::util::random_bytes(6)))
}

/// CreateSession → SelectSources → Start on ScreenCast (view only).
/// `restore` is a token from an earlier pick (skips the picker where the
/// portal allows).
pub fn start_screencast(bus: &mut dyn PortalBus, probe: &Probe, restore: Option<&str>) -> Result<Started, FlowError> {
    start(bus, probe, restore, false)
}

/// RemoteDesktop CreateSession → ScreenCast SelectSources → RemoteDesktop
/// SelectDevices → Start: a picture plus keyboard and pointer. The restore
/// token goes with SelectDevices (version 2 and later), as a remote
/// session's sources are not persisted on their own.
pub fn start_remote_desktop(
    bus: &mut dyn PortalBus,
    probe: &Probe,
    restore: Option<&str>,
) -> Result<Started, FlowError> {
    if !probe.remote() {
        return Err(FlowError::Failed("the portal offers no remote desktop".into()));
    }
    start(bus, probe, restore, true)
}

fn start(bus: &mut dyn PortalBus, probe: &Probe, restore: Option<&str>, remote: bool) -> Result<Started, FlowError> {
    let fail = |e: String| FlowError::Failed(e);
    let types = probe.source_types & (SOURCE_MONITOR | SOURCE_WINDOW);
    if types == 0 {
        return Err(FlowError::Failed(
            "the portal offers neither windows nor screens".into(),
        ));
    }
    let call = Call::CreateSession {
        token: new_token("c"),
        session_token: new_token("s"),
        remote,
    };
    let (code, r) = bus.request(&call).map_err(fail)?;
    let session = match response(code, r)?.remove("session_handle") {
        Some(Val::S(s)) if !s.is_empty() => s,
        _ => return Err(FlowError::Failed("the portal did not name a session".into())),
    };
    let persist = !remote && probe.version >= 4;
    let call = Call::SelectSources {
        session: session.clone(),
        token: new_token("p"),
        types,
        cursor_mode: (probe.cursor_modes & CURSOR_EMBEDDED != 0).then_some(CURSOR_EMBEDDED),
        persist_mode: persist.then_some(PERSIST_UNTIL_REVOKED),
        restore_token: restore.filter(|_| persist).map(str::to_owned),
    };
    let (code, r) = bus.request(&call).map_err(fail)?;
    response(code, r)?;
    if remote {
        let persist = probe.remote_version >= 2;
        let call = Call::SelectDevices {
            session: session.clone(),
            token: new_token("d"),
            types: probe.device_types & (DEVICE_KEYBOARD | DEVICE_POINTER),
            persist_mode: persist.then_some(PERSIST_UNTIL_REVOKED),
            restore_token: restore.filter(|_| persist).map(str::to_owned),
        };
        let (code, r) = bus.request(&call).map_err(fail)?;
        response(code, r)?;
    }
    let call = Call::Start {
        session: session.clone(),
        token: new_token("t"),
        remote,
    };
    let (code, r) = bus.request(&call).map_err(fail)?;
    let mut r = response(code, r)?;
    let stream = match r.remove("streams") {
        Some(Val::Streams(s)) => s.into_iter().next(),
        _ => None,
    }
    .ok_or_else(|| FlowError::Failed("nothing was shared".into()))?;
    let restore_token = match r.remove("restore_token") {
        Some(Val::S(s)) if !s.is_empty() => Some(s),
        _ => None,
    };
    let devices = match r.remove("devices") {
        Some(Val::U(d)) if remote => d,
        _ => 0,
    };
    Ok(Started {
        session,
        stream,
        restore_token,
        remote,
        devices,
    })
}

// ── frames through GStreamer ─────────────────────────────────────────────

/// `gst-launch-1.0` arguments: PipeWire node `node` on fd 3, at most
/// `fps` pictures a second, letterboxed into `w`×`h` packed RGB on stdout.
pub fn gst_args(node: u32, w: u32, h: u32, fps: u32) -> Vec<String> {
    [
        "-q".to_owned(),
        "pipewiresrc".into(),
        "fd=3".into(),
        format!("path={node}"),
        "always-copy=true".into(),
        "keepalive-time=1000".into(),
        "!".into(),
        "videorate".into(),
        "drop-only=true".into(),
        format!("max-rate={}", fps.max(1)),
        "!".into(),
        "videoconvert".into(),
        "!".into(),
        "videoscale".into(),
        "add-borders=true".into(),
        "!".into(),
        format!("video/x-raw,format=RGB,width={w},height={h},pixel-aspect-ratio=1/1"),
        "!".into(),
        "fdsink".into(),
        "fd=1".into(),
        "sync=false".into(),
    ]
    .into()
}

/// GStreamer pads each RGB row to 4 bytes.
pub fn rgb_stride(w: u32) -> usize {
    (w as usize * 3).div_ceil(4) * 4
}

/// One padded frame → packed RGB.
pub fn unpad(frame: &[u8], w: u32, h: u32) -> Vec<u8> {
    let (row, stride) = (w as usize * 3, rgb_stride(w));
    if row == stride {
        return frame[..row * h as usize].to_vec();
    }
    frame
        .chunks(stride)
        .take(h as usize)
        .flat_map(|r| &r[..row.min(r.len())])
        .copied()
        .collect()
}

/// Is GStreamer here with `pipewiresrc`? (`gst-inspect-1.0` is asked when
/// present; without it, `gst-launch-1.0` alone is taken on trust.)
fn find_gstreamer() -> Option<PathBuf> {
    let path = std::env::var_os("PATH");
    let launch = crate::live_window::find_in_path("gst-launch-1.0", path.as_deref())?;
    if let Some(inspect) = crate::live_window::find_in_path("gst-inspect-1.0", path.as_deref()) {
        let ok = Command::new(inspect)
            .args(["--exists", "pipewiresrc"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return None;
        }
    }
    Some(launch)
}

/// Start `gst` reading node `node` from `fd` (passed as fd 3).
fn spawn_gst(gst: &Path, fd: &OwnedFd, node: u32, (w, h): (u32, u32)) -> std::io::Result<Child> {
    let mut cmd = Command::new(gst);
    cmd.args(gst_args(node, w, h, FPS))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::platform::pass_fd_as_3(&mut cmd, fd);
    // ETXTBSY: another thread's fork can briefly hold a just-written
    // `gst` open for writing until that child execs; it clears in ms.
    let mut tries = 0;
    loop {
        match cmd.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 20 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            r => return r,
        }
    }
}

// ── the source ───────────────────────────────────────────────────────────

/// The Wayland half of window share.
pub struct WaylandPortal {
    connect: Connect,
    gst: Option<PathBuf>,
    /// Picture size (fixed: the pick happens after open).
    size: (u32, u32),
    restore: Arc<Mutex<Tokens>>,
    /// Where `restore` is kept (None: for the runner's life only).
    token_file: Option<PathBuf>,
    probed: Mutex<Option<(Instant, Result<Probe, String>)>>,
}

impl WaylandPortal {
    /// The session bus and GStreamer from the environment; None when the
    /// runner was built without the `wayland` feature.
    pub fn from_env() -> Option<WaylandPortal> {
        #[cfg(all(target_os = "linux", feature = "wayland"))]
        {
            let connect: Connect = Arc::new(dbus::connect);
            Some(
                WaylandPortal::new(connect, find_gstreamer())
                    .with_token_file(crate::paths::state_dir().join(TOKEN_FILE)),
            )
        }
        #[cfg(not(all(target_os = "linux", feature = "wayland")))]
        {
            let _ = find_gstreamer;
            None
        }
    }

    pub fn new(connect: Connect, gst: Option<PathBuf>) -> WaylandPortal {
        WaylandPortal {
            connect,
            gst,
            size: (MAX_W, MAX_H),
            restore: Default::default(),
            token_file: None,
            probed: Default::default(),
        }
    }

    /// Keep the restore tokens in `path` (read now, written after each pick).
    pub fn with_token_file(mut self, path: PathBuf) -> WaylandPortal {
        self.restore = Arc::new(Mutex::new(Tokens::load(&path)));
        self.token_file = Some(path);
        self
    }

    /// A different picture size (tests).
    pub fn with_size(mut self, w: u32, h: u32) -> WaylandPortal {
        self.size = (w.max(2) & !1, h.max(2) & !1);
        self
    }

    /// Ready, or why not (a sentence for the picker).
    pub fn status(&self, now: Instant) -> Result<Probe, &'static str> {
        if self.gst.is_none() {
            return Err(NO_GSTREAMER);
        }
        let mut g = self.probed.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = g.as_ref().is_some_and(|(at, _)| now.duration_since(*at) < PROBE_TTL);
        if !fresh {
            let r = (self.connect)().and_then(|mut b| b.probe());
            *g = Some((now, r));
        }
        match g.as_ref().map(|(_, r)| r) {
            Some(Ok(p)) if p.source_types & (SOURCE_MONITOR | SOURCE_WINDOW) != 0 => Ok(*p),
            _ => Err(NO_PORTAL),
        }
    }

    /// The source to list.
    pub fn source(&self) -> SourceInfo {
        SourceInfo {
            id: PORTAL_ID.into(),
            kind: "window".into(),
            name: PORTAL_NAME.into(),
            width: self.size.0,
            height: self.size.1,
            app: None,
            pid: None,
            thumbnail: None,
        }
    }

    /// The tokens kept from the last picks.
    pub fn tokens(&self) -> Tokens {
        self.restore.lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// Start a capture: the picker (or the kept pick) on a thread, then
    /// frames; black until the first one.
    pub fn open(&self) -> Option<Box<dyn Capture>> {
        let gst = self.gst.clone()?;
        let shared = Arc::new(Shared::default());
        let keep = Keep {
            tokens: self.restore.clone(),
            file: self.token_file.clone(),
        };
        let (connect, size) = (self.connect.clone(), self.size);
        let s = shared.clone();
        std::thread::Builder::new()
            .name("live-wayland".into())
            .spawn(move || {
                let _ = run(connect, keep, gst, size, s.clone());
                // The session ends with its connection.
                s.driver.lock().unwrap_or_else(|p| p.into_inner()).take();
            })
            .ok()?;
        Some(Box::new(WaylandCapture {
            size,
            shared,
            last: LastPicture::default(),
        }))
    }
}

/// What the capture and its thread share.
#[derive(Default)]
struct Shared {
    latest: Mutex<Option<Arc<Vec<u8>>>>,
    child: Mutex<Option<Child>>,
    stop: AtomicBool,
    /// The portal connection once the session runs (it lives as long as
    /// the session does).
    driver: Mutex<Option<Driver>>,
}

/// The restore tokens and where they are written.
struct Keep {
    tokens: Arc<Mutex<Tokens>>,
    file: Option<PathBuf>,
}

impl Keep {
    fn get(&self) -> Tokens {
        self.tokens.lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// The new token from a pick (the old one is spent).
    fn put(&self, started: &Started) {
        let Some(t) = started.restore_token.clone() else { return };
        let Ok(mut g) = self.tokens.lock() else { return };
        if started.remote {
            g.remote_desktop = Some(t);
        } else {
            g.screencast = Some(t);
        }
        if let Some(f) = &self.file {
            let _ = g.save(f);
        }
    }
}

/// Input to a started session.
struct Driver {
    bus: Box<dyn PortalBus>,
    session: String,
    node: u32,
    stream: Option<(i32, i32)>,
    devices: u32,
    held_buttons: Vec<i32>,
    held_keys: Vec<i32>,
}

impl Driver {
    fn send(&mut self, events: &[PortalIn]) {
        let (pointer, keyboard) = (self.devices & DEVICE_POINTER != 0, self.devices & DEVICE_KEYBOARD != 0);
        for e in events {
            match *e {
                PortalIn::Motion(..) | PortalIn::Axis(..) if !pointer => continue,
                PortalIn::Button(b, down) => {
                    if !pointer {
                        continue;
                    }
                    hold(&mut self.held_buttons, b, down);
                }
                PortalIn::Key(k, down) => {
                    if !keyboard {
                        continue;
                    }
                    hold(&mut self.held_keys, k, down);
                }
                _ => {}
            }
            if self.bus.notify(&self.session, self.node, e).is_err() {
                // The session is gone; the frames stop on their own.
                return;
            }
        }
    }

    /// Let go of every held button and key.
    fn release(&mut self) {
        let ups: Vec<PortalIn> = self
            .held_buttons
            .iter()
            .map(|b| PortalIn::Button(*b, false))
            .chain(self.held_keys.iter().map(|k| PortalIn::Key(*k, false)))
            .collect();
        self.send(&ups);
    }
}

fn hold(held: &mut Vec<i32>, v: i32, down: bool) {
    held.retain(|h| *h != v);
    if down {
        held.push(v);
    }
}

/// The capture thread: the portal, then frames until stopped. The error
/// says why it ended (the picture stays as it was: black if never started).
fn run(connect: Connect, keep: Keep, gst: PathBuf, size: (u32, u32), s: Arc<Shared>) -> Result<(), FlowError> {
    let fail = FlowError::Failed;
    let mut bus = connect().map_err(fail)?;
    let probe = bus.probe().map_err(fail)?;
    let kept = keep.get();
    let started = if probe.remote() {
        match start_remote_desktop(bus.as_mut(), &probe, kept.remote_desktop.as_deref()) {
            // Listed but not working (a backend without it): view only.
            Err(FlowError::Failed(_)) => start_screencast(bus.as_mut(), &probe, kept.screencast.as_deref())?,
            r => r?,
        }
    } else {
        start_screencast(bus.as_mut(), &probe, kept.screencast.as_deref())?
    };
    keep.put(&started);
    let fd = bus.open_pipewire_remote(&started.session).map_err(fail)?;
    *s.driver.lock().unwrap_or_else(|p| p.into_inner()) = Some(Driver {
        bus,
        session: started.session.clone(),
        node: started.stream.node,
        stream: started.stream.size,
        devices: started.devices,
        held_buttons: vec![],
        held_keys: vec![],
    });
    let mut out = {
        let mut slot = s.child.lock().unwrap_or_else(|p| p.into_inner());
        if s.stop.load(Ordering::SeqCst) {
            return Err(FlowError::Cancelled);
        }
        let mut child = spawn_gst(&gst, &fd, started.stream.node, size)
            .map_err(|e| fail(format!("could not start {}: {e}", gst.display())))?;
        let out = child.stdout.take();
        *slot = Some(child);
        out.ok_or_else(|| fail("no frames".into()))?
    };
    drop(fd);
    let (w, h) = size;
    let mut frame = vec![0u8; rgb_stride(w) * h as usize];
    while !s.stop.load(Ordering::SeqCst) {
        if out.read_exact(&mut frame).is_err() {
            break;
        }
        let rgb = Arc::new(unpad(&frame, w, h));
        *s.latest.lock().unwrap_or_else(|p| p.into_inner()) = Some(rgb);
    }
    Err(fail("the screen cast stopped".into()))
}

struct WaylandCapture {
    size: (u32, u32),
    shared: Arc<Shared>,
    last: LastPicture,
}

impl WaylandCapture {
    fn picture(&self, frame: u64) -> Arc<Vec<u8>> {
        let (w, h) = self.size;
        self.last.get(frame, || {
            match self.shared.latest.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
                Some(p) => p.to_vec(),
                None => vec![0; (w * h * 3) as usize],
            }
        })
    }
}

impl Capture for WaylandCapture {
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
    /// Through RemoteDesktop; dropped for a view-only (ScreenCast) share
    /// or before the session runs.
    fn input(&mut self, events: &[LiveEvent]) {
        let mut d = self.shared.driver.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(d) = d.as_mut().filter(|d| d.devices != 0) {
            let evs = map_portal_input(events, self.size, d.stream);
            d.send(&evs);
        }
    }

    fn release(&mut self) {
        if let Some(d) = self.shared.driver.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            d.release();
        }
    }
}

impl Drop for WaylandCapture {
    fn drop(&mut self) {
        self.release();
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(mut c) = self.shared.child.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

// ── zbus ─────────────────────────────────────────────────────────────────

#[cfg(all(target_os = "linux", feature = "wayland"))]
mod dbus {
    use super::*;
    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

    const DEST: &str = "org.freedesktop.portal.Desktop";
    const PATH: &str = "/org/freedesktop/portal/desktop";
    const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
    const REMOTE: &str = "org.freedesktop.portal.RemoteDesktop";
    const REQUEST: &str = "org.freedesktop.portal.Request";

    struct Zbus {
        conn: Connection,
    }

    pub fn connect() -> Result<Box<dyn PortalBus>, String> {
        let conn = Connection::session().map_err(|e| e.to_string())?;
        Ok(Box::new(Zbus { conn }))
    }

    /// A connection to the bus at `address` (tests: a private bus).
    #[cfg(test)]
    pub fn connect_address(address: &str) -> Result<Box<dyn PortalBus>, String> {
        let conn = zbus::blocking::connection::Builder::address(address)
            .and_then(|b| b.build())
            .map_err(|e| e.to_string())?;
        Ok(Box::new(Zbus { conn }))
    }

    fn e(err: impl std::fmt::Display) -> String {
        err.to_string()
    }

    impl Zbus {
        fn screencast(&self) -> Result<Proxy<'static>, String> {
            Proxy::new(&self.conn, DEST, PATH, SCREENCAST).map_err(e)
        }
        fn remote(&self) -> Result<Proxy<'static>, String> {
            Proxy::new(&self.conn, DEST, PATH, REMOTE).map_err(e)
        }
        fn iface(&self, remote: bool) -> Result<Proxy<'static>, String> {
            if remote {
                self.remote()
            } else {
                self.screencast()
            }
        }
    }

    impl PortalBus for Zbus {
        fn probe(&mut self) -> Result<Probe, String> {
            let p = self.screencast()?;
            // RemoteDesktop is optional: absent, it reads as version 0.
            let rd = self.remote()?;
            let remote_version: u32 = rd.get_property("version").unwrap_or(0);
            Ok(Probe {
                version: p.get_property("version").map_err(e)?,
                source_types: p.get_property("AvailableSourceTypes").map_err(e)?,
                cursor_modes: p.get_property("AvailableCursorModes").unwrap_or(0),
                remote_version,
                device_types: if remote_version > 0 {
                    rd.get_property("AvailableDeviceTypes").unwrap_or(0)
                } else {
                    0
                },
            })
        }

        fn request(&mut self, call: &Call) -> Result<(u32, Results), String> {
            let sender = self.conn.unique_name().ok_or("not on the bus")?;
            let sender = sender.as_str().trim_start_matches(':').replace('.', "_");
            let path = format!("{PATH}/request/{sender}/{}", call.token());
            // Listen before calling, so the Response cannot be missed.
            let req = Proxy::new(&self.conn, DEST, path, REQUEST).map_err(e)?;
            let mut responses = req.receive_signal("Response").map_err(e)?;
            let sc = self.screencast()?;
            let mut opts: HashMap<&str, Value> = HashMap::new();
            opts.insert("handle_token", Value::from(call.token()));
            let _: OwnedObjectPath = match call {
                Call::CreateSession {
                    session_token, remote, ..
                } => {
                    opts.insert("session_handle_token", Value::from(session_token.as_str()));
                    self.iface(*remote)?.call("CreateSession", &(opts,))
                }
                Call::SelectDevices {
                    session,
                    types,
                    persist_mode,
                    restore_token,
                    ..
                } => {
                    opts.insert("types", Value::from(*types));
                    if let Some(p) = persist_mode {
                        opts.insert("persist_mode", Value::from(*p));
                    }
                    if let Some(t) = restore_token {
                        opts.insert("restore_token", Value::from(t.as_str()));
                    }
                    let s = ObjectPath::try_from(session.as_str()).map_err(e)?;
                    self.remote()?.call("SelectDevices", &(s, opts))
                }
                Call::SelectSources {
                    session,
                    types,
                    cursor_mode,
                    persist_mode,
                    restore_token,
                    ..
                } => {
                    opts.insert("types", Value::from(*types));
                    opts.insert("multiple", Value::from(false));
                    if let Some(c) = cursor_mode {
                        opts.insert("cursor_mode", Value::from(*c));
                    }
                    if let Some(p) = persist_mode {
                        opts.insert("persist_mode", Value::from(*p));
                    }
                    if let Some(t) = restore_token {
                        opts.insert("restore_token", Value::from(t.as_str()));
                    }
                    let s = ObjectPath::try_from(session.as_str()).map_err(e)?;
                    sc.call("SelectSources", &(s, opts))
                }
                Call::Start { session, remote, .. } => {
                    let s = ObjectPath::try_from(session.as_str()).map_err(e)?;
                    self.iface(*remote)?.call("Start", &(s, "", opts))
                }
            }
            .map_err(e)?;
            let msg = responses.next().ok_or("the portal went away")?;
            let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize().map_err(e)?;
            Ok((code, results.into_iter().map(|(k, v)| (k, val(&v))).collect()))
        }

        fn open_pipewire_remote(&mut self, session: &str) -> Result<OwnedFd, String> {
            let s = ObjectPath::try_from(session).map_err(e)?;
            let opts: HashMap<&str, Value> = HashMap::new();
            let fd: zbus::zvariant::OwnedFd = self.screencast()?.call("OpenPipeWireRemote", &(s, opts)).map_err(e)?;
            Ok(fd.into())
        }

        fn notify(&mut self, session: &str, node: u32, input: &PortalIn) -> Result<(), String> {
            let s = ObjectPath::try_from(session).map_err(e)?;
            let o: HashMap<&str, Value> = HashMap::new();
            let rd = self.remote()?;
            let state = |down: bool| u32::from(down);
            let r: zbus::Result<()> = match *input {
                PortalIn::Motion(x, y) => rd.call("NotifyPointerMotionAbsolute", &(s, o, node, x, y)),
                PortalIn::Button(b, down) => rd.call("NotifyPointerButton", &(s, o, b, state(down))),
                PortalIn::Axis(axis, steps) => rd.call("NotifyPointerAxisDiscrete", &(s, o, axis, steps)),
                PortalIn::Key(k, down) => rd.call("NotifyKeyboardKeysym", &(s, o, k, state(down))),
            };
            r.map_err(e)
        }
    }

    /// A results value as [`Val`].
    fn val(v: &Value) -> Val {
        match v {
            Value::Value(inner) => val(inner),
            Value::U32(n) => Val::U(*n),
            Value::Str(s) => Val::S(s.to_string()),
            Value::ObjectPath(p) => Val::S(p.to_string()),
            Value::Array(a) => Val::Streams(a.iter().filter_map(stream).collect()),
            _ => Val::Other,
        }
    }

    /// `(u a{sv})` → a stream.
    fn stream(v: &Value) -> Option<PwStream> {
        let Value::Structure(s) = v else { return None };
        let f = s.fields();
        let Some(Value::U32(node)) = f.first() else { return None };
        let mut out = PwStream {
            node: *node,
            ..Default::default()
        };
        if let Some(Value::Dict(d)) = f.get(1) {
            let props: HashMap<String, OwnedValue> = d.try_clone().ok()?.try_into().ok()?;
            if let Some(Value::Structure(sz)) = props.get("size").map(|v| unwrap(v)) {
                if let [Value::I32(w), Value::I32(h)] = sz.fields() {
                    out.size = Some((*w, *h));
                }
            }
            if let Some(Value::U32(t)) = props.get("source_type").map(|v| unwrap(v)) {
                out.source_type = Some(*t);
            }
        }
        Some(out)
    }

    fn unwrap<'a>(v: &'a Value<'a>) -> &'a Value<'a> {
        match v {
            Value::Value(inner) => unwrap(inner),
            v => v,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::fs::PermissionsExt;
    use std::collections::VecDeque;

    #[test]
    fn wayland_is_detected_from_either_variable() {
        assert!(is_wayland(Some("wayland-0"), None));
        assert!(is_wayland(None, Some("wayland")));
        assert!(is_wayland(None, Some(" Wayland ")));
        assert!(!is_wayland(None, Some("x11")));
        assert!(!is_wayland(Some(" "), Some("tty")));
        assert!(!is_wayland(None, None));
    }

    /// A scripted portal: answers in order, records the calls.
    #[derive(Default)]
    struct Mock {
        probe: Option<Probe>,
        answers: VecDeque<(u32, Results)>,
        calls: Arc<Mutex<Vec<Call>>>,
        remote: bool,
        notified: Arc<Mutex<Vec<PortalIn>>>,
    }

    impl PortalBus for Mock {
        fn probe(&mut self) -> Result<Probe, String> {
            self.probe
                .ok_or_else(|| "org.freedesktop.portal.Desktop was not provided".into())
        }
        fn request(&mut self, call: &Call) -> Result<(u32, Results), String> {
            self.calls.lock().unwrap().push(call.clone());
            self.answers.pop_front().ok_or_else(|| "no answer".into())
        }
        fn open_pipewire_remote(&mut self, _: &str) -> Result<OwnedFd, String> {
            if !self.remote {
                return Err("no remote".into());
            }
            Ok(std::fs::File::open("/dev/null").map_err(|e| e.to_string())?.into())
        }
        fn notify(&mut self, _: &str, node: u32, input: &PortalIn) -> Result<(), String> {
            assert_eq!(node, 42);
            self.notified.lock().unwrap().push(*input);
            Ok(())
        }
    }

    fn ok(pairs: &[(&str, Val)]) -> (u32, Results) {
        (0, pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect())
    }

    fn full() -> Probe {
        Probe {
            version: 5,
            source_types: SOURCE_MONITOR | SOURCE_WINDOW,
            cursor_modes: 1 | CURSOR_EMBEDDED,
            remote_version: 0,
            device_types: 0,
        }
    }

    /// A portal with RemoteDesktop (keyboard and pointer).
    fn remote() -> Probe {
        Probe {
            remote_version: 2,
            device_types: DEVICE_KEYBOARD | DEVICE_POINTER | 4,
            ..full()
        }
    }

    fn happy(calls: Arc<Mutex<Vec<Call>>>, remote: bool) -> Mock {
        Mock {
            probe: Some(full()),
            answers: VecDeque::from([
                ok(&[(
                    "session_handle",
                    Val::S("/org/freedesktop/portal/desktop/session/1_2/s".into()),
                )]),
                ok(&[]),
                ok(&[
                    (
                        "streams",
                        Val::Streams(vec![PwStream {
                            node: 42,
                            size: Some((1920, 1080)),
                            source_type: Some(SOURCE_WINDOW),
                        }]),
                    ),
                    ("restore_token", Val::S("tok-1".into())),
                ]),
            ]),
            calls,
            remote,
            notified: Default::default(),
        }
    }

    /// `happy`, as a RemoteDesktop session: one more answer (SelectDevices)
    /// and the devices in Start's.
    fn happy_remote(calls: Arc<Mutex<Vec<Call>>>, notified: Arc<Mutex<Vec<PortalIn>>>) -> Mock {
        let mut m = happy(calls, true);
        m.probe = Some(remote());
        m.answers.insert(2, ok(&[]));
        m.answers[3]
            .1
            .insert("devices".into(), Val::U(DEVICE_KEYBOARD | DEVICE_POINTER));
        m.answers[3].1.insert("restore_token".into(), Val::S("rd-1".into()));
        m.notified = notified;
        m
    }

    #[test]
    fn a_screen_cast_creates_selects_and_starts() {
        let calls = Arc::new(Mutex::new(vec![]));
        let mut bus = happy(calls.clone(), true);
        let st = start_screencast(&mut bus, &full(), Some("old")).unwrap();
        assert_eq!(st.session, "/org/freedesktop/portal/desktop/session/1_2/s");
        assert_eq!(st.stream.node, 42);
        assert_eq!(st.stream.size, Some((1920, 1080)));
        assert_eq!(st.restore_token.as_deref(), Some("tok-1"));
        let got = calls.lock().unwrap().clone();
        let calls = got;
        assert_eq!(calls.len(), 3);
        assert!(matches!(&calls[0], Call::CreateSession { .. }));
        match &calls[1] {
            Call::SelectSources {
                session,
                types,
                cursor_mode,
                persist_mode,
                restore_token,
                ..
            } => {
                assert_eq!(session, &st.session);
                assert_eq!(*types, SOURCE_MONITOR | SOURCE_WINDOW);
                assert_eq!(*cursor_mode, Some(CURSOR_EMBEDDED));
                assert_eq!(*persist_mode, Some(PERSIST_UNTIL_REVOKED));
                assert_eq!(restore_token.as_deref(), Some("old"));
            }
            c => panic!("{c:?}"),
        }
        assert!(matches!(&calls[2], Call::Start { session, .. } if session == &st.session));
        for c in calls.iter() {
            let t = c.token();
            assert!(t.starts_with("tmuxedo_") && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        }
    }

    #[test]
    fn old_portals_get_no_persistence_and_no_cursor_they_lack() {
        let calls = Arc::new(Mutex::new(vec![]));
        let mut bus = happy(calls.clone(), true);
        let old = Probe {
            version: 3,
            source_types: SOURCE_MONITOR,
            cursor_modes: 1,
            ..Default::default()
        };
        start_screencast(&mut bus, &old, Some("old")).unwrap();
        let got = calls.lock().unwrap().clone();
        match &got[1] {
            Call::SelectSources {
                types,
                cursor_mode,
                persist_mode,
                restore_token,
                ..
            } => {
                assert_eq!(*types, SOURCE_MONITOR);
                assert_eq!(*cursor_mode, None);
                assert_eq!(*persist_mode, None);
                assert_eq!(*restore_token, None);
            }
            c => panic!("{c:?}"),
        }
    }

    #[test]
    fn cancelling_the_picker_and_bad_answers_end_the_flow() {
        let at = |step: usize, answer: (u32, Results)| {
            let mut m = happy(Default::default(), true);
            m.answers[step] = answer;
            start_screencast(&mut m, &full(), None)
        };
        assert_eq!(at(1, (1, Results::new())), Err(FlowError::Cancelled));
        assert_eq!(at(2, (1, Results::new())), Err(FlowError::Cancelled));
        assert!(matches!(at(2, (2, Results::new())), Err(FlowError::Failed(m)) if m.contains("(2)")));
        assert!(matches!(at(0, ok(&[])), Err(FlowError::Failed(m)) if m.contains("session")));
        assert!(
            matches!(at(2, ok(&[("streams", Val::Streams(vec![]))])), Err(FlowError::Failed(m)) if m.contains("nothing"))
        );
        let none = Probe {
            source_types: 4,
            ..full()
        };
        let mut m = happy(Default::default(), true);
        assert!(matches!(
            start_screencast(&mut m, &none, None),
            Err(FlowError::Failed(_))
        ));
        let mut gone = happy(Default::default(), true);
        gone.answers.clear();
        assert_eq!(
            start_screencast(&mut gone, &full(), None),
            Err(FlowError::Failed("no answer".into()))
        );
    }

    fn connect_to(make: impl Fn() -> Mock + Send + Sync + 'static) -> Connect {
        Arc::new(move || Ok(Box::new(make()) as Box<dyn PortalBus>))
    }

    #[test]
    fn the_status_says_why_the_portal_cannot_be_used() {
        let gst = Some(PathBuf::from("/usr/bin/gst-launch-1.0"));
        let p = WaylandPortal::new(connect_to(|| happy(Default::default(), true)), None);
        assert_eq!(p.status(Instant::now()), Err(NO_GSTREAMER));
        let p = WaylandPortal::new(connect_to(Mock::default), gst.clone());
        assert_eq!(p.status(Instant::now()), Err(NO_PORTAL));
        let down: Connect = Arc::new(|| Err("no session bus".into()));
        assert_eq!(
            WaylandPortal::new(down, gst.clone()).status(Instant::now()),
            Err(NO_PORTAL)
        );
        let p = WaylandPortal::new(connect_to(|| happy(Default::default(), true)), gst);
        assert_eq!(p.status(Instant::now()), Ok(full()));
        let s = p.source();
        assert!(tmuxedo_protocol::live::valid_source_id(&s.id));
        assert_eq!((s.kind.as_str(), s.width, s.height), ("window", MAX_W, MAX_H));
        for r in [NO_PORTAL, NO_GSTREAMER] {
            assert!(r.ends_with('.') && !r.contains(". "), "one sentence: {r}");
        }
    }

    // Linux only: `WindowShare` takes a portal nowhere else.
    #[cfg(target_os = "linux")]
    #[test]
    fn window_share_offers_the_portal_on_wayland() {
        use crate::live_source::{LiveSource as _, Plugged};
        use crate::live_window::{Desk, WindowShare, NO_DISPLAY};
        let portal = |c: Connect| Some(WaylandPortal::new(c, Some("/x".into())));
        let wl = || Desk::from_session(None, None, Some("wayland"));
        let ws = WindowShare::new(wl(), None).with_portal(portal(connect_to(|| happy(Default::default(), true))));
        let ids: Vec<String> = ws.sources().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, [PORTAL_ID]);
        assert_eq!(ws.unavailable(), Vec::<String>::new());
        let p = Plugged::new(Box::new(ws), "builtin").unwrap();
        assert_eq!(p.sources().len(), 1, "the host lists it");
        let ws = WindowShare::new(wl(), None).with_portal(portal(connect_to(Mock::default)));
        assert_eq!(ws.sources(), vec![]);
        assert_eq!(ws.unavailable(), [NO_PORTAL]);
        let mut x11 = WindowShare::new(Desk::from_env(None, None), None)
            .with_portal(portal(connect_to(|| happy(Default::default(), true))));
        assert_eq!(x11.sources(), vec![], "no portal off Wayland");
        assert_eq!(x11.unavailable(), [NO_DISPLAY]);
        assert!(x11.open(PORTAL_ID).is_none());
    }

    #[test]
    fn probes_are_cached() {
        let n = Arc::new(Mutex::new(0));
        let n2 = n.clone();
        let c: Connect = Arc::new(move || {
            *n2.lock().unwrap() += 1;
            Ok(Box::new(happy(Default::default(), true)) as Box<dyn PortalBus>)
        });
        let p = WaylandPortal::new(c, Some("/x".into()));
        let t = Instant::now();
        p.status(t).unwrap();
        p.status(t + Duration::from_secs(1)).unwrap();
        assert_eq!(*n.lock().unwrap(), 1);
        p.status(t + PROBE_TTL + Duration::from_secs(1)).unwrap();
        assert_eq!(*n.lock().unwrap(), 2);
    }

    #[test]
    fn gst_reads_the_node_from_fd_3_as_packed_rgb() {
        let a = gst_args(42, 640, 360, 8).join(" ");
        assert!(a.starts_with("-q pipewiresrc fd=3 path=42 "), "{a}");
        assert!(a.contains("max-rate=8"));
        assert!(a.contains("video/x-raw,format=RGB,width=640,height=360"));
        assert!(a.ends_with("fdsink fd=1 sync=false"));
        assert_eq!(rgb_stride(640), 1920);
        assert_eq!(rgb_stride(6), 20);
        let padded: Vec<u8> = (0..40).map(|i| i as u8).collect();
        let rgb = unpad(&padded, 6, 2);
        assert_eq!(rgb.len(), 36);
        assert_eq!(&rgb[..18], &padded[..18]);
        assert_eq!(&rgb[18..], &padded[20..38]);
        assert_eq!(unpad(&padded[..24], 4, 2), padded[..24].to_vec());
    }

    /// A stand-in `gst-launch-1.0`: checks fd 3, records its arguments,
    /// writes one white 6×2 frame and waits.
    fn fake_gst(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join("gst-launch-1.0");
        let script = format!(
            "#!/bin/sh\ntest -e /dev/fd/3 || exit 3\necho \"$@\" > {}\nhead -c 40 /dev/zero | LC_ALL=C tr '\\000' '\\377'\nexec sleep 30\n",
            dir.join("args").display()
        );
        // `LC_ALL=C`: in a UTF-8 locale macOS's `tr` writes \377 as two bytes.
        // Written by a `cp` child, never through a write fd of ours: a test
        // forking on another thread inherits such an fd until it execs, and
        // running the script meanwhile fails with ETXTBSY ("Text file busy").
        // `open` drops that spawn error, so the test only saw no frame.
        let src = dir.join("gst-launch-1.0.src");
        std::fs::write(&src, script).unwrap();
        crate::platform::set_mode(&src, 0o755).unwrap();
        let cp = std::process::Command::new("cp").arg(&src).arg(&p).status().unwrap();
        assert!(cp.success(), "cp failed: {cp}");
        crate::platform::set_mode(&p, 0o755).unwrap();
        p
    }

    // 30 s, not 5: the fake gst-launch is a shell script, and under a loaded
    // CI runner (the whole workspace testing in parallel) starting it and
    // reading its first frame took longer than 5 s (PR #260's run, 2026-11-29).
    // A pass returns as soon as the frame is there, so the wait costs nothing.
    fn wait_for(mut f: impl FnMut() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(30);
        while Instant::now() < until {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn an_opened_share_feeds_frames_and_keeps_the_pick() {
        let dir = std::env::temp_dir().join(format!("tmuxedo-live-wayland-{}", std::process::id()));
        let gst = fake_gst(&dir);
        let calls = Arc::new(Mutex::new(vec![]));
        let c2 = calls.clone();
        let p = WaylandPortal::new(connect_to(move || happy(c2.clone(), true)), Some(gst)).with_size(6, 2);
        let cap = p.open().unwrap();
        assert_eq!(cap.size(), (6, 2));
        // A new frame number each time (the last picture is kept per frame).
        let mut n = 0;
        assert!(
            wait_for(|| {
                n += 1;
                cap.rgb(n).is_some_and(|v| v.len() == 36 && v.iter().all(|b| *b == 255))
            }),
            "a white frame arrives"
        );
        assert!(cap.encode(999).starts_with(b"\x89PNG"));
        assert_eq!(p.tokens().screencast.as_deref(), Some("tok-1"));
        assert_eq!(p.tokens().remote_desktop, None);
        let args = std::fs::read_to_string(dir.join("args")).unwrap();
        assert!(args.contains("fd=3 path=42"), "{args}");
        drop(cap);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_pick_stays_black() {
        let dir = std::env::temp_dir().join(format!("tmuxedo-live-wayland-c-{}", std::process::id()));
        let gst = fake_gst(&dir);
        let p = WaylandPortal::new(
            connect_to(|| {
                let mut m = happy(Default::default(), true);
                m.answers[1] = (1, Results::new());
                m
            }),
            Some(gst),
        )
        .with_size(6, 2);
        let cap = p.open().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(cap.rgb(1).unwrap(), vec![0; 36]);
        assert_eq!(p.tokens(), Tokens::default());
        assert!(!dir.join("args").exists(), "GStreamer never started");
        drop(cap);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_remote_desktop_selects_devices_and_keeps_its_token_there() {
        let calls = Arc::new(Mutex::new(vec![]));
        let mut bus = happy_remote(calls.clone(), Default::default());
        let st = start_remote_desktop(&mut bus, &remote(), Some("rd-0")).unwrap();
        assert!(st.remote);
        assert_eq!(st.devices, DEVICE_KEYBOARD | DEVICE_POINTER);
        assert_eq!(st.restore_token.as_deref(), Some("rd-1"));
        assert_eq!(st.stream.node, 42);
        let calls = calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 4);
        assert!(matches!(&calls[0], Call::CreateSession { remote: true, .. }));
        match &calls[1] {
            Call::SelectSources {
                session,
                persist_mode,
                restore_token,
                ..
            } => {
                assert_eq!(session, &st.session);
                assert_eq!(
                    (*persist_mode, restore_token.as_deref()),
                    (None, None),
                    "not on a remote session's sources"
                );
            }
            c => panic!("{c:?}"),
        }
        match &calls[2] {
            Call::SelectDevices {
                session,
                types,
                persist_mode,
                restore_token,
                ..
            } => {
                assert_eq!(session, &st.session);
                assert_eq!(*types, DEVICE_KEYBOARD | DEVICE_POINTER, "no touchscreen asked for");
                assert_eq!(*persist_mode, Some(PERSIST_UNTIL_REVOKED));
                assert_eq!(restore_token.as_deref(), Some("rd-0"));
            }
            c => panic!("{c:?}"),
        }
        assert!(matches!(&calls[3], Call::Start { remote: true, .. }));
        assert!(calls[2].token().starts_with("tmuxedo_d_"));
    }

    #[test]
    fn remote_desktop_version_1_does_not_persist_and_none_is_refused() {
        let calls = Arc::new(Mutex::new(vec![]));
        let mut bus = happy_remote(calls.clone(), Default::default());
        let v1 = Probe {
            remote_version: 1,
            ..remote()
        };
        start_remote_desktop(&mut bus, &v1, Some("rd-0")).unwrap();
        match &calls.lock().unwrap()[2] {
            Call::SelectDevices {
                persist_mode,
                restore_token,
                ..
            } => assert_eq!((*persist_mode, restore_token.clone()), (None, None)),
            c => panic!("{c:?}"),
        }
        assert!(!full().remote());
        let touch_only = Probe {
            device_types: 4,
            ..remote()
        };
        assert!(!touch_only.remote());
        let mut bus = happy(Default::default(), true);
        assert!(matches!(
            start_remote_desktop(&mut bus, &full(), None),
            Err(FlowError::Failed(_))
        ));
        // A ScreenCast session never reports devices.
        let mut bus = happy(Default::default(), true);
        bus.answers[2].1.insert("devices".into(), Val::U(3));
        assert_eq!(start_screencast(&mut bus, &full(), None).unwrap().devices, 0);
    }

    #[test]
    fn picture_points_land_in_the_stream_without_the_letterbox() {
        // 1920×1080 in a 1280×720 picture: same aspect, scale 2/3.
        assert_eq!(to_stream(0.5, 0.5, (1280, 720), (1920, 1080)), Some((960.0, 540.0)));
        assert_eq!(to_stream(0.0, 0.0, (1280, 720), (1920, 1080)), Some((0.0, 0.0)));
        assert_eq!(to_stream(1.0, 1.0, (1280, 720), (1920, 1080)), Some((1919.0, 1079.0)));
        // A tall 400×800 window in 1280×720: scale 0.9, 280 px bars each side.
        let (x, y) = to_stream(0.5, 0.25, (1280, 720), (400, 800)).unwrap();
        assert!((x - 200.0).abs() < 1e-9 && (y - 200.0).abs() < 1e-9, "{x},{y}");
        // On the left bar: the left edge.
        assert_eq!(to_stream(0.1, 0.5, (1280, 720), (400, 800)).map(|p| p.0), Some(0.0));
        assert_eq!(to_stream(0.5, 0.5, (1280, 720), (0, 800)), None);
    }

    #[test]
    fn viewer_input_becomes_portal_events() {
        use tmuxedo_protocol::live::PointerAction;
        let ptr = |action, x, y, button| LiveEvent::Pointer { action, x, y, button };
        let evs = [
            ptr(PointerAction::Down, 0.5, 0.5, None),
            ptr(PointerAction::Up, 0.5, 0.5, Some(2)),
            LiveEvent::Scroll {
                x: 0.0,
                y: 0.0,
                dx: 100.0,
                dy: -50.0,
            },
            LiveEvent::Key {
                down: true,
                key: "Enter".into(),
            },
            LiveEvent::Key {
                down: false,
                key: "Unidentified".into(),
            },
            LiveEvent::Text("aé".into()),
        ];
        let got = map_portal_input(&evs, (1280, 720), Some((1920, 1080)));
        assert_eq!(
            got,
            vec![
                PortalIn::Motion(960.0, 540.0),
                PortalIn::Button(BTN_LEFT, true),
                PortalIn::Motion(960.0, 540.0),
                PortalIn::Button(BTN_RIGHT, false),
                PortalIn::Motion(0.0, 0.0),
                PortalIn::Axis(0, -1),
                PortalIn::Axis(1, 2),
                PortalIn::Key(0xff0d, true),
                PortalIn::Key(0x61, true),
                PortalIn::Key(0x61, false),
                PortalIn::Key(0xe9, true),
                PortalIn::Key(0xe9, false),
            ]
        );
        assert_eq!(
            [None, Some(1), Some(3), Some(4)].map(evdev_button),
            [BTN_LEFT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA]
        );
        // No stream size: pointer events are dropped, keys still go.
        let got = map_portal_input(&evs, (1280, 720), None);
        assert!(got.iter().all(|e| matches!(e, PortalIn::Key(..))), "{got:?}");
        assert_eq!(got.len(), 5);
    }

    #[test]
    fn tokens_survive_in_a_private_file() {
        let dir = std::env::temp_dir().join(format!("tmuxedo-live-tokens-{}", std::process::id()));
        let f = dir.join("state").join(TOKEN_FILE);
        assert_eq!(Tokens::load(&f), Tokens::default(), "missing reads as none");
        let t = Tokens {
            screencast: None,
            remote_desktop: Some("rd-9".into()),
        };
        t.save(&f).unwrap();
        assert_eq!(Tokens::load(&f), t);
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), r#"{"remote_desktop":"rd-9"}"#);
        std::fs::write(&f, "not json").unwrap();
        assert_eq!(Tokens::load(&f), Tokens::default(), "garbage reads as none");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_remote_share_drives_input_lets_go_and_restores_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("tmuxedo-live-wayland-r-{}", std::process::id()));
        let gst = fake_gst(&dir);
        let file = dir.join(TOKEN_FILE);
        let (calls, notified) = (Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new(vec![])));
        let (c2, n2) = (calls.clone(), notified.clone());
        let p = WaylandPortal::new(
            connect_to(move || happy_remote(c2.clone(), n2.clone())),
            Some(gst.clone()),
        )
        .with_size(64, 36)
        .with_token_file(file.clone());
        let mut cap = p.open().unwrap();
        assert!(wait_for(|| p.tokens().remote_desktop.is_some()), "the pick is kept");
        use tmuxedo_protocol::live::PointerAction;
        // Until the session runs, input is dropped; then it goes through.
        let down = [
            LiveEvent::Pointer {
                action: PointerAction::Down,
                x: 0.5,
                y: 0.5,
                button: None,
            },
            LiveEvent::Key {
                down: true,
                key: "Shift".into(),
            },
        ];
        assert!(wait_for(|| {
            cap.input(&down);
            !notified.lock().unwrap().is_empty()
        }));
        let got = notified.lock().unwrap().clone();
        assert_eq!(
            &got[got.len() - 3..],
            [
                PortalIn::Motion(960.0, 540.0),
                PortalIn::Button(BTN_LEFT, true),
                PortalIn::Key(0xffe1, true)
            ]
        );
        notified.lock().unwrap().clear();
        cap.release();
        assert_eq!(
            notified.lock().unwrap().clone(),
            [PortalIn::Button(BTN_LEFT, false), PortalIn::Key(0xffe1, false)]
        );
        cap.release();
        assert_eq!(notified.lock().unwrap().len(), 2, "nothing held any more");
        drop(cap);
        assert_eq!(
            Tokens::load(&file),
            Tokens {
                screencast: None,
                remote_desktop: Some("rd-1".into())
            }
        );
        // A new runner reads the file and hands the token back.
        calls.lock().unwrap().clear();
        let c3 = calls.clone();
        let p2 = WaylandPortal::new(
            connect_to(move || happy_remote(c3.clone(), Default::default())),
            Some(gst),
        )
        .with_size(64, 36)
        .with_token_file(file.clone());
        assert_eq!(p2.tokens().remote_desktop.as_deref(), Some("rd-1"));
        let cap = p2.open().unwrap();
        assert!(wait_for(|| calls.lock().unwrap().len() >= 3));
        match &calls.lock().unwrap()[2] {
            Call::SelectDevices { restore_token, .. } => assert_eq!(restore_token.as_deref(), Some("rd-1")),
            c => panic!("{c:?}"),
        }
        drop(cap);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failing_remote_desktop_falls_back_to_a_view_only_cast() {
        let dir = std::env::temp_dir().join(format!("tmuxedo-live-wayland-f-{}", std::process::id()));
        let gst = fake_gst(&dir);
        let (calls, notified) = (Arc::new(Mutex::new(vec![])), Arc::new(Mutex::new(vec![])));
        let (c2, n2) = (calls.clone(), notified.clone());
        let p = WaylandPortal::new(
            connect_to(move || {
                let mut m = happy_remote(c2.clone(), n2.clone());
                // SelectDevices fails; then a plain ScreenCast succeeds.
                m.answers.truncate(2);
                m.answers.push_back((2, Results::new()));
                m.answers.extend(happy(Default::default(), true).answers);
                m
            }),
            Some(gst),
        )
        .with_size(6, 2);
        let mut cap = p.open().unwrap();
        assert!(wait_for(|| p.tokens().screencast.is_some()));
        assert_eq!(p.tokens().remote_desktop, None);
        let kinds: Vec<bool> = calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|c| match c {
                Call::CreateSession { remote, .. } => Some(*remote),
                _ => None,
            })
            .collect();
        assert_eq!(kinds, [true, false]);
        std::thread::sleep(Duration::from_millis(100));
        cap.input(&[LiveEvent::Text("x".into())]);
        cap.release();
        assert!(notified.lock().unwrap().is_empty(), "view only");
        drop(cap);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The zbus side against a fake portal: a private `dbus-daemon` (skipped
/// where it is not installed) and an in-process server for the
/// ScreenCast and RemoteDesktop methods this module calls.
#[cfg(all(test, target_os = "linux", feature = "wayland"))]
mod bus_tests {
    use super::*;
    use std::io::BufRead as _;
    use zbus::message::Header;
    use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

    type Log = Arc<Mutex<Vec<String>>>;

    /// Answer a request: the `Response` signal on the Request object the
    /// caller is listening on, then its path.
    async fn respond(
        c: &zbus::Connection,
        h: &Header<'_>,
        opts: &HashMap<String, OwnedValue>,
        results: HashMap<&str, Value<'_>>,
    ) -> OwnedObjectPath {
        let sender = h.sender().expect("sender").to_owned();
        let token: String = opts["handle_token"].try_clone().unwrap().try_into().unwrap();
        let who = sender.as_str().trim_start_matches(':').replace('.', "_");
        let path = format!("/org/freedesktop/portal/desktop/request/{who}/{token}");
        c.emit_signal(
            Some(sender.as_str()),
            path.as_str(),
            "org.freedesktop.portal.Request",
            "Response",
            &(0u32, results),
        )
        .await
        .unwrap();
        OwnedObjectPath::try_from(path).unwrap()
    }

    fn session_path() -> String {
        "/org/freedesktop/portal/desktop/session/t/s1".into()
    }

    fn opt_str(opts: &HashMap<String, OwnedValue>, k: &str) -> String {
        opts.get(k)
            .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
            .unwrap_or_default()
    }

    fn opt_u32(opts: &HashMap<String, OwnedValue>, k: &str) -> Option<u32> {
        opts.get(k).and_then(|v| u32::try_from(v).ok())
    }

    fn started(remote: bool) -> HashMap<&'static str, Value<'static>> {
        let mut props: HashMap<&str, Value> = HashMap::new();
        props.insert("size", Value::from((1920i32, 1080i32)));
        props.insert("source_type", Value::from(SOURCE_WINDOW));
        let mut r: HashMap<&str, Value> = HashMap::new();
        r.insert("streams", Value::from(vec![(42u32, props)]));
        r.insert("restore_token", Value::from(if remote { "rd-new" } else { "sc-new" }));
        if remote {
            r.insert("devices", Value::from(DEVICE_KEYBOARD | DEVICE_POINTER));
        }
        r
    }

    struct FakeScreenCast {
        log: Log,
    }

    #[zbus::interface(name = "org.freedesktop.portal.ScreenCast")]
    impl FakeScreenCast {
        async fn create_session(
            &self,
            #[zbus(header)] h: Header<'_>,
            #[zbus(connection)] c: &zbus::Connection,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            self.log.lock().unwrap().push("sc.CreateSession".into());
            let mut r = HashMap::new();
            r.insert("session_handle", Value::from(session_path()));
            respond(c, &h, &options, r).await
        }

        async fn select_sources(
            &self,
            #[zbus(header)] h: Header<'_>,
            #[zbus(connection)] c: &zbus::Connection,
            session: ObjectPath<'_>,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            self.log.lock().unwrap().push(format!(
                "sc.SelectSources {session} types={:?} persist={:?} restore={}",
                opt_u32(&options, "types"),
                opt_u32(&options, "persist_mode"),
                opt_str(&options, "restore_token"),
            ));
            respond(c, &h, &options, HashMap::new()).await
        }

        async fn start(
            &self,
            #[zbus(header)] h: Header<'_>,
            #[zbus(connection)] c: &zbus::Connection,
            _session: ObjectPath<'_>,
            _parent: &str,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            self.log.lock().unwrap().push("sc.Start".into());
            respond(c, &h, &options, started(false)).await
        }

        #[zbus(name = "OpenPipeWireRemote")]
        fn open_pipewire_remote(
            &self,
            session: ObjectPath<'_>,
            _options: HashMap<String, OwnedValue>,
        ) -> zbus::zvariant::OwnedFd {
            self.log
                .lock()
                .unwrap()
                .push(format!("sc.OpenPipeWireRemote {session}"));
            let f: std::os::fd::OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
            f.into()
        }

        #[zbus(property, name = "version")]
        fn version(&self) -> u32 {
            5
        }
        #[zbus(property)]
        fn available_source_types(&self) -> u32 {
            SOURCE_MONITOR | SOURCE_WINDOW
        }
        #[zbus(property)]
        fn available_cursor_modes(&self) -> u32 {
            1 | CURSOR_EMBEDDED
        }
    }

    struct FakeRemoteDesktop {
        log: Log,
    }

    #[zbus::interface(name = "org.freedesktop.portal.RemoteDesktop")]
    impl FakeRemoteDesktop {
        async fn create_session(
            &self,
            #[zbus(header)] h: Header<'_>,
            #[zbus(connection)] c: &zbus::Connection,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            self.log.lock().unwrap().push("rd.CreateSession".into());
            let mut r = HashMap::new();
            r.insert("session_handle", Value::from(session_path()));
            respond(c, &h, &options, r).await
        }

        async fn select_devices(
            &self,
            #[zbus(header)] h: Header<'_>,
            #[zbus(connection)] c: &zbus::Connection,
            _session: ObjectPath<'_>,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            self.log.lock().unwrap().push(format!(
                "rd.SelectDevices types={:?} persist={:?} restore={}",
                opt_u32(&options, "types"),
                opt_u32(&options, "persist_mode"),
                opt_str(&options, "restore_token"),
            ));
            respond(c, &h, &options, HashMap::new()).await
        }

        async fn start(
            &self,
            #[zbus(header)] h: Header<'_>,
            #[zbus(connection)] c: &zbus::Connection,
            _session: ObjectPath<'_>,
            _parent: &str,
            options: HashMap<String, OwnedValue>,
        ) -> OwnedObjectPath {
            self.log.lock().unwrap().push("rd.Start".into());
            respond(c, &h, &options, started(true)).await
        }

        fn notify_pointer_motion_absolute(
            &self,
            _s: ObjectPath<'_>,
            _o: HashMap<String, OwnedValue>,
            stream: u32,
            x: f64,
            y: f64,
        ) {
            self.log.lock().unwrap().push(format!("motion {stream} {x} {y}"));
        }
        fn notify_pointer_button(&self, _s: ObjectPath<'_>, _o: HashMap<String, OwnedValue>, button: i32, state: u32) {
            self.log.lock().unwrap().push(format!("button {button:#x} {state}"));
        }
        fn notify_pointer_axis_discrete(
            &self,
            _s: ObjectPath<'_>,
            _o: HashMap<String, OwnedValue>,
            axis: u32,
            steps: i32,
        ) {
            self.log.lock().unwrap().push(format!("axis {axis} {steps}"));
        }
        fn notify_keyboard_keysym(&self, _s: ObjectPath<'_>, _o: HashMap<String, OwnedValue>, keysym: i32, state: u32) {
            self.log.lock().unwrap().push(format!("key {keysym:#x} {state}"));
        }

        #[zbus(property, name = "version")]
        fn version(&self) -> u32 {
            2
        }
        #[zbus(property)]
        fn available_device_types(&self) -> u32 {
            DEVICE_KEYBOARD | DEVICE_POINTER
        }
    }

    /// A private bus; killed on drop.
    struct Bus {
        child: Child,
        address: String,
        dir: PathBuf,
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn private_bus(name: &str) -> Option<Bus> {
        let daemon = crate::live_window::find_in_path("dbus-daemon", std::env::var_os("PATH").as_deref())?;
        let dir = std::env::temp_dir().join(format!("tmuxedo-portal-bus-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        let conf = dir.join("bus.conf");
        std::fs::write(
            &conf,
            format!(
                "<busconfig><type>session</type><listen>unix:path={}</listen>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>",
                dir.join("bus").display()
            ),
        )
        .ok()?;
        let mut child = Command::new(daemon)
            .arg(format!("--config-file={}", conf.display()))
            .args(["--nofork", "--print-address"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take()?)
            .read_line(&mut line)
            .ok()?;
        Some(Bus {
            child,
            address: line.trim().to_owned(),
            dir,
        })
    }

    /// Serve the fake portal on `bus` (RemoteDesktop only when `remote`).
    fn serve(bus: &Bus, remote: bool, log: Log) -> zbus::blocking::Connection {
        let b = zbus::blocking::connection::Builder::address(bus.address.as_str())
            .unwrap()
            .name("org.freedesktop.portal.Desktop")
            .unwrap()
            .serve_at(PATH, FakeScreenCast { log: log.clone() })
            .unwrap();
        let b = if remote {
            b.serve_at(PATH, FakeRemoteDesktop { log }).unwrap()
        } else {
            b
        };
        b.build().unwrap()
    }

    const PATH: &str = "/org/freedesktop/portal/desktop";

    #[test]
    fn the_remote_desktop_flow_and_input_over_a_real_bus() {
        let Some(bus) = private_bus("rd") else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let log: Log = Default::default();
        let _server = serve(&bus, true, log.clone());
        let mut c = dbus::connect_address(&bus.address).unwrap();
        let probe = c.probe().unwrap();
        assert_eq!(
            probe,
            Probe {
                version: 5,
                source_types: SOURCE_MONITOR | SOURCE_WINDOW,
                cursor_modes: 1 | CURSOR_EMBEDDED,
                remote_version: 2,
                device_types: DEVICE_KEYBOARD | DEVICE_POINTER,
            }
        );
        let st = start_remote_desktop(c.as_mut(), &probe, Some("rd-old")).unwrap();
        assert_eq!(st.session, session_path());
        assert_eq!(
            st.stream,
            PwStream {
                node: 42,
                size: Some((1920, 1080)),
                source_type: Some(SOURCE_WINDOW)
            }
        );
        assert_eq!(st.restore_token.as_deref(), Some("rd-new"));
        assert_eq!((st.remote, st.devices), (true, DEVICE_KEYBOARD | DEVICE_POINTER));
        let fd = c.open_pipewire_remote(&st.session).unwrap();
        drop(fd);
        for e in [
            PortalIn::Motion(960.0, 540.5),
            PortalIn::Button(BTN_LEFT, true),
            PortalIn::Axis(0, -2),
            PortalIn::Key(0xffe1, false),
        ] {
            c.notify(&st.session, st.stream.node, &e).unwrap();
        }
        assert_eq!(
            log.lock().unwrap().clone(),
            [
                "rd.CreateSession".to_owned(),
                format!(
                    "sc.SelectSources {} types=Some(3) persist=None restore=",
                    session_path()
                ),
                "rd.SelectDevices types=Some(3) persist=Some(2) restore=rd-old".into(),
                "rd.Start".into(),
                format!("sc.OpenPipeWireRemote {}", session_path()),
                "motion 42 960 540.5".into(),
                "button 0x110 1".into(),
                "axis 0 -2".into(),
                "key 0xffe1 0".into(),
            ]
        );
    }

    #[test]
    fn a_portal_without_remote_desktop_probes_as_view_only() {
        let Some(bus) = private_bus("sc") else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let log: Log = Default::default();
        let _server = serve(&bus, false, log.clone());
        let mut c = dbus::connect_address(&bus.address).unwrap();
        let probe = c.probe().unwrap();
        assert_eq!((probe.remote_version, probe.device_types), (0, 0));
        assert!(!probe.remote());
        let st = start_screencast(c.as_mut(), &probe, Some("sc-old")).unwrap();
        assert_eq!((st.remote, st.devices), (false, 0));
        assert_eq!(st.restore_token.as_deref(), Some("sc-new"));
        assert_eq!(
            log.lock().unwrap()[1],
            format!(
                "sc.SelectSources {} types=Some(3) persist=Some(2) restore=sc-old",
                session_path()
            )
        );
    }
}
