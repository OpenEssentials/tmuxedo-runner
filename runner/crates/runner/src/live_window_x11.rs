//! The X11 side of [`super`] (Linux only): listing, grabbing and XTEST
//! input over a pure-Rust X connection (x11rb). Every call opens its own
//! connection; an open capture keeps one.

use super::*;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::composite::{self, ConnectionExt as _, Redirect};
use x11rb::protocol::xproto::{
    self, AtomEnum, ConnectionExt as _, ImageFormat, ImageOrder, InputFocus, MapState, Window,
};
use x11rb::protocol::xtest::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;
use x11rb::CURRENT_TIME;

fn connect(display: &str) -> Option<(RustConnection, Window)> {
    let (c, screen) = RustConnection::connect(Some(display)).ok()?;
    let root = c.setup().roots.get(screen)?.root;
    Some((c, root))
}

fn atom(c: &RustConnection, name: &str) -> u32 {
    c.intern_atom(false, name.as_bytes())
        .ok()
        .and_then(|k| k.reply().ok())
        .map_or(0, |r| r.atom)
}

fn prop32(c: &RustConnection, w: Window, prop: u32, ty: impl Into<u32>) -> Vec<u32> {
    c.get_property(false, w, prop, ty.into(), 0, 1024)
        .ok()
        .and_then(|k| k.reply().ok())
        .and_then(|r| r.value32().map(|v| v.collect()))
        .unwrap_or_default()
}

fn prop_bytes(c: &RustConnection, w: Window, prop: u32, ty: impl Into<u32>) -> Vec<u8> {
    c.get_property(false, w, prop, ty.into(), 0, 256)
        .ok()
        .and_then(|k| k.reply().ok())
        .map(|r| r.value)
        .unwrap_or_default()
}

/// Describe `w` (None when it is gone).
fn describe(c: &RustConnection, w: Window, atoms: &Atoms) -> Option<Win> {
    let attrs = c.get_window_attributes(w).ok()?.reply().ok()?;
    let geom = c.get_geometry(w).ok()?.reply().ok()?;
    let mut title = String::from_utf8_lossy(&prop_bytes(c, w, atoms.net_wm_name, atoms.utf8)).into_owned();
    if title.is_empty() {
        title = String::from_utf8_lossy(&prop_bytes(c, w, AtomEnum::WM_NAME.into(), AtomEnum::ANY)).into_owned();
    }
    let class = prop_bytes(c, w, AtomEnum::WM_CLASS.into(), AtomEnum::STRING);
    // "instance\0class\0": the class names the app.
    let app = class
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .nth(1)
        .map(|s| String::from_utf8_lossy(s).into_owned());
    let pid = prop32(c, w, atoms.net_wm_pid, AtomEnum::CARDINAL).first().copied();
    let types = prop32(c, w, atoms.net_wm_window_type, AtomEnum::ATOM);
    Some(Win {
        id: w,
        title,
        app,
        pid,
        width: geom.width as u32,
        height: geom.height as u32,
        viewable: attrs.map_state == MapState::VIEWABLE,
        override_redirect: attrs.override_redirect,
        skip: types.iter().any(|t| atoms.skip_types.contains(t)),
    })
}

struct Atoms {
    net_wm_name: u32,
    utf8: u32,
    net_wm_pid: u32,
    net_wm_window_type: u32,
    skip_types: Vec<u32>,
}

impl Atoms {
    fn get(c: &RustConnection) -> Atoms {
        Atoms {
            net_wm_name: atom(c, "_NET_WM_NAME"),
            utf8: atom(c, "UTF8_STRING"),
            net_wm_pid: atom(c, "_NET_WM_PID"),
            net_wm_window_type: atom(c, "_NET_WM_WINDOW_TYPE"),
            skip_types: ["_NET_WM_WINDOW_TYPE_DESKTOP", "_NET_WM_WINDOW_TYPE_DOCK"]
                .iter()
                .map(|n| atom(c, n))
                .collect(),
        }
    }
}

/// The windows to offer on `display`, each with its picture size.
pub fn list(display: &str) -> Vec<(Win, (u32, u32))> {
    let Some((c, root)) = connect(display) else {
        return vec![];
    };
    let atoms = Atoms::get(&c);
    // The window manager's stacking list; the root's children without one.
    let mut stack = prop32(&c, root, atom(&c, "_NET_CLIENT_LIST_STACKING"), AtomEnum::WINDOW);
    if stack.is_empty() {
        stack = c
            .query_tree(root)
            .ok()
            .and_then(|k| k.reply().ok())
            .map(|t| t.children)
            .unwrap_or_default();
    }
    let wins: Vec<Win> = stack.iter().filter_map(|w| describe(&c, *w, &atoms)).collect();
    pick_windows(&wins, std::process::id())
        .into_iter()
        .map(|w| {
            let size = fit(w.width, w.height, MAX_W, MAX_H);
            (w, size)
        })
        .collect()
}

pub fn screen_size(display: &str) -> Option<(u32, u32)> {
    let (c, screen) = RustConnection::connect(Some(display)).ok()?;
    let s = c.setup().roots.get(screen)?;
    Some((s.width_in_pixels as u32, s.height_in_pixels as u32))
}

/// How the server lays out a `depth`-deep image of `visual`.
fn pixel_format(c: &RustConnection, depth: u8, visual: u32) -> PixelFormat {
    let setup = c.setup();
    let mut f = PixelFormat {
        msb: setup.image_byte_order == ImageOrder::MSB_FIRST,
        ..Default::default()
    };
    if let Some(p) = setup.pixmap_formats.iter().find(|p| p.depth == depth) {
        f.bits_per_pixel = p.bits_per_pixel;
        f.scanline_pad = p.scanline_pad;
    }
    let v = setup
        .roots
        .iter()
        .flat_map(|s| &s.allowed_depths)
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual_id == visual);
    if let Some(v) = v {
        (f.red, f.green, f.blue) = (v.red_mask, v.green_mask, v.blue_mask);
    } else if depth == 16 {
        (f.red, f.green, f.blue) = (0xf800, 0x07e0, 0x001f);
    }
    f
}

/// `drawable`'s picture (`w`×`h`) as RGB, read in `visual`'s format.
fn get_rgb(c: &RustConnection, drawable: u32, w: u32, h: u32, visual: u32) -> Option<Vec<u8>> {
    let (w16, h16) = (w.min(u16::MAX as u32) as u16, h.min(u16::MAX as u32) as u16);
    if w16 == 0 || h16 == 0 {
        return None;
    }
    let img = c
        .get_image(ImageFormat::Z_PIXMAP, drawable, 0, 0, w16, h16, !0)
        .ok()?
        .reply()
        .ok()?;
    let visual = if img.visual != 0 { img.visual } else { visual };
    to_rgb(&img.data, w16 as u32, h16 as u32, pixel_format(c, img.depth, visual))
}

/// What a capture reads from.
struct Grab {
    /// The window, or the root for a screen.
    window: Window,
    root: Window,
    visual: u32,
    /// Composite is redirecting the window: read its own pixmap.
    redirected: bool,
}

impl Grab {
    fn new(c: &RustConnection, root: Window, t: Target, redirect: bool) -> Option<Grab> {
        let window = match t {
            Target::Window(w) => w,
            _ => root,
        };
        let visual = c.get_window_attributes(window).ok()?.reply().ok()?.visual;
        let composite = window != root
            && redirect
            && c.extension_information(composite::X11_EXTENSION_NAME)
                .ok()
                .flatten()
                .is_some()
            && c.composite_query_version(0, 2)
                .ok()
                .and_then(|k| k.reply().ok())
                .is_some()
            && c.composite_redirect_window(window, Redirect::AUTOMATIC)
                .ok()
                .and_then(|k| k.check().ok())
                .is_some();
        Some(Grab {
            window,
            root,
            visual,
            redirected: composite,
        })
    }

    /// The window's size now.
    fn size(&self, c: &RustConnection) -> Option<(u32, u32)> {
        let g = c.get_geometry(self.window).ok()?.reply().ok()?;
        Some((g.width as u32, g.height as u32))
    }

    /// The picture now, and its size.
    fn rgb(&self, c: &RustConnection) -> Option<(Vec<u8>, u32, u32)> {
        let (w, h) = self.size(c)?;
        if self.redirected {
            if let Ok(p) = c.generate_id() {
                let named = c
                    .composite_name_window_pixmap(self.window, p)
                    .ok()
                    .and_then(|k| k.check().ok())
                    .is_some();
                if named {
                    let got = get_rgb(c, p, w, h, self.visual);
                    let _ = c.free_pixmap(p);
                    if let Some(rgb) = got {
                        return Some((rgb, w, h));
                    }
                }
            }
        }
        Some((get_rgb(c, self.window, w, h, self.visual)?, w, h))
    }

    /// The window's top-left on the root.
    fn origin(&self, c: &RustConnection) -> (i32, i32) {
        if self.window == self.root {
            return (0, 0);
        }
        c.translate_coordinates(self.window, self.root, 0, 0)
            .ok()
            .and_then(|k| k.reply().ok())
            .map_or((0, 0), |r| (r.dst_x as i32, r.dst_y as i32))
    }

    fn unredirect(&self, c: &RustConnection) {
        if self.redirected {
            let _ = c.composite_unredirect_window(self.window, Redirect::AUTOMATIC);
            let _ = c.flush();
        }
    }
}

/// A thumbnail of `t` on `display` (a BMP), without redirecting anything.
pub fn thumbnail(display: &str, t: Target) -> Option<Vec<u8>> {
    let (c, root) = connect(display)?;
    let g = Grab::new(&c, root, t, false)?;
    let (rgb, w, h) = g.rgb(&c)?;
    let (tw, th) = fit(w, h, THUMB_W, THUMB_H);
    Some(bmp24(tw, th, &scale_rgb(&rgb, w, h, tw, th)))
}

/// Start capturing `t` on `display`.
pub fn open(display: &str, t: Target) -> Option<Box<dyn Capture>> {
    let (c, root) = connect(display)?;
    let grab = Grab::new(&c, root, t, true)?;
    let (w, h) = grab.size(&c)?;
    let xtest = c
        .extension_information(xtest::X11_EXTENSION_NAME)
        .ok()
        .flatten()
        .is_some()
        && c.xtest_get_version(2, 2).ok().and_then(|k| k.reply().ok()).is_some();
    Some(Box::new(X11Capture {
        size: fit(w, h, MAX_W, MAX_H),
        conn: c,
        grab,
        last: LastPicture::default(),
        xtest,
        keymap: None,
        held: vec![],
        focused: false,
    }))
}

struct X11Capture {
    conn: RustConnection,
    grab: Grab,
    /// The picture size (fixed at open: a resized window is scaled to it).
    size: (u32, u32),
    last: LastPicture,
    xtest: bool,
    /// (min keycode, keysyms per keycode, keysyms), read on the first key.
    keymap: Option<(u8, u8, Vec<u32>)>,
    /// Buttons and keycodes held down, let go on release.
    held: Vec<XIn>,
    focused: bool,
}

impl X11Capture {
    fn picture(&self, frame: u64) -> Arc<Vec<u8>> {
        let (w, h) = self.size;
        self.last.get(frame, || match self.grab.rgb(&self.conn) {
            Some((rgb, sw, sh)) => scale_rgb(&rgb, sw, sh, w, h),
            // Gone or unreadable: black.
            None => vec![0; (w * h * 3) as usize],
        })
    }

    fn keymap(&mut self) -> Option<&(u8, u8, Vec<u32>)> {
        if self.keymap.is_none() {
            let s = self.conn.setup();
            let (min, max) = (s.min_keycode, s.max_keycode);
            let r = self.conn.get_keyboard_mapping(min, max - min + 1).ok()?.reply().ok()?;
            self.keymap = Some((min, r.keysyms_per_keycode, r.keysyms));
        }
        self.keymap.as_ref()
    }

    fn fake(&self, type_: u8, detail: u8, (x, y): (i16, i16)) {
        let _ = self
            .conn
            .xtest_fake_input(type_, detail, CURRENT_TIME, self.grab.root, x, y, 0);
    }

    fn send(&mut self, ev: XIn) {
        match ev {
            XIn::Motion(x, y) => self.fake(xproto::MOTION_NOTIFY_EVENT, 0, (x, y)),
            XIn::Button(b, down) => {
                if down && !self.focused && self.grab.window != self.grab.root {
                    let _ = self
                        .conn
                        .set_input_focus(InputFocus::PARENT, self.grab.window, CURRENT_TIME);
                    self.focused = true;
                }
                self.fake(
                    if down {
                        xproto::BUTTON_PRESS_EVENT
                    } else {
                        xproto::BUTTON_RELEASE_EVENT
                    },
                    b,
                    (0, 0),
                );
                self.hold(XIn::Button(b, true), down);
            }
            XIn::Key(sym, down) => {
                let Some((min, per, syms)) = self.keymap() else {
                    return;
                };
                let Some((kc, shift)) = keycode_for(sym, *min, *per, syms) else {
                    return;
                };
                let shift_kc = keycode_for(SHIFT_L, *min, *per, syms).map(|(k, _)| k);
                let ty = |d: bool| {
                    if d {
                        xproto::KEY_PRESS_EVENT
                    } else {
                        xproto::KEY_RELEASE_EVENT
                    }
                };
                let shift_held = self
                    .held
                    .iter()
                    .any(|h| matches!(h, XIn::Key(k, _) if Some(*k as u8) == shift_kc));
                let wrap = shift && down && !shift_held;
                if let (true, Some(s)) = (wrap, shift_kc) {
                    self.fake(ty(true), s, (0, 0));
                }
                self.fake(ty(down), kc, (0, 0));
                if let (true, Some(s)) = (wrap, shift_kc) {
                    self.fake(ty(false), s, (0, 0));
                }
                self.hold(XIn::Key(kc as u32, true), down);
            }
        }
    }

    fn hold(&mut self, h: XIn, down: bool) {
        self.held.retain(|x| *x != h);
        if down {
            self.held.push(h);
        }
    }
}

impl Capture for X11Capture {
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
        if !self.xtest {
            return;
        }
        let origin = self.grab.origin(&self.conn);
        let win = self.grab.size(&self.conn).unwrap_or(self.size);
        for ev in map_input(events, self.size, origin, win) {
            self.send(ev);
        }
        let _ = self.conn.flush();
    }
    /// Let go of anything a viewer left held down.
    fn release(&mut self) {
        for h in std::mem::take(&mut self.held) {
            match h {
                XIn::Button(b, _) => self.fake(xproto::BUTTON_RELEASE_EVENT, b, (0, 0)),
                XIn::Key(kc, _) => self.fake(xproto::KEY_RELEASE_EVENT, kc as u8, (0, 0)),
                XIn::Motion(..) => {}
            }
        }
        self.focused = false;
        let _ = self.conn.flush();
    }
}

impl Drop for X11Capture {
    fn drop(&mut self) {
        self.release();
        self.grab.unredirect(&self.conn);
    }
}
