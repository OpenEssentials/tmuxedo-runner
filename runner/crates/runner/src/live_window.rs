//! The window-share live source (docs/design/live-view.md §4), Linux X11
//! slice: share one top-level window, the whole screen, or a **virtual
//! display** (Xvfb) for machines without a monitor.
//!
//! - **Windows**: listed from `_NET_CLIENT_LIST_STACKING` (or the root's
//!   children without a window manager), frontmost first and grouped by
//!   app, never tmuxedo's own (by pid, app or title), each with a small
//!   thumbnail. Captured through XComposite (the window's own pixmap, so a
//!   covered window still shows) or a plain `GetImage` when the server has
//!   no Composite. Input goes in through XTEST.
//! - **Whole screen**: the root window (not offered on Wayland, where the
//!   XWayland root is black).
//! - **Open on a virtual display**: starts `Xvfb` on a free display number
//!   the first time it is opened and offers its screen; apps started with
//!   `DISPLAY=:<n>` show there. It runs until the runner stops.
//! - **Wayland**: one more source, "Choose a window or screen", through the
//!   xdg-desktop-portal ScreenCast picker (crate::live_wayland); XWayland
//!   windows are still listed one by one. Without the portal (or a runner
//!   built without the `wayland` feature) [`WindowShare::unavailable`] says
//!   why in one sentence.
//! - **Windows**: top-level windows and the primary screen through
//!   Windows.Graphics.Capture, input through `SendInput` ([`win`]).
//!
//! Off unless `TMUXEDO_LIVE_WINDOWS=1` (crate::live::LiveOptions). The X11
//! protocol is spoken in pure Rust (x11rb), so no system library is linked;
//! only the virtual display needs the `Xvfb` program.
//!
//! Pictures are scaled to fit [`MAX_W`]×[`MAX_H`]; stills are PNG (a
//! quantised PNG when a full-colour one would not fit a LIVE frame), video
//! gets the true colours ([`crate::live_source::Capture::rgb`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::live_provider::ProviderHub;
use crate::live_source::{own_window, Capture, LiveSource, SourceInfo};
use crate::live_wayland::{WaylandPortal, PORTAL_ID};
use crate::plugin::manifest::Manifest;
use tmuxedo_protocol::live::{self as wire, LiveEvent, PointerAction};

/// The plugin's id (`plugins/window-share`).
pub const PLUGIN_ID: &str = "window-share";
/// The largest picture sent; bigger windows are scaled down to fit.
pub const MAX_W: u32 = 1280;
pub const MAX_H: u32 = 720;
/// Pictures per second.
pub const FPS: u32 = 8;
/// Windows listed at most (each carries a thumbnail).
pub const MAX_WINDOWS: usize = 16;
/// Windows smaller than this (either side) are not listed.
pub const MIN_SIDE: u32 = 32;
/// Thumbnails fit this box.
pub const THUMB_W: u32 = 96;
pub const THUMB_H: u32 = 54;
/// A thumbnail is reused for this long.
const THUMB_TTL: Duration = Duration::from_secs(5);
/// The whole screen.
pub const SCREEN_ID: &str = "window:screen";
/// The virtual display.
pub const VIRTUAL_ID: &str = "window:virtual";
/// The virtual display's size.
pub const VIRTUAL_W: u32 = 1280;
pub const VIRTUAL_H: u32 = 720;
/// The first display number tried for the virtual display.
const VIRTUAL_FIRST: u32 = 90;
/// A still larger than this goes out as a quantised PNG (a LIVE frame is at
/// most 1 MiB with its header).
const STILL_MAX: usize = wire_max_payload();

const fn wire_max_payload() -> usize {
    tmuxedo_protocol::codec::MAX_FRAME_BYTES - 64 * 1024
}

/// Why sharing a Wayland desktop's windows is not offered (a runner built
/// without the `wayland` feature; otherwise crate::live_wayland says why).
pub const WAYLAND_ONLY: &str =
    "This is a Wayland desktop and this runner was built without screen-cast portal support, so its windows cannot be shared.";
/// Said next to the XWayland windows that are listed on a Wayland desktop
/// when the runner has no portal support.
pub const WAYLAND_PARTIAL: &str =
    "Only X11 (XWayland) apps can be shared on this Wayland desktop, as this runner was built without screen-cast portal support.";
/// No display and no Xvfb.
pub const NO_DISPLAY: &str = "There is no X display here and Xvfb is not installed, so there is nothing to share.";
/// Not Linux or Windows (and no capture provider).
pub const NOT_HERE: &str = "Window share on this system comes in a later version of tmuxedo.";

// ── what is listed ───────────────────────────────────────────────────────

/// A top-level window as the X server describes it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Win {
    pub id: u32,
    pub title: String,
    /// `WM_CLASS`'s class (the app).
    pub app: Option<String>,
    /// `_NET_WM_PID`.
    pub pid: Option<u32>,
    pub width: u32,
    pub height: u32,
    /// Mapped and viewable.
    pub viewable: bool,
    /// Menus, tooltips and the like.
    pub override_redirect: bool,
    /// A desktop or a dock/panel (`_NET_WM_WINDOW_TYPE`).
    pub skip: bool,
}

/// Is `title` one of tmuxedo's (its own web app in a browser would show its
/// own live view, codes and links included)? Errs on the side of hiding.
pub fn own_title(title: &str) -> bool {
    title.to_ascii_lowercase().contains("tmuxedo")
}

/// The windows to offer, from `stack` (bottom to top): viewable, normal,
/// not tiny, not tmuxedo's own; frontmost first, grouped by app (an app's
/// group sits where its frontmost window is); at most [`MAX_WINDOWS`].
pub fn pick_windows(stack: &[Win], own_pid: u32) -> Vec<Win> {
    let ok: Vec<&Win> = stack
        .iter()
        .rev()
        .filter(|w| w.viewable && !w.override_redirect && !w.skip)
        .filter(|w| w.width >= MIN_SIDE && w.height >= MIN_SIDE)
        .filter(|w| !own_title(&w.title) && !own_window(&info_for(w, 1, 1), own_pid))
        .collect();
    let mut apps: Vec<Option<&str>> = vec![];
    for w in &ok {
        let a = w.app.as_deref();
        if a.is_none() || !apps.contains(&a) {
            apps.push(a);
        }
    }
    let mut out: Vec<Win> = vec![];
    for a in apps {
        for w in &ok {
            if a.is_some() && w.app.as_deref() == a && !out.iter().any(|o| o.id == w.id) {
                out.push((*w).clone());
            } else if a.is_none() && w.app.is_none() && !out.iter().any(|o| o.id == w.id) {
                out.push((*w).clone());
                break;
            }
        }
    }
    out.truncate(MAX_WINDOWS);
    out
}

/// A window's source id.
pub fn window_source_id(id: u32) -> String {
    format!("window:x11-{id:x}")
}

/// What a source id points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Window(u32),
    Screen,
    Virtual,
}

pub fn parse_source(id: &str) -> Option<Target> {
    match id {
        SCREEN_ID => Some(Target::Screen),
        VIRTUAL_ID => Some(Target::Virtual),
        _ => {
            let hex = id.strip_prefix("window:x11-")?;
            if hex.is_empty() || hex.len() > 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16)
                .ok()
                .filter(|n| *n != 0)
                .map(Target::Window)
        }
    }
}

/// The `live.sources` entry for a window of `w`×`h` picture pixels.
fn info_for(win: &Win, w: u32, h: u32) -> SourceInfo {
    let name = match (&win.app, win.title.trim()) {
        (_, t) if !t.is_empty() => t.chars().take(120).collect(),
        (Some(a), _) => a.clone(),
        (None, _) => format!("Window {:x}", win.id),
    };
    SourceInfo {
        id: window_source_id(win.id),
        kind: "window".into(),
        name,
        width: w,
        height: h,
        app: win.app.clone(),
        pid: win.pid,
        thumbnail: None,
    }
}

// ── pictures ─────────────────────────────────────────────────────────────

/// `w`×`h` scaled down (never up) to fit `max_w`×`max_h`, keeping the
/// aspect, with even sides (I420 wants them) of at least 2.
pub fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let (w, h) = (w.max(1) as u64, h.max(1) as u64);
    let (mw, mh) = (max_w.max(2) as u64, max_h.max(2) as u64);
    let (sw, sh) = if w <= mw && h <= mh {
        (w, h)
    } else if w * mh >= h * mw {
        (mw, (h * mw / w).max(1))
    } else {
        ((w * mh / h).max(1), mh)
    };
    let even = |v: u64| ((v as u32) & !1).max(2);
    (even(sw), even(sh))
}

/// Scale packed RGB `sw`×`sh` to `dw`×`dh`: the average of the covered
/// source pixels when shrinking, the nearest one when growing.
pub fn scale_rgb(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    if (sw, sh) == (dw, dh) && src.len() == sw * sh * 3 {
        return src.to_vec();
    }
    let mut out = vec![0u8; dw * dh * 3];
    if sw == 0 || sh == 0 || src.len() < sw * sh * 3 {
        return out;
    }
    for y in 0..dh {
        let y0 = y * sh / dh;
        let y1 = ((y + 1) * sh / dh).max(y0 + 1).min(sh);
        for x in 0..dw {
            let x0 = x * sw / dw;
            let x1 = ((x + 1) * sw / dw).max(x0 + 1).min(sw);
            let mut acc = [0u64; 3];
            for sy in y0..y1 {
                let row = &src[(sy * sw + x0) * 3..(sy * sw + x1) * 3];
                for p in row.chunks_exact(3) {
                    acc[0] += p[0] as u64;
                    acc[1] += p[1] as u64;
                    acc[2] += p[2] as u64;
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u64;
            let o = (y * dw + x) * 3;
            for c in 0..3 {
                out[o + c] = ((acc[c] + n / 2) / n) as u8;
            }
        }
    }
    out
}

/// How the server packs a pixel of a ZPixmap image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelFormat {
    pub bits_per_pixel: u8,
    pub scanline_pad: u8,
    /// Most significant byte first.
    pub msb: bool,
    pub red: u32,
    pub green: u32,
    pub blue: u32,
}

impl Default for PixelFormat {
    fn default() -> Self {
        PixelFormat {
            bits_per_pixel: 32,
            scanline_pad: 32,
            msb: false,
            red: 0xff_0000,
            green: 0xff00,
            blue: 0xff,
        }
    }
}

/// One channel out of `px` by `mask`, as 8 bits.
fn channel(px: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let v = (px & mask) >> mask.trailing_zeros();
    let bits = (mask >> mask.trailing_zeros()).count_ones();
    if bits >= 8 {
        (v >> (bits - 8)) as u8
    } else {
        // Spread a narrow channel over 0..=255.
        ((v * 255) / ((1u32 << bits) - 1)) as u8
    }
}

/// A ZPixmap image (`w`×`h`, laid out as `f`) as packed RGB, or None when
/// the format is not one this reads (16, 24 or 32 bits a pixel).
pub fn to_rgb(data: &[u8], w: u32, h: u32, f: PixelFormat) -> Option<Vec<u8>> {
    let bpp = f.bits_per_pixel as usize;
    if !matches!(bpp, 16 | 24 | 32) || f.scanline_pad == 0 {
        return None;
    }
    let pad = f.scanline_pad as usize;
    let stride = (w as usize * bpp).div_ceil(pad) * pad / 8;
    if data.len() < stride * h as usize {
        return None;
    }
    let bytes = bpp / 8;
    let mut out = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h as usize {
        let row = &data[y * stride..y * stride + w as usize * bytes];
        for p in row.chunks_exact(bytes) {
            let mut v = 0u32;
            if f.msb {
                for b in p {
                    v = (v << 8) | *b as u32;
                }
            } else {
                for b in p.iter().rev() {
                    v = (v << 8) | *b as u32;
                }
            }
            out.extend_from_slice(&[channel(v, f.red), channel(v, f.green), channel(v, f.blue)]);
        }
    }
    Some(out)
}

/// RGB → the nearest colour of the live palette (crate::live::palette_rgb),
/// for callers that still want palette indices.
pub fn rgb_to_palette(rgb: &[u8]) -> Vec<u8> {
    let pal = crate::live::palette_rgb();
    let pal: Vec<(i32, i32, i32)> = pal
        .chunks_exact(3)
        .map(|c| (c[0] as i32, c[1] as i32, c[2] as i32))
        .collect();
    rgb.chunks_exact(3)
        .map(|p| {
            let (r, g, b) = (p[0] as i32, p[1] as i32, p[2] as i32);
            pal.iter()
                .enumerate()
                .min_by_key(|(_, c)| (c.0 - r).pow(2) + (c.1 - g).pow(2) + (c.2 - b).pow(2))
                .map_or(0, |(i, _)| i as u8)
        })
        .collect()
}

/// An uncompressed bottom-up 24-bit BMP of packed RGB (thumbnails).
pub fn bmp24(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let stride = (w as usize * 3).div_ceil(4) * 4;
    let offset = 14 + 40;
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
    b.extend_from_slice(&24u16.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&((stride * h as usize) as u32).to_le_bytes());
    b.extend_from_slice(&2835u32.to_le_bytes());
    b.extend_from_slice(&2835u32.to_le_bytes());
    b.extend_from_slice(&[0; 8]);
    for y in (0..h as usize).rev() {
        for x in 0..w as usize {
            let i = (y * w as usize + x) * 3;
            let p = rgb.get(i..i + 3).unwrap_or(&[0, 0, 0]);
            b.extend_from_slice(&[p[2], p[1], p[0]]);
        }
        b.extend(std::iter::repeat_n(0u8, stride - w as usize * 3));
    }
    b
}

/// A full-colour PNG.
pub fn png_rgb(w: u32, h: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = vec![];
    {
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(png::ColorType::Rgb);
        e.set_depth(png::BitDepth::Eight);
        let mut wr = e.write_header().map_err(|e| e.to_string())?;
        wr.write_image_data(rgb).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// A 3-3-2 quantised 8-bit PNG (smaller, for a still that is too big).
pub fn png_332(w: u32, h: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    let pal: Vec<u8> = (0..=255u32)
        .flat_map(|i| {
            let r = ((i >> 5) & 7) * 255 / 7;
            let g = ((i >> 2) & 7) * 255 / 7;
            let b = (i & 3) * 255 / 3;
            [r as u8, g as u8, b as u8]
        })
        .collect();
    let px: Vec<u8> = rgb
        .chunks_exact(3)
        .map(|p| (p[0] & 0xe0) | ((p[1] & 0xe0) >> 3) | (p[2] >> 6))
        .collect();
    let mut out = vec![];
    {
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(png::ColorType::Indexed);
        e.set_depth(png::BitDepth::Eight);
        e.set_palette(pal);
        let mut wr = e.write_header().map_err(|e| e.to_string())?;
        wr.write_image_data(&px).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// A still for viewers: a full-colour PNG, or a quantised one if that does
/// not fit a LIVE frame.
pub fn still(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    match png_rgb(w, h, rgb) {
        Ok(p) if p.len() <= STILL_MAX => p,
        _ => png_332(w, h, rgb).unwrap_or_default(),
    }
}

// ── input ────────────────────────────────────────────────────────────────

/// One XTEST event, in root coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XIn {
    Motion(i16, i16),
    Button(u8, bool),
    Key(u32, bool),
}

/// Scroll clicks per pixel of `dx`/`dy`.
const SCROLL_PX: f64 = 50.0;
const MAX_CLICKS: u32 = 10;

/// Wheel clicks for a scroll of `d` pixels (at least one, at most
/// [`MAX_CLICKS`]; none for zero).
pub fn scroll_clicks(d: f64) -> u32 {
    if d == 0.0 {
        0
    } else {
        ((d.abs() / SCROLL_PX).round() as u32).clamp(1, MAX_CLICKS)
    }
}

/// The DOM button (0 main, 1 middle, 2 secondary, 3 back, 4 forward) as an
/// X button.
pub fn x_button(b: Option<u8>) -> u8 {
    match b.unwrap_or(0) {
        1 => 2,
        2 => 3,
        3 => 8,
        4 => 9,
        _ => 1,
    }
}

/// The keysym of one character.
pub fn char_keysym(c: char) -> u32 {
    match c {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        '\u{8}' => 0xff08,
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as u32,
        _ => 0x0100_0000 + c as u32,
    }
}

/// The keysym of a DOM `KeyboardEvent.key` value, or None for one this
/// does not send (dead keys, "Unidentified", media keys…).
pub fn keysym_for(key: &str) -> Option<u32> {
    let mut chars = key.chars();
    if let (Some(c), None) = (chars.next(), chars.clone().next()) {
        return Some(char_keysym(c));
    }
    Some(match key {
        "Enter" => 0xff0d,
        "Tab" => 0xff09,
        "Backspace" => 0xff08,
        "Escape" => 0xff1b,
        "Delete" => 0xffff,
        "Insert" => 0xff63,
        "Home" => 0xff50,
        "End" => 0xff57,
        "PageUp" => 0xff55,
        "PageDown" => 0xff56,
        "ArrowLeft" => 0xff51,
        "ArrowUp" => 0xff52,
        "ArrowRight" => 0xff53,
        "ArrowDown" => 0xff54,
        "Shift" => 0xffe1,
        "Control" => 0xffe3,
        "Alt" => 0xffe9,
        "Meta" | "OS" => 0xffeb,
        "CapsLock" => 0xffe5,
        "ContextMenu" => 0xff67,
        "PrintScreen" => 0xff61,
        "Pause" => 0xff13,
        "ScrollLock" => 0xff14,
        "NumLock" => 0xff7f,
        "AltGraph" => 0xfe03,
        _ => {
            let n: u32 = key.strip_prefix('F')?.parse().ok()?;
            if !(1..=24).contains(&n) {
                return None;
            }
            0xffbe + n - 1
        }
    })
}

/// Input from a viewer (normalised over the `pic` picture) as XTEST events
/// for a window whose top-left is at `(wx, wy)` on the root and whose size
/// is `win`.
pub fn map_input(events: &[LiveEvent], pic: (u32, u32), (wx, wy): (i32, i32), win: (u32, u32)) -> Vec<XIn> {
    let at = |x: f64, y: f64| -> XIn {
        let (px, py) = wire::to_pixel(x, y, pic.0, pic.1);
        let sx = (px as u64 * win.0 as u64 / pic.0.max(1) as u64) as i32;
        let sy = (py as u64 * win.1 as u64 / pic.1.max(1) as u64) as i32;
        let c = |v: i32| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        XIn::Motion(c(wx + sx), c(wy + sy))
    };
    let clicks = scroll_clicks;
    let mut out = vec![];
    for e in events {
        match e {
            LiveEvent::Pointer { action, x, y, button } => {
                out.push(at(*x, *y));
                match action {
                    PointerAction::Down => out.push(XIn::Button(x_button(*button), true)),
                    PointerAction::Up => out.push(XIn::Button(x_button(*button), false)),
                    PointerAction::Move => {}
                }
            }
            LiveEvent::Scroll { x, y, dx, dy } => {
                out.push(at(*x, *y));
                for (d, neg, pos) in [(*dy, 4u8, 5u8), (*dx, 6, 7)] {
                    let b = if d < 0.0 { neg } else { pos };
                    for _ in 0..clicks(d) {
                        out.push(XIn::Button(b, true));
                        out.push(XIn::Button(b, false));
                    }
                }
            }
            LiveEvent::Key { down, key } => {
                if let Some(k) = keysym_for(key) {
                    out.push(XIn::Key(k, *down));
                }
            }
            LiveEvent::Text(t) => {
                for c in t.chars() {
                    let k = char_keysym(c);
                    out.push(XIn::Key(k, true));
                    out.push(XIn::Key(k, false));
                }
            }
        }
    }
    out
}

/// Shift's keysym.
pub const SHIFT_L: u32 = 0xffe1;

/// The keycode that types `keysym` in a keyboard mapping (`syms`, `per`
/// keysyms for each keycode from `min`), and whether Shift is needed. Only
/// the first two columns (plain, shifted) are looked at.
pub fn keycode_for(keysym: u32, min: u8, per: u8, syms: &[u32]) -> Option<(u8, bool)> {
    let per = per as usize;
    if per == 0 {
        return None;
    }
    for col in 0..per.min(2) {
        for (i, row) in syms.chunks(per).enumerate() {
            if row.get(col) == Some(&keysym) {
                let kc = min as usize + i;
                return (kc <= 255).then_some((kc as u8, col == 1));
            }
        }
    }
    // A letter whose mapping lists only the upper case in the first column
    // (X fills in the lower case).
    if let Some(c) = char::from_u32(keysym).filter(|c| c.is_ascii_lowercase()) {
        let up = c.to_ascii_uppercase() as u32;
        for (i, row) in syms.chunks(per).enumerate() {
            if row.first() == Some(&up) && row.get(1).is_none_or(|s| *s == 0) {
                let kc = min as usize + i;
                return (kc <= 255).then_some((kc as u8, false));
            }
        }
    }
    None
}

// ── the virtual display ──────────────────────────────────────────────────

/// `name` on `path` (a `PATH` value), if it is there and executable.
pub fn find_in_path(name: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let names = crate::platform::program_file_names(name);
    std::env::split_paths(path?)
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(|p| crate::platform::executable_file(p))
}

/// The X socket directory.
const X_SOCKETS: &str = "/tmp/.X11-unix";

/// Is display `n` in use (its lock file or socket exists)?
pub fn display_taken(n: u32) -> bool {
    Path::new(&format!("/tmp/.X{n}-lock")).exists() || Path::new(&format!("{X_SOCKETS}/X{n}")).exists()
}

/// The first display number from `from` (100 tried) that `taken` says is
/// free.
pub fn free_display(from: u32, taken: impl Fn(u32) -> bool) -> Option<u32> {
    (from..from + 100).find(|n| !taken(*n))
}

/// Xvfb's arguments for display `n` of `w`×`h`: no TCP, kept up when the
/// last client leaves.
pub fn xvfb_args(n: u32, w: u32, h: u32) -> Vec<String> {
    vec![
        format!(":{n}"),
        "-screen".into(),
        "0".into(),
        format!("{w}x{h}x24"),
        "-nolisten".into(),
        "tcp".into(),
        "-noreset".into(),
    ]
}

/// A running Xvfb. Stopped (killed and reaped) when dropped.
#[derive(Debug)]
pub struct VirtualDisplay {
    child: Child,
    pub number: u32,
    pub width: u32,
    pub height: u32,
}

impl VirtualDisplay {
    /// Start `xvfb` on a free display and wait (up to 5 s) for its socket.
    pub fn start(xvfb: &Path, width: u32, height: u32) -> Result<VirtualDisplay, String> {
        let mut from = VIRTUAL_FIRST;
        for _ in 0..3 {
            let n = free_display(from, display_taken).ok_or("no free X display number")?;
            let mut child = Command::new(xvfb)
                .args(xvfb_args(n, width, height))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("could not start {}: {e}", xvfb.display()))?;
            let socket = PathBuf::from(format!("{X_SOCKETS}/X{n}"));
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(Some(_)) = child.try_wait() {
                    // Lost a race for the number: try the next one.
                    break;
                }
                if socket.exists() {
                    return Ok(VirtualDisplay {
                        child,
                        number: n,
                        width,
                        height,
                    });
                }
                if Instant::now() >= until {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("Xvfb did not come up within 5 seconds".into());
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            from = n + 1;
        }
        Err("Xvfb stopped as it started".into())
    }

    /// Its `DISPLAY` value.
    pub fn display(&self) -> String {
        format!(":{}", self.number)
    }

    /// Still running?
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for VirtualDisplay {
    /// SIGTERM first: Xvfb removes its socket and `/tmp/.X<n>-lock` only
    /// then, and stale ones keep that display number taken. SIGKILL after
    /// 2 s if it is still there.
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            crate::platform::signal(self.child.id() as i32, crate::platform::sig::SIGTERM);
            let until = Instant::now() + Duration::from_secs(2);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ── the plugin ───────────────────────────────────────────────────────────

/// What desktop this runner sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desk {
    /// The X display (`DISPLAY`), when there is one.
    pub x11: Option<String>,
    /// A Wayland session (`WAYLAND_DISPLAY` or `XDG_SESSION_TYPE=wayland`).
    pub wayland: bool,
}

impl Desk {
    pub fn from_env(display: Option<&str>, wayland: Option<&str>) -> Desk {
        Desk::from_session(display, wayland, None)
    }

    /// `DISPLAY`, `WAYLAND_DISPLAY` and `XDG_SESSION_TYPE`.
    pub fn from_session(display: Option<&str>, wayland: Option<&str>, session_type: Option<&str>) -> Desk {
        let set = |v: Option<&str>| v.map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
        Desk {
            x11: set(display),
            wayland: crate::live_wayland::is_wayland(wayland, session_type),
        }
    }
}

/// Why some (or all) windows cannot be shared here, in a sentence each.
/// `portal`: None when the runner has no portal support, else the portal's
/// status (crate::live_wayland::WaylandPortal::status).
pub fn unavailable_reasons(desk: &Desk, linux: bool, xvfb: bool, portal: Option<Result<(), &str>>) -> Vec<String> {
    if !linux {
        return vec![NOT_HERE.into()];
    }
    match (&desk.x11, desk.wayland, portal) {
        (_, true, Some(Ok(()))) => vec![],
        (_, true, Some(Err(why))) => vec![why.into()],
        (None, true, None) => vec![WAYLAND_ONLY.into()],
        (Some(_), true, None) => vec![WAYLAND_PARTIAL.into()],
        (None, false, _) if !xvfb => vec![NO_DISPLAY.into()],
        _ => vec![],
    }
}

/// The window-share plugin.
pub struct WindowShare {
    manifest: Manifest,
    desk: Desk,
    xvfb: Option<PathBuf>,
    virtual_display: Arc<Mutex<Option<VirtualDisplay>>>,
    thumbs: Mutex<HashMap<String, (Instant, Vec<u8>)>>,
    /// The ScreenCast portal on a Wayland desktop (crate::live_wayland).
    portal: Option<WaylandPortal>,
    /// The Mac app's windows (crate::live_provider).
    provider: Option<ProviderHub>,
    /// This desktop's windows through Graphics.Capture ([`win`]).
    windows: bool,
}

impl WindowShare {
    /// From the runner's environment (`DISPLAY`, `WAYLAND_DISPLAY`,
    /// `XDG_SESSION_TYPE`, `PATH`, the session bus).
    pub fn from_env() -> WindowShare {
        let var = |k: &str| std::env::var(k).ok();
        let desk = Desk::from_session(
            var("DISPLAY").as_deref(),
            var("WAYLAND_DISPLAY").as_deref(),
            var("XDG_SESSION_TYPE").as_deref(),
        );
        let portal = desk.wayland.then(WaylandPortal::from_env).flatten();
        WindowShare::new(desk, find_in_path("Xvfb", std::env::var_os("PATH").as_deref()))
            .with_portal(portal)
            .with_provider(crate::live_provider::global())
    }

    /// Share what a capture provider (the Mac app) offers too.
    pub fn with_provider(mut self, provider: Option<ProviderHub>) -> WindowShare {
        self.provider = provider;
        self
    }

    /// Share through the ScreenCast portal too (Wayland desktops only).
    pub fn with_portal(mut self, portal: Option<WaylandPortal>) -> WindowShare {
        self.portal = portal.filter(|_| self.desk.wayland && cfg!(target_os = "linux"));
        self
    }

    pub fn new(desk: Desk, xvfb: Option<PathBuf>) -> WindowShare {
        WindowShare {
            manifest: crate::live_source::builtin_manifest(PLUGIN_ID),
            desk,
            xvfb: xvfb.filter(|_| cfg!(target_os = "linux")),
            virtual_display: Default::default(),
            thumbs: Default::default(),
            portal: None,
            provider: None,
            windows: cfg!(windows),
        }
    }

    /// The running virtual display's `DISPLAY`, if one is running.
    pub fn virtual_display(&self) -> Option<String> {
        let mut v = self.virtual_display.lock().ok()?;
        if v.as_mut().is_some_and(|d| !d.alive()) {
            *v = None;
        }
        v.as_ref().map(|d| d.display())
    }

    /// A thumbnail for `id`, from the cache or `make`.
    fn thumb(&self, id: &str, now: Instant, make: impl FnOnce() -> Option<Vec<u8>>) -> Option<Vec<u8>> {
        if let Some((at, t)) = self.thumbs.lock().ok()?.get(id) {
            if now.duration_since(*at) < THUMB_TTL {
                return Some(t.clone());
            }
        }
        let t = make()?;
        self.thumbs.lock().ok()?.insert(id.to_owned(), (now, t.clone()));
        Some(t)
    }

    fn forget_thumbs(&self, keep: &[SourceInfo]) {
        if let Ok(mut t) = self.thumbs.lock() {
            t.retain(|id, _| keep.iter().any(|s| &s.id == id));
        }
    }
}

impl LiveSource for WindowShare {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn sources(&self) -> Vec<SourceInfo> {
        let now = Instant::now();
        let mut out = vec![];
        if let Some(p) = self.portal.as_ref().filter(|p| p.status(now).is_ok()) {
            out.push(p.source());
        }
        if let Some(p) = &self.provider {
            out.extend(p.sources().0);
        }
        if self.windows {
            for (w, size) in win::list(std::process::id()) {
                let mut s = info_for(&w, size.0, size.1);
                s.id = win::source_id(w.id);
                s.thumbnail = self.thumb(&s.id, now, || win::thumbnail(win::WinTarget::Window(w.id)));
                out.push(s);
            }
            if let Some((w, h)) = win::screen_size() {
                let (w, h) = fit(w, h, MAX_W, MAX_H);
                out.push(SourceInfo {
                    id: SCREEN_ID.into(),
                    kind: "window".into(),
                    name: "Whole screen".into(),
                    width: w,
                    height: h,
                    app: None,
                    pid: None,
                    thumbnail: self.thumb(SCREEN_ID, now, || win::thumbnail(win::WinTarget::Screen)),
                });
            }
        }
        if let Some(d) = &self.desk.x11 {
            for (win, (w, h)) in x11::list(d) {
                let mut s = info_for(&win, w, h);
                s.thumbnail = self.thumb(&s.id, now, || x11::thumbnail(d, Target::Window(win.id)));
                out.push(s);
            }
            // The XWayland root is black: no whole screen on Wayland.
            if !self.desk.wayland {
                if let Some((w, h)) = x11::screen_size(d) {
                    let (w, h) = fit(w, h, MAX_W, MAX_H);
                    out.push(SourceInfo {
                        id: SCREEN_ID.into(),
                        kind: "window".into(),
                        name: "Whole screen".into(),
                        width: w,
                        height: h,
                        app: None,
                        pid: None,
                        thumbnail: self.thumb(SCREEN_ID, now, || x11::thumbnail(d, Target::Screen)),
                    });
                }
            }
        }
        if self.xvfb.is_some() {
            let running = self.virtual_display();
            let (w, h) = fit(VIRTUAL_W, VIRTUAL_H, MAX_W, MAX_H);
            out.push(SourceInfo {
                id: VIRTUAL_ID.into(),
                kind: "window".into(),
                name: match &running {
                    Some(d) => format!("Virtual display (DISPLAY={d})"),
                    None => "Open on a virtual display".into(),
                },
                width: w,
                height: h,
                app: None,
                pid: None,
                thumbnail: running
                    .as_deref()
                    .and_then(|d| self.thumb(VIRTUAL_ID, now, || x11::thumbnail(d, Target::Screen))),
            });
        }
        self.forget_thumbs(&out);
        out
    }

    fn open(&mut self, source: &str) -> Option<Box<dyn Capture>> {
        if source == PORTAL_ID {
            return self.portal.as_ref()?.open();
        }
        if source.starts_with(crate::live_provider::ID_PREFIX) {
            return self.provider.as_ref()?.open(source);
        }
        if self.windows {
            if source == SCREEN_ID {
                return win::open(win::WinTarget::Screen);
            }
            return win::open(win::WinTarget::Window(win::parse_source(source)?));
        }
        match parse_source(source)? {
            Target::Virtual => {
                let xvfb = self.xvfb.clone()?;
                let display = {
                    let mut v = self.virtual_display.lock().ok()?;
                    if v.as_mut().is_none_or(|d| !d.alive()) {
                        *v = Some(VirtualDisplay::start(&xvfb, VIRTUAL_W, VIRTUAL_H).ok()?);
                    }
                    v.as_ref()?.display()
                };
                x11::open(&display, Target::Screen)
            }
            t => x11::open(self.desk.x11.as_deref()?, t),
        }
    }

    fn unavailable(&self) -> Vec<String> {
        if self.windows {
            let (interactive, supported) = win::status();
            return win::reasons(interactive, supported);
        }
        if let Some(p) = &self.provider {
            // A Mac: its windows come from the app, or not at all.
            if !cfg!(target_os = "linux") {
                return if p.connected() {
                    p.sources().1
                } else {
                    vec![crate::live_provider::NO_PROVIDER.into()]
                };
            }
            if p.connected() {
                return p.sources().1;
            }
        }
        let portal = self.portal.as_ref().map(|p| p.status(Instant::now()).map(|_| ()));
        unavailable_reasons(&self.desk, cfg!(target_os = "linux"), self.xvfb.is_some(), portal)
    }
}

/// One open capture's last picture, so a frame's still, video and agent
/// screenshot share one grab.
#[derive(Default)]
pub(crate) struct LastPicture(Mutex<Option<(u64, Arc<Vec<u8>>)>>);

impl LastPicture {
    pub(crate) fn get(&self, frame: u64, grab: impl FnOnce() -> Vec<u8>) -> Arc<Vec<u8>> {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((f, p)) = g.as_ref() {
            if *f == frame {
                return p.clone();
            }
        }
        let p = Arc::new(grab());
        *g = Some((frame, p.clone()));
        p
    }
}

#[cfg(target_os = "linux")]
#[path = "live_window_x11.rs"]
mod x11;

#[path = "live_window_win.rs"]
pub mod win;

#[cfg(not(target_os = "linux"))]
mod x11 {
    use super::*;
    pub fn list(_: &str) -> Vec<(Win, (u32, u32))> {
        vec![]
    }
    pub fn screen_size(_: &str) -> Option<(u32, u32)> {
        None
    }
    pub fn thumbnail(_: &str, _: Target) -> Option<Vec<u8>> {
        None
    }
    pub fn open(_: &str, _: Target) -> Option<Box<dyn Capture>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: u32, app: &str, title: &str) -> Win {
        Win {
            id,
            title: title.into(),
            app: (!app.is_empty()).then(|| app.into()),
            pid: Some(1000 + id),
            width: 640,
            height: 480,
            viewable: true,
            ..Default::default()
        }
    }

    #[test]
    fn windows_are_filtered_frontmost_first_and_grouped_by_app() {
        let me = std::process::id();
        let mut hidden = win(1, "Gedit", "notes");
        hidden.viewable = false;
        let mut menu = win(2, "Firefox", "menu");
        menu.override_redirect = true;
        let mut dock = win(3, "Panel", "panel");
        dock.skip = true;
        let mut tiny = win(4, "Xeyes", "eyes");
        tiny.width = 20;
        let mut ours_pid = win(5, "Xterm", "shell");
        ours_pid.pid = Some(me);
        let ours_app = win(6, "tmuxedo", "x");
        let ours_bundle = win(7, "dev.tmuxedo.desktop", "x");
        let ours_title = win(8, "Firefox", "Machines — tmuxedo");
        // Bottom to top.
        let stack = vec![
            hidden,
            win(10, "Firefox", "docs"),
            menu,
            dock,
            win(11, "Code", "main.rs"),
            tiny,
            ours_pid,
            ours_app,
            ours_bundle,
            ours_title,
            win(12, "Firefox", "search"),
            win(13, "", "untitled"),
        ];
        let ids: Vec<u32> = pick_windows(&stack, me).iter().map(|w| w.id).collect();
        // Frontmost first: the app-less window, then Firefox (both of its
        // windows, front one first), then Code.
        assert_eq!(ids, [13, 12, 10, 11]);
    }

    #[test]
    fn at_most_max_windows_are_listed() {
        let stack: Vec<Win> = (1..=40).map(|i| win(i, &format!("App{i}"), "w")).collect();
        let got = pick_windows(&stack, 1);
        assert_eq!(got.len(), MAX_WINDOWS);
        assert_eq!(got[0].id, 40);
    }

    #[test]
    fn listed_windows_pass_the_host_rules() {
        let w = win(0x3a0_0007, "Firefox", "docs");
        let s = info_for(&w, 640, 480);
        assert_eq!(s.id, "window:x11-3a00007");
        assert!(wire::valid_source_id(&s.id));
        let p =
            crate::live_source::Plugged::new(Box::new(WindowShare::new(Desk::from_env(None, None), None)), "builtin")
                .unwrap();
        assert!(p.input && !p.devices);
        assert_eq!(p.refuse(&s, std::process::id()), None);
        let mut own = s.clone();
        own.pid = Some(std::process::id());
        assert!(p.refuse(&own, std::process::id()).is_some());
    }

    #[test]
    fn source_ids_round_trip() {
        assert_eq!(
            parse_source(&window_source_id(0x1c00003)),
            Some(Target::Window(0x1c00003))
        );
        assert_eq!(parse_source(SCREEN_ID), Some(Target::Screen));
        assert_eq!(parse_source(VIRTUAL_ID), Some(Target::Virtual));
        for bad in [
            "window:x11-",
            "window:x11-0",
            "window:x11-zz",
            "window:x11-123456789",
            "test:pattern",
            "window:3",
        ] {
            assert_eq!(parse_source(bad), None, "{bad}");
        }
    }

    #[test]
    fn big_windows_fit_the_largest_picture_with_even_sides() {
        assert_eq!(fit(1920, 1080, MAX_W, MAX_H), (1280, 720));
        assert_eq!(fit(1080, 1920, MAX_W, MAX_H), (404, 720));
        assert_eq!(fit(801, 601, MAX_W, MAX_H), (800, 600));
        assert_eq!(fit(3000, 500, MAX_W, MAX_H), (1280, 212));
        assert_eq!(fit(1, 1, MAX_W, MAX_H), (2, 2));
        assert_eq!(fit(1920, 1080, THUMB_W, THUMB_H), (96, 54));
    }

    #[test]
    fn scaling_averages_down_and_repeats_up() {
        // 2×2: red, green / blue, white → one pixel, their average.
        let src = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        assert_eq!(scale_rgb(&src, 2, 2, 1, 1), [128, 128, 128]);
        let up = scale_rgb(&[10, 20, 30], 1, 1, 2, 2);
        assert_eq!(up, [10, 20, 30].repeat(4));
        assert_eq!(scale_rgb(&src, 2, 2, 2, 2), src);
        // Too little data: black, not a panic.
        assert_eq!(scale_rgb(&[1, 2], 2, 2, 1, 1), [0, 0, 0]);
    }

    #[test]
    fn zpixmap_images_become_rgb() {
        // 32 bpp, LSB first: B G R X.
        let f = PixelFormat::default();
        let data = [0x30, 0x20, 0x10, 0xff, 0x03, 0x02, 0x01, 0x00];
        assert_eq!(to_rgb(&data, 2, 1, f).unwrap(), [0x10, 0x20, 0x30, 0x01, 0x02, 0x03]);
        // MSB first: X R G B.
        let msb = PixelFormat { msb: true, ..f };
        assert_eq!(to_rgb(&[0, 0x10, 0x20, 0x30], 1, 1, msb).unwrap(), [0x10, 0x20, 0x30]);
        // 16 bpp 5-6-5, rows padded to 32 bits: white then black, 1 pixel wide, 2 rows.
        let rgb565 = PixelFormat {
            bits_per_pixel: 16,
            red: 0xf800,
            green: 0x07e0,
            blue: 0x001f,
            ..f
        };
        let d = [0xff, 0xff, 0, 0, 0, 0, 0, 0];
        assert_eq!(to_rgb(&d, 1, 2, rgb565).unwrap(), [255, 255, 255, 0, 0, 0]);
        assert_eq!(to_rgb(&d[..4], 1, 2, rgb565), None, "short data");
        assert_eq!(to_rgb(&d, 1, 1, PixelFormat { bits_per_pixel: 8, ..f }), None);
    }

    #[test]
    fn pictures_encode() {
        let rgb: Vec<u8> = (0..4 * 2 * 3).map(|i| (i * 10) as u8).collect();
        let b = bmp24(4, 2, &rgb);
        assert!(b.starts_with(b"BM"));
        assert_eq!(b.len(), 54 + 12 * 2);
        // The bottom row comes first, BGR.
        assert_eq!(&b[54..57], &[rgb[14], rgb[13], rgb[12]]);
        let p = still(4, 2, &rgb);
        assert!(p.starts_with(b"\x89PNG"));
        assert!(png_332(4, 2, &rgb).unwrap().starts_with(b"\x89PNG"));
        let idx = rgb_to_palette(&[255, 0, 0, 0, 0, 0, 250, 250, 250]);
        assert_eq!(idx, [2, 0, 1]);
    }

    #[test]
    fn noisy_full_size_stills_still_fit_a_frame() {
        let mut seed = 7u32;
        let rgb: Vec<u8> = (0..MAX_W * MAX_H * 3)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (seed >> 16) as u8
            })
            .collect();
        let p = still(MAX_W, MAX_H, &rgb);
        assert!(p.len() <= STILL_MAX, "{}", p.len());
    }

    #[test]
    fn pointer_input_maps_onto_the_window() {
        // A 640×360 picture of a 1280×720 window at (100, 50) on the root.
        let ev = |action, x, y, button| LiveEvent::Pointer { action, x, y, button };
        let got = map_input(
            &[
                ev(PointerAction::Move, 0.0, 0.0, None),
                ev(PointerAction::Down, 1.0, 1.0, None),
                ev(PointerAction::Up, 0.5, 0.5, Some(2)),
            ],
            (640, 360),
            (100, 50),
            (1280, 720),
        );
        assert_eq!(
            got,
            [
                XIn::Motion(100, 50),
                XIn::Motion(100 + 639 * 2, 50 + 359 * 2),
                XIn::Button(1, true),
                XIn::Motion(100 + 320 * 2, 50 + 180 * 2),
                XIn::Button(3, false),
            ]
        );
        assert_eq!(
            [None, Some(0), Some(1), Some(2), Some(3), Some(4)].map(x_button),
            [1, 1, 2, 3, 8, 9]
        );
    }

    #[test]
    fn scrolls_are_wheel_clicks() {
        let got = map_input(
            &[LiveEvent::Scroll {
                x: 0.0,
                y: 0.0,
                dx: 10.0,
                dy: -120.0,
            }],
            (10, 10),
            (0, 0),
            (10, 10),
        );
        let b = |n, d| XIn::Button(n, d);
        assert_eq!(
            got,
            [
                XIn::Motion(0, 0),
                b(4, true),
                b(4, false),
                b(4, true),
                b(4, false),
                b(7, true),
                b(7, false)
            ]
        );
        let huge = map_input(
            &[LiveEvent::Scroll {
                x: 0.0,
                y: 0.0,
                dx: 0.0,
                dy: 1e6,
            }],
            (10, 10),
            (0, 0),
            (10, 10),
        );
        assert_eq!(huge.len(), 1 + 2 * MAX_CLICKS as usize);
    }

    #[test]
    fn keys_and_text_become_keysyms() {
        assert_eq!(keysym_for("a"), Some(0x61));
        assert_eq!(keysym_for("A"), Some(0x41));
        assert_eq!(keysym_for("Enter"), Some(0xff0d));
        assert_eq!(keysym_for("ArrowLeft"), Some(0xff51));
        assert_eq!(keysym_for("F1"), Some(0xffbe));
        assert_eq!(keysym_for("F12"), Some(0xffc9));
        assert_eq!(keysym_for("é"), Some(0xe9));
        assert_eq!(keysym_for("€"), Some(0x0100_20ac));
        for none in ["Unidentified", "Dead", "F0", "F25", "MediaPlay"] {
            assert_eq!(keysym_for(none), None, "{none}");
        }
        let got = map_input(
            &[
                LiveEvent::Key {
                    down: true,
                    key: "Shift".into(),
                },
                LiveEvent::Text("a\n".into()),
                LiveEvent::Key {
                    down: false,
                    key: "Unidentified".into(),
                },
            ],
            (1, 1),
            (0, 0),
            (1, 1),
        );
        assert_eq!(
            got,
            [
                XIn::Key(SHIFT_L, true),
                XIn::Key(0x61, true),
                XIn::Key(0x61, false),
                XIn::Key(0xff0d, true),
                XIn::Key(0xff0d, false),
            ]
        );
    }

    #[test]
    fn keycodes_come_from_the_keyboard_mapping() {
        // Keycodes 8.., two columns: 8 = a/A, 9 = 1/!, 10 = Return, 11 = B only.
        let syms = [0x61, 0x41, 0x31, 0x21, 0xff0d, 0, 0x42, 0];
        assert_eq!(keycode_for(0x61, 8, 2, &syms), Some((8, false)));
        assert_eq!(keycode_for(0x41, 8, 2, &syms), Some((8, true)));
        assert_eq!(keycode_for(0x21, 8, 2, &syms), Some((9, true)));
        assert_eq!(keycode_for(0xff0d, 8, 2, &syms), Some((10, false)));
        assert_eq!(keycode_for(0x62, 8, 2, &syms), Some((11, false)), "b from a B-only key");
        assert_eq!(keycode_for(0x42, 8, 2, &syms), Some((11, false)));
        assert_eq!(keycode_for(0x20ac, 8, 2, &syms), None);
        assert_eq!(keycode_for(0x61, 8, 0, &syms), None);
    }

    #[test]
    fn the_desk_decides_what_is_offered_and_why_not() {
        let d = |x: Option<&str>, w: Option<&str>| Desk::from_env(x, w);
        assert_eq!(d(Some(":0"), None).x11.as_deref(), Some(":0"));
        assert_eq!(
            d(Some(" "), Some("")),
            Desk {
                x11: None,
                wayland: false
            }
        );
        assert_eq!(
            unavailable_reasons(&d(Some(":0"), None), true, false, None),
            Vec::<String>::new()
        );
        assert_eq!(
            unavailable_reasons(&d(None, Some("wayland-0")), true, true, None),
            [WAYLAND_ONLY]
        );
        assert_eq!(
            unavailable_reasons(&d(Some(":1"), Some("wayland-0")), true, false, None),
            [WAYLAND_PARTIAL]
        );
        assert_eq!(unavailable_reasons(&d(None, None), true, false, None), [NO_DISPLAY]);
        assert_eq!(
            unavailable_reasons(&d(None, None), true, true, None),
            Vec::<String>::new()
        );
        assert_eq!(unavailable_reasons(&d(Some(":0"), None), false, true, None), [NOT_HERE]);
        // With the portal: ready says nothing, missing says why.
        let wl = d(None, Some("wayland-0"));
        assert_eq!(
            unavailable_reasons(&wl, true, false, Some(Ok(()))),
            Vec::<String>::new()
        );
        assert_eq!(
            unavailable_reasons(&d(Some(":1"), Some("wayland-0")), true, false, Some(Ok(()))),
            Vec::<String>::new()
        );
        let no = crate::live_wayland::NO_PORTAL;
        assert_eq!(unavailable_reasons(&wl, true, false, Some(Err(no))), [no]);
        assert_eq!(
            unavailable_reasons(&d(None, None), true, false, Some(Ok(()))),
            [NO_DISPLAY]
        );
        // XDG_SESSION_TYPE alone is enough to know it is Wayland.
        assert!(Desk::from_session(Some(":0"), None, Some("wayland")).wayland);
        assert!(!Desk::from_session(Some(":0"), None, Some("x11")).wayland);
        for s in [WAYLAND_ONLY, WAYLAND_PARTIAL, NO_DISPLAY, NOT_HERE] {
            assert_eq!(
                s.matches(". ").count() + s.matches(".\n").count(),
                0,
                "one sentence: {s}"
            );
            assert!(s.ends_with('.'));
        }
    }

    // Linux only: elsewhere the reason is `NOT_HERE`, whatever the desktop.
    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_only_lists_nothing_and_says_why() {
        let ws = WindowShare::new(Desk::from_env(None, Some("wayland-0")), None);
        assert_eq!(ws.sources(), vec![]);
        assert_eq!(ws.unavailable(), [WAYLAND_ONLY]);
    }

    // Linux only: elsewhere the reason is `NOT_HERE`, whatever the desktop.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_picker_says_why_windows_are_missing() {
        let p = crate::live_source::Plugged::new(
            Box::new(WindowShare::new(Desk::from_env(None, Some("wayland-0")), None)),
            "builtin",
        )
        .unwrap();
        let opts = crate::live::LiveOptions {
            windows: true,
            devices: false,
            ..crate::live::LiveOptions::from_env()
        };
        assert!(opts.enabled(), "window share alone turns live on");
        let m = crate::live::LiveManager::with_sources(opts, crate::live_source::Sources { plugins: vec![p] });
        let v = m.sources();
        assert_eq!(v["sources"], serde_json::json!([]));
        assert_eq!(
            v["unavailable"],
            serde_json::json!([{ "plugin": PLUGIN_ID, "reason": WAYLAND_ONLY }])
        );
    }

    #[test]
    fn true_colour_video_pictures() {
        let p = crate::live_video::I420::from_rgb(2, 2, &[255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(p.y, [235, 16, 16, 16]);
        assert_eq!((p.u.len(), p.v.len()), (1, 1));
        // Short data is black, not a panic.
        assert_eq!(crate::live_video::I420::from_rgb(2, 1, &[]).y, [16, 16]);
    }

    #[test]
    fn xvfb_arguments_and_free_numbers() {
        assert_eq!(
            xvfb_args(91, 1280, 720),
            [":91", "-screen", "0", "1280x720x24", "-nolisten", "tcp", "-noreset"]
        );
        assert_eq!(free_display(90, |n| n < 93), Some(93));
        assert_eq!(free_display(90, |_| true), None);
    }

    #[test]
    fn xvfb_is_found_on_path_only_if_executable() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("Xvfb"), "").unwrap();
        std::fs::write(b.join("Xvfb"), "#!/bin/sh\n").unwrap();
        crate::platform::set_mode(b.join("Xvfb"), 0o755).unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(find_in_path("Xvfb", Some(&path)), Some(b.join("Xvfb")));
        assert_eq!(find_in_path("Xvfb", None), None);
    }

    /// A fake Xvfb (a shell script) to test the lifecycle without X: it
    /// makes no socket, so start gives up; one that exits at once is
    /// retried and then refused.
    #[test]
    fn a_virtual_display_that_never_comes_up_is_reaped() {
        let d = tempfile::tempdir().unwrap();
        let quits = d.path().join("quits");
        std::fs::write(&quits, "#!/bin/sh\nexit 1\n").unwrap();
        crate::platform::set_mode(&quits, 0o755).unwrap();
        let e = VirtualDisplay::start(&quits, 64, 64).unwrap_err();
        assert!(e.contains("stopped as it started"), "{e}");
        let missing = VirtualDisplay::start(&d.path().join("nope"), 64, 64).unwrap_err();
        assert!(missing.contains("could not start"), "{missing}");
    }

    #[test]
    fn the_last_picture_is_grabbed_once_a_frame() {
        let last = LastPicture::default();
        let n = std::cell::Cell::new(0);
        let grab = || {
            n.set(n.get() + 1);
            vec![n.get() as u8]
        };
        assert_eq!(*last.get(0, grab), [1]);
        assert_eq!(*last.get(0, || unreachable!()), [1]);
        assert_eq!(*last.get(1, grab), [2]);
    }
}
