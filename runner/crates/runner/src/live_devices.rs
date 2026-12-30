//! The devices live source, local slice (docs/design/live-view.md §5):
//! Android emulators and USB phones through `adb`, booted iOS Simulators
//! through `xcrun simctl`. Off unless `TMUXEDO_LIVE_DEVICES=1`.
//!
//! - **Android** (`emulator:<serial>`, `usb:<serial>`): `adb devices -l`
//!   lists them, `adb exec-out screencap -p` takes the pictures, and
//!   `adb shell input` taps, swipes, types and presses keys.
//! - **iOS Simulator** (`simulator:<udid>`): `simctl io screenshot` takes
//!   the pictures. simctl has no way to tap, so touches, keys and Home go
//!   straight to the simulator through Xcode's private frameworks
//!   ([`crate::live_sim_hid`], D-LV3), with no Simulator.app window. Where
//!   that is missing (no Xcode, or an Xcode that changed them) the simulator
//!   is watch-only here ([`LiveSource::view_only`]) and window share drives
//!   the Simulator's own window instead.
//! - **Device actions** (`live.action`, only with `live.devices`): Home,
//!   Back, Open URL, Appearance, Location, Reset permissions, Rotate,
//!   Screenshot (the newest full-size PNG, answered at once), Send
//!   notification, Install build (a path on this machine) and Shake (the
//!   simulator only) — whichever the device's tool can do; anything else is
//!   refused with a sentence. User text reaches the tools as arguments, and
//!   is quoted for the device's own shell where `adb shell` hands it one.
//!
//! Pictures come from a thread per open stream (a screenshot takes a few
//! hundred milliseconds), at [`FPS`] at most; the live manager reads the
//! newest. Input runs on that stream's own worker so a slow `adb` never
//! holds the runner up.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::live_sim_hid::{self as sim_hid, Finger, Hid};
use crate::live_source::{Capture, LiveSource, SourceInfo};
use crate::live_window::{find_in_path, fit, rgb_to_palette, scale_rgb, still, LastPicture};
use crate::plugin::manifest::Manifest;
use tmuxedo_protocol::live::{LiveEvent, PointerAction};

/// The plugin's id (`plugins/devices`).
pub const PLUGIN_ID: &str = "devices";
/// Pictures a second at most (each is a screenshot).
pub const FPS: u32 = 2;
/// The largest picture sent.
pub const MAX_W: u32 = 720;
pub const MAX_H: u32 = 1280;
/// A tool that has not answered by then is given up on.
const TOOL_TIMEOUT: Duration = Duration::from_secs(10);
/// The size assumed for a simulator before its first picture.
const SIM_SIZE: (u32, u32) = (1179, 2556);
/// A pointer that moved less than this (of the picture) between down and up is a tap.
const TAP_SLOP: f64 = 0.02;

pub const NO_TOOLS: &str =
    "Install the Android SDK platform tools (adb) or Xcode to watch emulators, phones and simulators here.";

/// What a device actions menu offers.
pub const ACTIONS: &[&str] = &[
    "home",
    "back",
    "rotate",
    "open_url",
    "appearance",
    "location",
    "reset_permissions",
    "screenshot",
    "notification",
    "install",
    "shake",
];

/// The largest screenshot PNG a `live.action` reply carries (base64 keeps it
/// under the gateway's 4 MiB reply limit); a bigger one is halved until it fits.
pub const SHOT_MAX: usize = 2_800_000;
/// An install may take this long (a big build over USB).
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq)]
pub enum Device {
    Android { serial: String, emulator: bool },
    Simulator { udid: String },
}

impl Device {
    pub fn source_id(&self) -> String {
        match self {
            Device::Android { serial, emulator: true } => format!("emulator:{serial}"),
            Device::Android {
                serial,
                emulator: false,
            } => format!("usb:{serial}"),
            Device::Simulator { udid } => format!("simulator:{udid}"),
        }
    }

    pub fn parse(id: &str) -> Option<Device> {
        let (kind, rest) = id.split_once(':')?;
        if rest.is_empty() || !tmuxedo_protocol::live::valid_source_id(id) {
            return None;
        }
        Some(match kind {
            "emulator" => Device::Android {
                serial: rest.into(),
                emulator: true,
            },
            "usb" => Device::Android {
                serial: rest.into(),
                emulator: false,
            },
            "simulator" => Device::Simulator { udid: rest.into() },
            _ => return None,
        })
    }
}

/// `adb devices -l` → (serial, model) of each device that is ready.
pub fn parse_adb_devices(out: &str) -> Vec<(String, String)> {
    out.lines()
        .skip_while(|l| !l.starts_with("List of devices"))
        .skip(1)
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let serial = parts.next()?;
            if parts.next()? != "device" {
                return None; // offline, unauthorized
            }
            let model = parts
                .find_map(|p| p.strip_prefix("model:"))
                .map(|m| m.replace('_', " "))
                .unwrap_or_else(|| serial.to_string());
            Some((serial.to_string(), model))
        })
        .collect()
}

/// `adb shell wm size` → the size in pixels (the override if one is set).
pub fn parse_wm_size(out: &str) -> Option<(u32, u32)> {
    let pick = |prefix: &str| {
        out.lines().find_map(|l| {
            let (w, h) = l.trim().strip_prefix(prefix)?.trim().split_once('x')?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        })
    };
    pick("Override size:").or_else(|| pick("Physical size:"))
}

/// `simctl list devices booted -j` → (udid, name) of each booted simulator.
pub fn parse_simctl(out: &str) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(out) else {
        return vec![];
    };
    let Some(runtimes) = v["devices"].as_object() else {
        return vec![];
    };
    let mut out = vec![];
    for devs in runtimes.values() {
        for d in devs.as_array().into_iter().flatten() {
            if d["state"] == "Booted" {
                if let (Some(u), Some(n)) = (d["udid"].as_str(), d["name"].as_str()) {
                    out.push((u.to_string(), n.to_string()));
                }
            }
        }
    }
    out
}

/// A PNG as packed RGB.
pub fn png_to_rgb(png_bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut d = png::Decoder::new(std::io::Cursor::new(png_bytes));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = d.read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).ok()?;
    let px = &buf[..info.buffer_size()];
    let rgb = match info.color_type {
        png::ColorType::Rgb => px.to_vec(),
        png::ColorType::Rgba => px.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect(),
        png::ColorType::Grayscale => px.iter().flat_map(|&g| [g, g, g]).collect(),
        png::ColorType::GrayscaleAlpha => px.chunks_exact(2).flat_map(|p| [p[0], p[0], p[0]]).collect(),
        png::ColorType::Indexed => return None,
    };
    Some((info.width, info.height, rgb))
}

/// The tools, found on `PATH`.
#[derive(Debug, Clone, Default)]
pub struct Tools {
    pub adb: Option<PathBuf>,
    pub xcrun: Option<PathBuf>,
}

impl Tools {
    pub fn from_env() -> Tools {
        let path = std::env::var_os("PATH");
        Tools {
            adb: find_in_path("adb", path.as_deref()),
            xcrun: find_in_path("xcrun", path.as_deref()).filter(|_| cfg!(target_os = "macos") || cfg!(test)),
        }
    }
}

/// Run `bin args`, its stdout if it succeeded in time.
fn run(bin: &Path, args: &[&str]) -> Option<Vec<u8>> {
    run_with(bin, args, None, TOOL_TIMEOUT)
}

/// Run `bin args` with `stdin` (or none), its stdout if it succeeded within `timeout`.
fn run_with(bin: &Path, args: &[&str], stdin: Option<&[u8]>, timeout: Duration) -> Option<Vec<u8>> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let data = data.to_vec();
        // Written apart so a tool that reads slowly never holds this up; dropping the pipe ends its input.
        std::thread::spawn(move || std::io::Write::write_all(&mut pipe, &data));
    }
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut v = vec![];
        std::io::Read::read_to_end(&mut out, &mut v).ok().map(|_| v)
    });
    let until = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => {
                let v = reader.join().ok().flatten()?;
                return s.success().then_some(v);
            }
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn run_text(bin: &Path, args: &[&str]) -> Option<String> {
    run(bin, args).map(|v| String::from_utf8_lossy(&v).into_owned())
}

/// The command lines of an Android `adb shell input` for `events` on a
/// `w`×`h` screen. `down` is where an unfinished pointer press started.
pub fn android_input(
    events: &[LiveEvent],
    (w, h): (u32, u32),
    down: &mut Option<(f64, f64, Instant)>,
) -> Vec<Vec<String>> {
    let px = |x: f64, y: f64| {
        (
            ((x * w as f64) as u32).min(w.saturating_sub(1)).to_string(),
            ((y * h as f64) as u32).min(h.saturating_sub(1)).to_string(),
        )
    };
    let mut out = vec![];
    for e in events {
        match e {
            LiveEvent::Pointer {
                action: PointerAction::Down,
                x,
                y,
                ..
            } => *down = Some((*x, *y, Instant::now())),
            LiveEvent::Pointer {
                action: PointerAction::Up,
                x,
                y,
                ..
            } => {
                let Some((x0, y0, at)) = down.take() else { continue };
                let (a, b) = px(x0, y0);
                if (x - x0).abs() < TAP_SLOP && (y - y0).abs() < TAP_SLOP {
                    out.push(vec!["input".into(), "tap".into(), a, b]);
                } else {
                    let (c, d) = px(*x, *y);
                    let ms = at.elapsed().as_millis().clamp(100, 2000).to_string();
                    out.push(vec!["input".into(), "swipe".into(), a, b, c, d, ms]);
                }
            }
            LiveEvent::Pointer { .. } => {}
            LiveEvent::Scroll { x, y, dx, dy } => {
                // A swipe the other way: content follows the finger.
                let (a, b) = px(*x, *y);
                let tx = (x - (dx / 1000.0).clamp(-0.4, 0.4)).clamp(0.0, 1.0);
                let ty = (y - (dy / 1000.0).clamp(-0.4, 0.4)).clamp(0.0, 1.0);
                let (c, d) = px(tx, ty);
                out.push(vec!["input".into(), "swipe".into(), a, b, c, d, "150".into()]);
            }
            LiveEvent::Key { down: true, key } => match android_keycode(key) {
                Some(k) => out.push(vec!["input".into(), "keyevent".into(), k.to_string()]),
                None if key.chars().count() == 1 => out.push(vec!["input".into(), "text".into(), adb_text(key)]),
                None => {}
            },
            LiveEvent::Key { .. } => {}
            LiveEvent::Text(t) => out.push(vec!["input".into(), "text".into(), adb_text(t)]),
        }
    }
    out
}

/// Android key codes for the named keys a viewer sends.
pub fn android_keycode(key: &str) -> Option<u32> {
    Some(match key {
        "Enter" => 66,
        "Backspace" => 67,
        "Tab" => 61,
        "Escape" => 111,
        "Delete" => 112,
        " " => 62,
        "ArrowUp" => 19,
        "ArrowDown" => 20,
        "ArrowLeft" => 21,
        "ArrowRight" => 22,
        "Home" => 122,
        "End" => 123,
        "PageUp" => 92,
        "PageDown" => 93,
        _ => return None,
    })
}

/// Text for `adb shell input text`: the device's shell reads it again, so
/// spaces become `%s` and everything else not plainly safe is escaped.
pub fn adb_text(t: &str) -> String {
    let mut out = String::new();
    for c in t.chars() {
        match c {
            ' ' => out.push_str("%s"),
            c if c.is_ascii_alphanumeric() || matches!(c, '.' | ',' | '-' | '_' | '/' | ':' | '@' | '+' | '=') => {
                out.push(c)
            }
            c if c.is_ascii() && !c.is_ascii_control() => {
                out.push('\\');
                out.push(c);
            }
            _ => {} // adb's input text cannot type it
        }
    }
    out
}

/// A device action as a run of the device's tool.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolCmd {
    pub args: Vec<String>,
    /// Fed to the tool's standard input (a notification's payload).
    pub stdin: Option<Vec<u8>>,
    /// Slow (an install): run apart, with a long timeout.
    pub slow: bool,
}

impl ToolCmd {
    fn of(args: Vec<String>) -> ToolCmd {
        ToolCmd {
            args,
            ..ToolCmd::default()
        }
    }
}

/// `s` quoted for the device's `sh` (`adb shell` joins its arguments into
/// one command line that the device's shell reads again).
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A notification's text: `value` is `{"title", "body", "app"?}` as JSON.
/// `app` (the bundle id) is needed only on a simulator.
#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    pub title: String,
    pub body: String,
    pub app: Option<String>,
}

/// Read and check a notification's value.
pub fn parse_notification(value: &str) -> Result<Notification, String> {
    let bad = || "a notification is {\"title\", \"body\", \"app\"} as JSON".to_string();
    let v: serde_json::Value = serde_json::from_str(value).map_err(|_| bad())?;
    let text = |k: &str, max: usize, what: &str| -> Result<String, String> {
        let t = v[k].as_str().map(str::trim).unwrap_or("");
        if t.is_empty() {
            return Err(format!("the notification needs a {what}"));
        }
        if t.chars().count() > max || t.chars().any(char::is_control) {
            return Err(format!("the {what} is at most {max} characters on one line"));
        }
        Ok(t.to_string())
    };
    let app = match v["app"].as_str().map(str::trim).filter(|a| !a.is_empty()) {
        None => None,
        Some(a) if valid_bundle_id(a) => Some(a.to_string()),
        Some(_) => return Err("the app is a bundle id such as com.example.app".into()),
    };
    Ok(Notification {
        title: text("title", 64, "title")?,
        body: text("body", 240, "message")?,
        app,
    })
}

/// `com.example.app`: letters, digits and hyphens in two or more dotted parts.
fn valid_bundle_id(a: &str) -> bool {
    a.len() <= 155
        && a.split('.').count() >= 2
        && a.split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

/// The APNs payload `simctl push` reads.
pub fn apns_payload(n: &Notification) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "aps": { "alert": { "title": n.title, "body": n.body }, "sound": "default" }
    }))
    .unwrap_or_default()
}

/// Check a build to install: a full path on this machine to an `.apk` file
/// (Android) or an `.app` folder or `.ipa` file (simulator).
pub fn install_path(value: &str, android: bool) -> Result<String, String> {
    let wants = if android {
        "the full path of an .apk file on this machine"
    } else {
        "the full path of a simulator .app folder or .ipa file on this machine"
    };
    let p = Path::new(value);
    if !p.is_absolute() || value.chars().any(char::is_control) {
        return Err(format!("Install build takes {wants}"));
    }
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let ok = match (android, ext.as_str()) {
        (true, "apk") | (false, "ipa") => p.is_file(),
        (false, "app") => p.is_dir(),
        _ => return Err(format!("Install build takes {wants}")),
    };
    if !ok {
        return Err(format!("nothing to install at {value}; it takes {wants}"));
    }
    Ok(value.to_string())
}

/// The tool command for a device action, or why there is none. Screenshot
/// is not one (the capture answers it from its newest picture).
pub fn action_command(dev: &Device, action: &str, value: Option<&str>) -> Result<ToolCmd, String> {
    let need = |what: &str| {
        value
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .ok_or(format!("{what} is needed"))
    };
    let v = |s: &[&str]| ToolCmd::of(s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
    match dev {
        Device::Android { emulator, .. } => match action {
            "home" => Ok(v(&["shell", "input", "keyevent", "3"])),
            "back" => Ok(v(&["shell", "input", "keyevent", "4"])),
            "rotate" => Ok(v(&["shell", "input", "keyevent", "280"])),
            "open_url" => {
                let url = need("a URL")?;
                if !(url.starts_with("http://") || url.starts_with("https://")) || url.contains(['\'', '"', ' ', '\\'])
                {
                    return Err("only an http(s) link without quotes or spaces can be opened".into());
                }
                Ok(v(&[
                    "shell",
                    "am",
                    "start",
                    "-a",
                    "android.intent.action.VIEW",
                    "-d",
                    &url,
                ]))
            }
            "appearance" => match need("light or dark")?.as_str() {
                "dark" => Ok(v(&["shell", "cmd", "uimode", "night", "yes"])),
                "light" => Ok(v(&["shell", "cmd", "uimode", "night", "no"])),
                _ => Err("appearance is light or dark".into()),
            },
            "location" if *emulator => {
                let (lat, lon) = lat_lon(&need("a latitude,longitude")?)?;
                Ok(v(&["emu", "geo", "fix", &lon.to_string(), &lat.to_string()]))
            }
            "location" => Err("a USB phone's location cannot be set from here".into()),
            "notification" => {
                let n = parse_notification(&need("a title and message")?)?;
                // `adb shell` hands the device's shell one line: the text is quoted for it.
                Ok(v(&[
                    "shell",
                    "cmd",
                    "notification",
                    "post",
                    "-S",
                    "bigtext",
                    "-t",
                    &sh_quote(&n.title),
                    "tmuxedo",
                    &sh_quote(&n.body),
                ]))
            }
            "install" => {
                let path = install_path(&need("the path of a build")?, true)?;
                Ok(ToolCmd {
                    slow: true,
                    ..v(&["install", "-r", &path])
                })
            }
            "shake" => Err("an Android device cannot be shaken from here".into()),
            _ => Err(format!("{action} is not something an Android device can do from here")),
        },
        Device::Simulator { udid } => match action {
            "open_url" => Ok(v(&["simctl", "openurl", udid, &need("a URL")?])),
            "appearance" => match need("light or dark")?.as_str() {
                a @ ("dark" | "light") => Ok(v(&["simctl", "ui", udid, "appearance", a])),
                _ => Err("appearance is light or dark".into()),
            },
            "location" => {
                let (lat, lon) = lat_lon(&need("a latitude,longitude")?)?;
                Ok(v(&["simctl", "location", udid, "set", &format!("{lat},{lon}")]))
            }
            "reset_permissions" => Ok(v(&["simctl", "privacy", udid, "reset", "all"])),
            "notification" => {
                let n = parse_notification(&need("a title and message")?)?;
                let app = n
                    .app
                    .clone()
                    .ok_or("a simulator notification needs the app's bundle id (com.example.app)")?;
                Ok(ToolCmd {
                    stdin: Some(apns_payload(&n)),
                    ..v(&["simctl", "push", udid, &app, "-"])
                })
            }
            "install" => {
                let path = install_path(&need("the path of a build")?, false)?;
                Ok(ToolCmd {
                    slow: true,
                    ..v(&["simctl", "install", udid, &path])
                })
            }
            // What Simulator's own Device > Shake does: UIKit in the simulator
            // listens for this notification.
            "shake" => Ok(v(&[
                "simctl",
                "spawn",
                udid,
                "notifyutil",
                "-p",
                "com.apple.UIKit.SimulatorShake",
            ])),
            _ => Err(format!("{action} is not something a simulator can do from here")),
        },
    }
}

fn lat_lon(s: &str) -> Result<(f64, f64), String> {
    let bad = || "location is latitude,longitude (e.g. 51.5,-0.12)".to_string();
    let (a, b) = s.split_once(',').ok_or_else(bad)?;
    let lat: f64 = a.trim().parse().map_err(|_| bad())?;
    let lon: f64 = b.trim().parse().map_err(|_| bad())?;
    ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon))
        .then_some((lat, lon))
        .ok_or_else(bad)
}

/// The devices plugin.
pub struct Devices {
    manifest: Manifest,
    tools: Tools,
}

impl Devices {
    pub fn new(tools: Tools) -> Devices {
        Devices {
            manifest: crate::live_source::builtin_manifest(PLUGIN_ID),
            tools,
        }
    }

    fn android_size(&self, serial: &str) -> Option<(u32, u32)> {
        parse_wm_size(&run_text(
            self.tools.adb.as_ref()?,
            &["-s", serial, "shell", "wm", "size"],
        )?)
    }
}

impl LiveSource for Devices {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn sources(&self) -> Vec<SourceInfo> {
        let mut out = vec![];
        if let Some(adb) = &self.tools.adb {
            for (serial, model) in run_text(adb, &["devices", "-l"])
                .map(|o| parse_adb_devices(&o))
                .unwrap_or_default()
            {
                let dev = Device::Android {
                    emulator: serial.starts_with("emulator-"),
                    serial: serial.clone(),
                };
                let id = dev.source_id();
                if !tmuxedo_protocol::live::valid_source_id(&id) {
                    continue;
                }
                let (w, h) = self.android_size(&serial).unwrap_or((1080, 2400));
                let (w, h) = fit(w, h, MAX_W, MAX_H);
                let kind = if matches!(dev, Device::Android { emulator: true, .. }) {
                    "emulator"
                } else {
                    "usb"
                };
                out.push(SourceInfo {
                    id,
                    kind: kind.into(),
                    name: model,
                    width: w,
                    height: h,
                    app: None,
                    pid: None,
                    thumbnail: None,
                });
            }
        }
        if let Some(xcrun) = &self.tools.xcrun {
            let list = run_text(xcrun, &["simctl", "list", "devices", "booted", "-j"]).unwrap_or_default();
            for (udid, name) in parse_simctl(&list) {
                let id = Device::Simulator { udid }.source_id();
                if !tmuxedo_protocol::live::valid_source_id(&id) {
                    continue;
                }
                let (w, h) = fit(SIM_SIZE.0, SIM_SIZE.1, MAX_W, MAX_H);
                out.push(SourceInfo {
                    id,
                    kind: "simulator".into(),
                    name,
                    width: w,
                    height: h,
                    app: None,
                    pid: None,
                    thumbnail: None,
                });
            }
        }
        out
    }

    fn open(&mut self, source: &str) -> Option<Box<dyn Capture>> {
        let dev = Device::parse(source)?;
        let (bin, size) = match &dev {
            Device::Android { serial, .. } => (
                self.tools.adb.clone()?,
                self.android_size(serial).unwrap_or((1080, 2400)),
            ),
            Device::Simulator { .. } => (self.tools.xcrun.clone()?, SIM_SIZE),
        };
        Some(Box::new(DeviceCapture::start(dev, bin, size)))
    }

    fn unavailable(&self) -> Vec<String> {
        if self.tools.adb.is_none() && self.tools.xcrun.is_none() {
            vec![NO_TOOLS.into()]
        } else {
            vec![]
        }
    }

    fn view_only(&self, source: &str) -> bool {
        matches!(Device::parse(source), Some(Device::Simulator { .. })) && !sim_hid::supported()
    }
}

/// The command line that takes one picture.
fn screenshot_args(dev: &Device) -> Vec<String> {
    match dev {
        Device::Android { serial, .. } => ["-s", serial, "exec-out", "screencap", "-p"].map(String::from).to_vec(),
        Device::Simulator { udid } => ["simctl", "io", udid, "screenshot", "--type=png", "-"]
            .map(String::from)
            .to_vec(),
    }
}

/// A screenshot to hand over: the tool's own PNG if it is at most
/// [`SHOT_MAX`], else the picture halved until it is.
pub fn shot(png: &[u8], w: u32, h: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    if png.len() <= SHOT_MAX {
        return Ok(png.to_vec());
    }
    let (mut sw, mut sh) = (w / 2, h / 2);
    while sw >= 16 && sh >= 16 {
        let p = crate::live_window::png_rgb(sw, sh, &scale_rgb(rgb, w, h, sw, sh))?;
        if p.len() <= SHOT_MAX {
            return Ok(p);
        }
        (sw, sh) = (sw / 2, sh / 2);
    }
    Err("the screenshot is too large to send".into())
}

/// The newest picture: width, height, packed RGB, and the tool's own PNG.
type Newest = Arc<Mutex<Option<(u32, u32, Arc<Vec<u8>>, Arc<Vec<u8>>)>>>;

/// One device being watched.
struct DeviceCapture {
    dev: Device,
    /// The device's tool (`adb`, `xcrun`).
    bin: PathBuf,
    /// The device's screen in pixels (input coordinates).
    screen: (u32, u32),
    size: (u32, u32),
    newest: Newest,
    stop: Arc<AtomicBool>,
    last: LastPicture,
    down: Option<(f64, f64, Instant)>,
    finger: Finger,
    work: mpsc::Sender<Job>,
}

/// Something for a stream's input worker.
enum Job {
    /// The device's tool (`adb`, `xcrun`) with these arguments and input.
    Tool(Vec<String>, Option<Vec<u8>>),
    /// Steps for a simulator's headless input.
    Hid(Vec<Hid>),
}

impl DeviceCapture {
    fn start(dev: Device, bin: PathBuf, screen: (u32, u32)) -> DeviceCapture {
        let newest: Newest = Default::default();
        let stop = Arc::new(AtomicBool::new(false));
        {
            let (dev, bin, newest, stop) = (dev.clone(), bin.clone(), newest.clone(), stop.clone());
            let _ = std::thread::Builder::new().name("live-device".into()).spawn(move || {
                let args = screenshot_args(&dev);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                while !stop.load(Ordering::Relaxed) {
                    let t = Instant::now();
                    if let Some(png) = run(&bin, &args) {
                        if let Some((w, h, rgb)) = png_to_rgb(&png) {
                            *newest.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some((w, h, Arc::new(rgb), Arc::new(png)));
                        }
                    }
                    let gap = Duration::from_millis(1000 / FPS as u64).saturating_sub(t.elapsed());
                    std::thread::sleep(gap.max(Duration::from_millis(50)));
                }
            });
        }
        let (work, rx) = mpsc::channel::<Job>();
        {
            let bin = bin.clone();
            let udid = match &dev {
                Device::Simulator { udid } => Some(udid.clone()),
                Device::Android { .. } => None,
            };
            let _ = std::thread::Builder::new()
                .name("live-device-input".into())
                .spawn(move || {
                    // Opened on the first input and kept: opening takes a moment.
                    let mut client: Option<sim_hid::Client> = None;
                    for job in rx {
                        match job {
                            Job::Tool(args, stdin) => {
                                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                                let _ = run_with(&bin, &args, stdin.as_deref(), TOOL_TIMEOUT);
                            }
                            Job::Hid(steps) => {
                                let Some(udid) = &udid else { continue };
                                if client.is_none() {
                                    match sim_hid::Client::open(udid) {
                                        Ok(c) => client = Some(c),
                                        Err(e) => {
                                            eprintln!("live: simulator input: {e}");
                                            continue;
                                        }
                                    }
                                }
                                if let Some(Err(e)) = client.as_mut().map(|c| c.send(&steps)) {
                                    eprintln!("live: simulator input: {e}");
                                    client = None; // reopened on the next input
                                }
                            }
                        }
                    }
                });
        }
        let size = fit(screen.0, screen.1, MAX_W, MAX_H);
        DeviceCapture {
            dev,
            bin,
            screen,
            size,
            newest,
            stop,
            last: LastPicture::default(),
            down: None,
            finger: Finger::default(),
            work,
        }
    }

    fn picture(&self, frame: u64) -> Arc<Vec<u8>> {
        self.last.get(frame, || {
            let (w, h) = self.size;
            match self.newest.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                Some((pw, ph, rgb, _)) if (*pw, *ph) == (w, h) => rgb.to_vec(),
                Some((pw, ph, rgb, _)) => scale_rgb(rgb, *pw, *ph, w, h),
                None => vec![0; (w * h * 3) as usize],
            }
        })
    }

    /// The tool's arguments for an Android `shell` command line.
    fn android_shell(&self, cmd: Vec<String>) -> Option<Vec<String>> {
        let Device::Android { serial, .. } = &self.dev else {
            return None;
        };
        let mut a = vec!["-s".to_string(), serial.clone(), "shell".into()];
        a.extend(cmd);
        Some(a)
    }
}

impl Capture for DeviceCapture {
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
        if let Device::Simulator { .. } = self.dev {
            let steps = sim_hid::sim_input(events, &mut self.finger);
            if !steps.is_empty() {
                let _ = self.work.send(Job::Hid(steps));
            }
            return;
        }
        for cmd in android_input(events, self.screen, &mut self.down) {
            if let Some(a) = self.android_shell(cmd) {
                let _ = self.work.send(Job::Tool(a, None));
            }
        }
    }
    fn release(&mut self) {
        self.down = None;
        let steps = sim_hid::release(&mut self.finger);
        if !steps.is_empty() {
            let _ = self.work.send(Job::Hid(steps));
        }
    }
    fn action(&mut self, action: &str, value: Option<&str>) -> Result<Option<Vec<u8>>, String> {
        if matches!(self.dev, Device::Simulator { .. }) && action == "home" && sim_hid::supported() {
            return self
                .work
                .send(Job::Hid(sim_hid::home()))
                .map(|_| None)
                .map_err(|_| "the device stopped".to_string());
        }
        if action == "screenshot" {
            let newest = self.newest.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let (w, h, rgb, png) = newest.ok_or("there is no picture yet; try again in a moment")?;
            return shot(&png, w, h, &rgb).map(Some);
        }
        let mut cmd = action_command(&self.dev, action, value)?;
        if let Device::Android { serial, .. } = &self.dev {
            cmd.args.splice(0..0, ["-s".to_string(), serial.clone()]);
        }
        if cmd.slow {
            // An install takes a while: apart from input, so taps still land meanwhile.
            let bin = self.bin.clone();
            let _ = std::thread::Builder::new()
                .name("live-device-install".into())
                .spawn(move || {
                    let args: Vec<&str> = cmd.args.iter().map(String::as_str).collect();
                    if run_with(&bin, &args, None, INSTALL_TIMEOUT).is_none() {
                        eprintln!("live: the install did not finish");
                    }
                });
            return Ok(None);
        }
        self.work
            .send(Job::Tool(cmd.args, cmd.stdin))
            .map(|_| None)
            .map_err(|_| "the device stopped".to_string())
    }
}

impl Drop for DeviceCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adb_and_simctl_lists_parse() {
        let adb = "* daemon started successfully\nList of devices attached\n\
                   emulator-5554          device product:sdk_gphone64 model:sdk_gphone64_x86_64 device:emu64x transport_id:1\n\
                   R58M12ABCDE            unauthorized usb:1-1 transport_id:2\n\
                   192.0.2.7:5555         device product:p model:Pixel_7 device:panther transport_id:3\n";
        assert_eq!(
            parse_adb_devices(adb),
            [
                ("emulator-5554".into(), "sdk gphone64 x86 64".into()),
                ("192.0.2.7:5555".into(), "Pixel 7".into())
            ]
        );
        assert_eq!(parse_wm_size("Physical size: 1080x2400\n"), Some((1080, 2400)));
        assert_eq!(
            parse_wm_size("Physical size: 1080x2400\nOverride size: 720x1600\n"),
            Some((720, 1600))
        );
        assert_eq!(parse_wm_size("junk"), None);
        let sims = r#"{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-18-0":[
            {"udid":"A1B2C3D4-0000-1111-2222-333344445555","name":"iPhone 16","state":"Booted"},
            {"udid":"FFFF","name":"iPad","state":"Shutdown"}]}}"#;
        assert_eq!(
            parse_simctl(sims),
            [("A1B2C3D4-0000-1111-2222-333344445555".into(), "iPhone 16".into())]
        );
        assert!(parse_simctl("not json").is_empty());
    }

    #[test]
    fn source_ids_round_trip() {
        for d in [
            Device::Android {
                serial: "emulator-5554".into(),
                emulator: true,
            },
            Device::Android {
                serial: "192.0.2.7:5555".into(),
                emulator: false,
            },
            Device::Simulator { udid: "A1B2-C3".into() },
        ] {
            assert_eq!(Device::parse(&d.source_id()), Some(d.clone()));
        }
        assert_eq!(Device::parse("window:1"), None);
        assert_eq!(Device::parse("usb:"), None);
        assert_eq!(Device::parse("usb:a b"), None);
    }

    #[test]
    fn taps_swipes_keys_and_text() {
        let mut down = None;
        let p = |action, x, y| LiveEvent::Pointer {
            action,
            x,
            y,
            button: Some(0),
        };
        let tap = android_input(
            &[p(PointerAction::Down, 0.5, 0.5), p(PointerAction::Up, 0.505, 0.5)],
            (1000, 2000),
            &mut down,
        );
        assert_eq!(tap, [["input", "tap", "500", "1000"].map(String::from).to_vec()]);
        let swipe = android_input(
            &[
                p(PointerAction::Down, 0.5, 0.8),
                p(PointerAction::Move, 0.5, 0.5),
                p(PointerAction::Up, 0.5, 0.2),
            ],
            (1000, 2000),
            &mut down,
        );
        assert_eq!(
            swipe[0][..6],
            ["input", "swipe", "500", "1600", "500", "400"].map(String::from)
        );
        // An up without a down does nothing; the edge stays on screen.
        assert!(android_input(&[p(PointerAction::Up, 1.0, 1.0)], (1000, 2000), &mut down).is_empty());
        let keys = android_input(
            &[
                LiveEvent::Key {
                    down: true,
                    key: "Enter".into(),
                },
                LiveEvent::Key {
                    down: false,
                    key: "Enter".into(),
                },
                LiveEvent::Key {
                    down: true,
                    key: "a".into(),
                },
                LiveEvent::Key {
                    down: true,
                    key: "F5".into(),
                },
                LiveEvent::Text("it's 5 o'clock".into()),
            ],
            (1000, 2000),
            &mut down,
        );
        assert_eq!(keys[0], ["input", "keyevent", "66"].map(String::from));
        assert_eq!(keys[1], ["input", "text", "a"].map(String::from));
        assert_eq!(keys[2], ["input", "text", r"it\'s%s5%so\'clock"].map(String::from));
        assert_eq!(keys.len(), 3);
        assert_eq!(adb_text("a;rm -rf $HOME`x`é"), r"a\;rm%s-rf%s\$HOME\`x\`");
    }

    #[test]
    fn actions_are_what_each_device_can_do() {
        let emu = Device::Android {
            serial: "emulator-5554".into(),
            emulator: true,
        };
        let phone = Device::Android {
            serial: "R58".into(),
            emulator: false,
        };
        let sim = Device::Simulator { udid: "U1".into() };
        assert_eq!(
            action_command(&emu, "home", None).unwrap().args,
            ["shell", "input", "keyevent", "3"]
        );
        assert_eq!(
            action_command(&emu, "open_url", Some("https://example.com/a?b=1"))
                .unwrap()
                .args,
            [
                "shell",
                "am",
                "start",
                "-a",
                "android.intent.action.VIEW",
                "-d",
                "https://example.com/a?b=1"
            ]
        );
        assert!(action_command(&emu, "open_url", Some("https://x.test/'; reboot")).is_err());
        assert!(action_command(&emu, "open_url", Some("file:///etc/passwd")).is_err());
        assert_eq!(
            action_command(&emu, "location", Some("51.5,-0.12")).unwrap().args,
            ["emu", "geo", "fix", "-0.12", "51.5"]
        );
        assert!(action_command(&phone, "location", Some("51.5,-0.12")).is_err());
        assert!(action_command(&emu, "location", Some("95,0")).is_err());
        assert_eq!(
            action_command(&sim, "appearance", Some("dark")).unwrap().args,
            ["simctl", "ui", "U1", "appearance", "dark"]
        );
        assert_eq!(
            action_command(&sim, "location", Some("1,2")).unwrap().args,
            ["simctl", "location", "U1", "set", "1,2"]
        );
        assert_eq!(
            action_command(&sim, "reset_permissions", None).unwrap().args,
            ["simctl", "privacy", "U1", "reset", "all"]
        );
        assert!(action_command(&sim, "home", None).unwrap_err().contains("simulator"));
        assert!(action_command(&sim, "open_url", None).unwrap_err().contains("URL"));
        let d = tempfile::tempdir().unwrap();
        let apk = d.path().join("app.apk");
        std::fs::write(&apk, b"x").unwrap();
        let app = d.path().join("My App.app");
        std::fs::create_dir(&app).unwrap();
        let note = r#"{"title":"Hi","body":"It's done","app":"com.example.app"}"#;
        let sample = |a: &str, android: bool| match a {
            "notification" => note.to_string(),
            "install" if android => apk.display().to_string(),
            "install" => app.display().to_string(),
            "location" => "1,2".into(),
            _ => "dark".into(),
        };
        for a in ACTIONS {
            assert!(
                *a == "screenshot"
                    || action_command(&emu, a, Some(&sample(a, true))).is_ok()
                    || action_command(&sim, a, Some(&sample(a, false))).is_ok(),
                "{a}"
            );
        }
    }

    #[test]
    fn notifications_are_quoted_for_the_device_and_fed_to_simctl() {
        let emu = Device::Android {
            serial: "emulator-5554".into(),
            emulator: true,
        };
        let sim = Device::Simulator { udid: "U1".into() };
        let v = r#"{"title":"It's ready","body":"a; rm -rf $HOME `x`","app":"com.example.app"}"#;
        let c = action_command(&emu, "notification", Some(v)).unwrap();
        assert_eq!(
            c.args,
            [
                "shell",
                "cmd",
                "notification",
                "post",
                "-S",
                "bigtext",
                "-t",
                r"'It'\''s ready'",
                "tmuxedo",
                "'a; rm -rf $HOME `x`'"
            ]
        );
        assert_eq!((c.stdin, c.slow), (None, false));
        let c = action_command(&sim, "notification", Some(v)).unwrap();
        assert_eq!(c.args, ["simctl", "push", "U1", "com.example.app", "-"]);
        let payload: serde_json::Value = serde_json::from_slice(&c.stdin.unwrap()).unwrap();
        assert_eq!(payload["aps"]["alert"]["title"], "It's ready");
        assert_eq!(payload["aps"]["alert"]["body"], "a; rm -rf $HOME `x`");
        // The simulator needs the app; Android does not.
        let no_app = r#"{"title":"Hi","body":"there"}"#;
        assert!(action_command(&sim, "notification", Some(no_app))
            .unwrap_err()
            .contains("bundle id"));
        assert!(action_command(&emu, "notification", Some(no_app)).is_ok());
        for bad in [
            "not json",
            r#"{"title":"","body":"x"}"#,
            r#"{"title":"x","body":"two\nlines"}"#,
            r#"{"title":"x","body":"y","app":"-rf"}"#,
            r#"{"title":"x","body":"y","app":"com..x"}"#,
        ] {
            assert!(action_command(&sim, "notification", Some(bad)).is_err(), "{bad}");
        }
        assert!(action_command(&emu, "notification", None).is_err());
        assert_eq!(sh_quote("a'b"), r"'a'\''b'");
    }

    #[test]
    fn installs_take_an_existing_build_of_the_right_kind() {
        let emu = Device::Android {
            serial: "emulator-5554".into(),
            emulator: true,
        };
        let sim = Device::Simulator { udid: "U1".into() };
        let d = tempfile::tempdir().unwrap();
        let apk = d.path().join("b.APK");
        std::fs::write(&apk, b"x").unwrap();
        let app = d.path().join("b.app");
        std::fs::create_dir(&app).unwrap();
        let ipa = d.path().join("b.ipa");
        std::fs::write(&ipa, b"x").unwrap();
        let s = |p: &Path| p.display().to_string();
        let c = action_command(&emu, "install", Some(&s(&apk))).unwrap();
        assert_eq!(c.args, ["install".to_string(), "-r".into(), s(&apk)]);
        assert!(c.slow);
        assert_eq!(
            action_command(&sim, "install", Some(&s(&app))).unwrap().args,
            ["simctl".to_string(), "install".into(), "U1".into(), s(&app)]
        );
        assert!(action_command(&sim, "install", Some(&s(&ipa))).is_ok());
        // Wrong kind, missing, relative, a file named .app, an option.
        assert!(action_command(&emu, "install", Some(&s(&app)))
            .unwrap_err()
            .contains(".apk"));
        assert!(action_command(&sim, "install", Some(&s(&apk)))
            .unwrap_err()
            .contains(".app"));
        assert!(action_command(&emu, "install", Some(&s(&d.path().join("gone.apk"))))
            .unwrap_err()
            .contains("nothing to install"));
        assert!(action_command(&emu, "install", Some("b.apk")).is_err());
        assert!(action_command(&emu, "install", Some("-r")).is_err());
        let fake_app = d.path().join("f.app");
        std::fs::write(&fake_app, b"x").unwrap();
        assert!(action_command(&sim, "install", Some(&s(&fake_app))).is_err());
        assert!(action_command(&emu, "install", None).is_err());
    }

    #[test]
    fn a_tool_gets_its_input() {
        let out = run_with(Path::new("/bin/cat"), &[], Some(b"payload"), TOOL_TIMEOUT).unwrap();
        assert_eq!(out, b"payload");
    }

    #[test]
    fn shake_is_the_simulators_own_and_android_says_no() {
        let emu = Device::Android {
            serial: "emulator-5554".into(),
            emulator: true,
        };
        let sim = Device::Simulator { udid: "U1".into() };
        assert_eq!(
            action_command(&sim, "shake", None).unwrap().args,
            [
                "simctl",
                "spawn",
                "U1",
                "notifyutil",
                "-p",
                "com.apple.UIKit.SimulatorShake"
            ]
        );
        assert!(action_command(&emu, "shake", None).unwrap_err().contains("shaken"));
    }

    #[test]
    fn a_big_screenshot_is_halved_until_it_fits() {
        let small = png(2, 1, &[1, 2, 3, 4, 5, 6]);
        assert_eq!(shot(&small, 2, 1, &[1, 2, 3, 4, 5, 6]).unwrap(), small);
        // Noise does not compress: 1200x1200 is ~4.3 MB as a PNG.
        let (w, h) = (1200u32, 1200u32);
        let mut x = 7u32;
        let rgb: Vec<u8> = (0..w * h * 3)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        let big = png(w, h, &rgb);
        assert!(big.len() > SHOT_MAX);
        let out = shot(&big, w, h, &rgb).unwrap();
        assert!(out.len() <= SHOT_MAX);
        let (sw, sh, _) = png_to_rgb(&out).unwrap();
        assert_eq!((sw, sh), (600, 600));
    }

    fn png(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
        crate::live_window::png_rgb(w, h, rgb).unwrap()
    }

    #[test]
    fn screenshots_decode() {
        let (w, h, rgb) = png_to_rgb(&png(2, 1, &[255, 0, 0, 0, 0, 255])).unwrap();
        assert_eq!((w, h, rgb), (2, 1, vec![255, 0, 0, 0, 0, 255]));
        assert!(png_to_rgb(b"not a png").is_none());
    }

    /// A fake `adb` that lists one emulator, answers a screen size and a
    /// screenshot, and logs every other call.
    fn fake_adb(dir: &Path) -> PathBuf {
        let shot = dir.join("shot.png");
        std::fs::write(&shot, png(4, 2, &[0, 255, 0].repeat(8))).unwrap();
        let log = dir.join("calls.log");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in\n\
             'devices -l') printf 'List of devices attached\\nemulator-5554 device model:Pixel_8\\n' ;;\n\
             *'wm size') echo 'Physical size: 400x800' ;;\n\
             *screencap*) cat '{}' ;;\n\
             *) echo \"$*\" >> '{}' ;;\nesac\n",
            shot.display(),
            log.display()
        );
        let bin = dir.join("adb");
        std::fs::write(&bin, script).unwrap();
        crate::platform::set_mode(&bin, 0o755).unwrap();
        bin
    }

    fn wait(what: &str, f: impl Fn() -> bool) {
        for _ in 0..300 {
            if f() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn an_emulator_is_listed_watched_driven_and_sent_home() {
        let d = tempfile::tempdir().unwrap();
        let adb = fake_adb(d.path());
        let mut devs = Devices::new(Tools {
            adb: Some(adb),
            xcrun: None,
        });
        assert!(devs.unavailable().is_empty());
        let list = devs.sources();
        assert_eq!(list.len(), 1);
        assert_eq!(
            (list[0].id.as_str(), list[0].kind.as_str(), list[0].name.as_str()),
            ("emulator:emulator-5554", "emulator", "Pixel 8")
        );
        assert_eq!((list[0].width, list[0].height), fit(400, 800, MAX_W, MAX_H));
        assert!(!devs.view_only(&list[0].id));
        // A simulator takes input only where Xcode's frameworks do (CI's Macs).
        assert_eq!(devs.view_only("simulator:U1"), !sim_hid::supported());

        let mut cap = devs.open(&list[0].id).unwrap();
        let frame = std::sync::atomic::AtomicU64::new(0);
        wait("a green picture", || {
            cap.rgb(frame.fetch_add(1, Ordering::Relaxed)).unwrap()[..3] == [0, 255, 0]
        });
        cap.input(&[
            LiveEvent::Pointer {
                action: PointerAction::Down,
                x: 0.5,
                y: 0.5,
                button: Some(0),
            },
            LiveEvent::Pointer {
                action: PointerAction::Up,
                x: 0.5,
                y: 0.5,
                button: Some(0),
            },
        ]);
        assert_eq!(cap.action("home", None).unwrap(), None);
        assert!(cap.action("teleport", None).is_err());
        // Screenshot: the device's own full-size PNG, at once.
        let full = cap.action("screenshot", None).unwrap().unwrap();
        assert_eq!(png_to_rgb(&full).unwrap().0, 4);
        let log = d.path().join("calls.log");
        wait("the tap and Home", || {
            std::fs::read_to_string(&log).is_ok_and(|l| l.lines().count() >= 2)
        });
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "-s emulator-5554 shell input tap 200 400\n-s emulator-5554 shell input keyevent 3\n"
        );
    }

    #[test]
    fn nothing_to_watch_without_the_tools() {
        let devs = Devices::new(Tools::default());
        assert!(devs.sources().is_empty());
        assert_eq!(devs.unavailable(), [NO_TOOLS]);
    }
}
