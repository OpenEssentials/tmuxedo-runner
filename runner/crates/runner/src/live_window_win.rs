//! The Windows side of [`super`] (docs/design/live-view.md §4): share one
//! top-level window or the whole (primary) screen of the desktop the runner
//! runs on.
//!
//! - **Windows** are listed with `EnumWindows` (top of the Z order first)
//!   the way the task switcher lists them: visible, not cloaked, not
//!   minimised, not a tool window, not owned (unless marked as an app
//!   window), never tmuxedo's own (by pid, program or title), grouped by
//!   program, each with a small thumbnail (`PrintWindow`).
//! - **Capture** is Windows.Graphics.Capture (Windows 10 1903 and later):
//!   a free-threaded frame pool on a Direct3D 11 device, so a covered window
//!   still shows. The system draws its capture border round a window while
//!   it is shared; that border is the on-screen sign and is left on.
//! - **Input** goes in through `SendInput`, with these rules on top of the
//!   host's (input only while someone holds control): a pointer event is
//!   sent only where the point lands on the shared window (or a window it
//!   owns, such as its dialogs), keys only while the shared window is in
//!   front, and the Windows key never in a window share (it opens the
//!   Start menu, outside the window). A first click on a covered window
//!   brings it to the front.
//!
//! Everything in this file is plain Rust and tested on every platform; the
//! system calls are in `live_window_win_sys.rs` (Windows only).

use super::{fit, pick_windows, Win, MAX_H, MAX_W};
use tmuxedo_protocol::live::{self as wire, LiveEvent, PointerAction};

/// A window's source id prefix (then the window handle in hex).
pub const SOURCE_PREFIX: &str = "window:win-";

/// The runner has no desktop (it runs as a service, or in session 0).
pub const NO_DESKTOP: &str =
    "This runner has no desktop to share: it runs in the background as a service. Start it from the tmuxedo app to share windows.";
/// Windows too old for Graphics.Capture.
pub const OLD_WINDOWS: &str = "Window share needs Windows 10 version 1903 or later.";

/// Why windows cannot be shared here, a sentence each.
pub fn reasons(interactive: bool, supported: bool) -> Vec<String> {
    if !interactive {
        vec![NO_DESKTOP.into()]
    } else if !supported {
        vec![OLD_WINDOWS.into()]
    } else {
        vec![]
    }
}

/// What a Windows source id points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinTarget {
    /// A top-level window, by handle (window handles fit 32 bits on 64-bit
    /// Windows too, so 32-bit programs can share them).
    Window(u32),
    /// The primary screen.
    Screen,
}

pub fn source_id(hwnd: u32) -> String {
    format!("{SOURCE_PREFIX}{hwnd:x}")
}

pub fn parse_source(id: &str) -> Option<u32> {
    let hex = id.strip_prefix(SOURCE_PREFIX)?;
    if hex.is_empty() || hex.len() > 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok().filter(|n| *n != 0)
}

// ── what is listed ───────────────────────────────────────────────────────

/// A top-level window as `EnumWindows` and friends describe it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RawWin {
    pub hwnd: u32,
    pub title: String,
    /// The window class.
    pub class: String,
    /// The program's file name (`firefox.exe`).
    pub exe: Option<String>,
    pub pid: u32,
    pub visible: bool,
    /// Hidden by the system (another virtual desktop, a suspended app).
    pub cloaked: bool,
    pub minimized: bool,
    /// `WS_EX_TOOLWINDOW`.
    pub tool: bool,
    /// `WS_EX_APPWINDOW`: listed even when owned or a tool window.
    pub app_window: bool,
    /// `WS_EX_NOACTIVATE`.
    pub no_activate: bool,
    /// Has an owner window (dialogs, palettes).
    pub owned: bool,
    pub width: u32,
    pub height: u32,
}

/// The desktop, the taskbar and the like.
const SHELL_CLASSES: &[&str] = &["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"];

/// The program's name without `.exe`.
pub fn program(exe: &str) -> String {
    let name = exe.rsplit(['\\', '/']).next().unwrap_or(exe);
    match name.len().checked_sub(4) {
        Some(n) if name.is_char_boundary(n) && name[n..].eq_ignore_ascii_case(".exe") => name[..n].to_string(),
        _ => name.to_string(),
    }
}

/// Is this program one of tmuxedo's (the app, the runner, the helper)?
pub fn own_program(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("tmuxedo")
}

/// As the shared listing ([`super::pick_windows`]) sees it.
pub fn to_win(r: &RawWin) -> Win {
    let app = r.exe.as_deref().map(program).filter(|a| !a.is_empty());
    let alt_tab = r.app_window || !(r.tool || r.owned || r.no_activate);
    let own = app.as_deref().is_some_and(own_program);
    Win {
        id: r.hwnd,
        title: r.title.clone(),
        pid: Some(r.pid).filter(|p| *p != 0),
        width: r.width,
        height: r.height,
        viewable: r.visible && !r.cloaked && !r.minimized,
        override_redirect: false,
        skip: !alt_tab || own || r.title.trim().is_empty() || SHELL_CLASSES.contains(&r.class.as_str()),
        app,
    }
}

/// The windows to offer from `EnumWindows`' order (top first): the shared
/// rules of [`super::pick_windows`] over [`to_win`].
pub fn pick(top_first: &[RawWin], own_pid: u32) -> Vec<(Win, (u32, u32))> {
    let stack: Vec<Win> = top_first.iter().rev().map(to_win).collect();
    pick_windows(&stack, own_pid)
        .into_iter()
        .map(|w| {
            let size = fit(w.width, w.height, MAX_W, MAX_H);
            (w, size)
        })
        .collect()
}

// ── pictures ─────────────────────────────────────────────────────────────

/// A mapped BGRA texture (`pitch` bytes a row) as packed RGB, `w`×`h`.
/// None when the data is too short.
pub fn bgra_to_rgb(data: &[u8], pitch: usize, w: u32, h: u32) -> Option<Vec<u8>> {
    let (w, h) = (w as usize, h as usize);
    if pitch < w * 4 || (h > 0 && data.len() < pitch * (h - 1) + w * 4) {
        return None;
    }
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for p in data[y * pitch..y * pitch + w * 4].chunks_exact(4) {
            out.extend_from_slice(&[p[2], p[1], p[0]]);
        }
    }
    Some(out)
}

// ── input ────────────────────────────────────────────────────────────────

/// A rectangle in physical screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// One `SendInput` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WIn {
    /// Move to `abs` (0..=65535 over the virtual desktop), the physical
    /// point `at`.
    Move { abs: (i32, i32), at: (i32, i32) },
    /// 0 left, 1 middle, 2 right, 3 back (X1), 4 forward (X2).
    Button(u8, bool),
    /// Wheel `delta` (120 a click; up or right is positive).
    Wheel { delta: i32, horizontal: bool },
    /// A virtual key.
    Key(u16, bool),
    /// One UTF-16 unit typed as itself (`KEYEVENTF_UNICODE`).
    Char(u16, bool),
}

impl WIn {
    pub fn is_pointer(&self) -> bool {
        matches!(self, WIn::Move { .. } | WIn::Button(..) | WIn::Wheel { .. })
    }
}

/// A wheel click.
pub const WHEEL_DELTA: i32 = 120;

pub const VK_BACK: u16 = 0x08;
pub const VK_TAB: u16 = 0x09;
pub const VK_RETURN: u16 = 0x0d;
pub const VK_LWIN: u16 = 0x5b;

/// The virtual key of a DOM `KeyboardEvent.key` that is not a character,
/// or None (characters are typed as themselves; dead keys, media keys and
/// "Unidentified" are not sent).
pub fn vk_for(key: &str) -> Option<u16> {
    Some(match key {
        "Enter" => VK_RETURN,
        "Tab" => VK_TAB,
        "Backspace" => VK_BACK,
        "Escape" => 0x1b,
        "Delete" => 0x2e,
        "Insert" => 0x2d,
        "Home" => 0x24,
        "End" => 0x23,
        "PageUp" => 0x21,
        "PageDown" => 0x22,
        "ArrowLeft" => 0x25,
        "ArrowUp" => 0x26,
        "ArrowRight" => 0x27,
        "ArrowDown" => 0x28,
        "Shift" => 0x10,
        "Control" => 0x11,
        "Alt" => 0x12,
        "Meta" | "OS" => VK_LWIN,
        "CapsLock" => 0x14,
        "ContextMenu" => 0x5d,
        "PrintScreen" => 0x2c,
        "Pause" => 0x13,
        "ScrollLock" => 0x91,
        "NumLock" => 0x90,
        "AltGraph" => 0xa5,
        _ => {
            let n: u16 = key.strip_prefix('F')?.parse().ok()?;
            if !(1..=24).contains(&n) {
                return None;
            }
            0x70 + n - 1
        }
    })
}

/// Keys sent with `KEYEVENTF_EXTENDEDKEY` (the navigation block, the
/// right-hand modifiers, the Windows and menu keys, Num Lock).
pub fn extended(vk: u16) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2d | 0x2e | 0x5b | 0x5c | 0x5d | 0x90 | 0xa3 | 0xa5)
}

/// One character typed: Enter, Tab and Backspace as their keys, anything
/// else as its UTF-16 units.
pub fn type_char(c: char, down: bool, out: &mut Vec<WIn>) {
    match c {
        '\n' | '\r' => out.push(WIn::Key(VK_RETURN, down)),
        '\t' => out.push(WIn::Key(VK_TAB, down)),
        '\u{8}' => out.push(WIn::Key(VK_BACK, down)),
        _ => {
            let mut b = [0u16; 2];
            for u in c.encode_utf16(&mut b) {
                out.push(WIn::Char(*u, down));
            }
        }
    }
}

/// A point normalised over the `pic` picture, on the window at `win`
/// (physical pixels), kept inside it.
pub fn point_on(x: f64, y: f64, pic: (u32, u32), win: Rect) -> (i32, i32) {
    let (px, py) = wire::to_pixel(x, y, pic.0, pic.1);
    let sx = (px as u64 * win.w as u64 / pic.0.max(1) as u64) as i64;
    let sy = (py as u64 * win.h as u64 / pic.1.max(1) as u64) as i64;
    let cx = (win.x as i64 + sx).clamp(win.x as i64, win.x as i64 + win.w.max(1) as i64 - 1);
    let cy = (win.y as i64 + sy).clamp(win.y as i64, win.y as i64 + win.h.max(1) as i64 - 1);
    (cx as i32, cy as i32)
}

/// A physical point as `SendInput`'s absolute coordinates over the virtual
/// desktop `virt` (0..=65535 each way).
pub fn absolute((x, y): (i32, i32), virt: Rect) -> (i32, i32) {
    let f = |v: i32, o: i32, n: u32| -> i32 {
        let span = (n.max(2) - 1) as i64;
        (((v as i64 - o as i64) * 65535 + span / 2) / span).clamp(0, 65535) as i32
    };
    (f(x, virt.x, virt.w), f(y, virt.y, virt.h))
}

/// Wheel clicks for a scroll of `d` pixels, as a signed delta.
fn wheel(d: f64, up_positive: bool) -> i32 {
    let n = super::scroll_clicks(d) as i32 * WHEEL_DELTA;
    let pos = (d > 0.0) == up_positive;
    if pos {
        n
    } else {
        -n
    }
}

/// Input from a viewer (normalised over the `pic` picture) as `SendInput`
/// events for the window at `win` on the virtual desktop `virt`. In a window
/// share (`screen` false) the Windows key is left out.
pub fn map_input(events: &[LiveEvent], pic: (u32, u32), win: Rect, virt: Rect, screen: bool) -> Vec<WIn> {
    let at = |x: f64, y: f64| {
        let p = point_on(x, y, pic, win);
        WIn::Move {
            abs: absolute(p, virt),
            at: p,
        }
    };
    let mut out = vec![];
    for e in events {
        match e {
            LiveEvent::Pointer { action, x, y, button } => {
                out.push(at(*x, *y));
                let b = button.unwrap_or(0).min(4);
                match action {
                    PointerAction::Down => out.push(WIn::Button(b, true)),
                    PointerAction::Up => out.push(WIn::Button(b, false)),
                    PointerAction::Move => {}
                }
            }
            LiveEvent::Scroll { x, y, dx, dy } => {
                out.push(at(*x, *y));
                // DOM: positive dy scrolls down (a negative wheel), positive dx right.
                if *dy != 0.0 {
                    out.push(WIn::Wheel {
                        delta: wheel(*dy, false),
                        horizontal: false,
                    });
                }
                if *dx != 0.0 {
                    out.push(WIn::Wheel {
                        delta: wheel(*dx, true),
                        horizontal: true,
                    });
                }
            }
            LiveEvent::Key { down, key } => {
                let mut chars = key.chars();
                if let (Some(c), None) = (chars.next(), chars.clone().next()) {
                    type_char(c, *down, &mut out);
                } else if let Some(vk) = vk_for(key) {
                    if screen || vk != VK_LWIN {
                        out.push(WIn::Key(vk, *down));
                    }
                }
            }
            LiveEvent::Text(t) => {
                for c in t.chars() {
                    type_char(c, true, &mut out);
                    type_char(c, false, &mut out);
                }
            }
        }
    }
    out
}

/// May a pointer event go where it lands? On the whole screen, yes; in a
/// window share only onto the shared window or one it owns (`hit_root` is
/// the root owner of the window under the point, `target_root` the shared
/// window's).
pub fn pointer_allowed(screen: bool, hit_root: u32, target_root: u32) -> bool {
    screen || (hit_root != 0 && hit_root == target_root)
}

/// May keys be sent? On the whole screen, yes; in a window share only while
/// the shared window (or one it owns) is in front.
pub fn keys_allowed(screen: bool, front_root: u32, target_root: u32) -> bool {
    screen || (front_root != 0 && front_root == target_root)
}

/// Native calls (Windows only; elsewhere nothing is listed or opened).
#[cfg(windows)]
#[path = "live_window_win_sys.rs"]
mod sys;

#[cfg(not(windows))]
mod sys {
    use super::{Win, WinTarget};
    use crate::live_source::Capture;
    pub fn list(_own_pid: u32) -> Vec<(Win, (u32, u32))> {
        vec![]
    }
    pub fn screen_size() -> Option<(u32, u32)> {
        None
    }
    pub fn thumbnail(_: WinTarget) -> Option<Vec<u8>> {
        None
    }
    pub fn open(_: WinTarget) -> Option<Box<dyn Capture>> {
        None
    }
    /// (an interactive desktop, Graphics.Capture supported)
    pub fn status() -> (bool, bool) {
        (false, false)
    }
}

pub use sys::{list, open, screen_size, status, thumbnail};

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(hwnd: u32, exe: &str, title: &str) -> RawWin {
        RawWin {
            hwnd,
            title: title.into(),
            class: "AppWindow".into(),
            exe: (!exe.is_empty()).then(|| format!("C:\\Program Files\\{exe}")),
            pid: 2000 + hwnd,
            visible: true,
            width: 800,
            height: 600,
            ..Default::default()
        }
    }

    #[test]
    fn source_ids_round_trip_and_pass_the_wire_rules() {
        let id = source_id(0x0003_04a2);
        assert_eq!(id, "window:win-304a2");
        assert!(wire::valid_source_id(&id));
        assert_eq!(parse_source(&id), Some(0x304a2));
        for bad in [
            "window:win-",
            "window:win-0",
            "window:win-xyz",
            "window:win-123456789",
            "window:x11-1",
        ] {
            assert_eq!(parse_source(bad), None, "{bad}");
        }
    }

    #[test]
    fn program_names_drop_the_folder_and_exe() {
        assert_eq!(program("C:\\Windows\\notepad.exe"), "notepad");
        assert_eq!(program("C:/x/Code.EXE"), "Code");
        assert_eq!(program("helper"), "helper");
        assert_eq!(program("é.exe"), "é");
        assert!(own_program("tmuxedo-windows"));
        assert!(own_program("TMUXEDO-runner"));
        assert!(!own_program("notepad"));
    }

    #[test]
    fn windows_are_listed_like_the_task_switcher_top_first_grouped_by_program() {
        let me = 4242;
        let mut hidden = raw(1, "notepad.exe", "hidden");
        hidden.visible = false;
        let mut cloaked = raw(2, "calc.exe", "Calculator");
        cloaked.cloaked = true;
        let mut minimized = raw(3, "mspaint.exe", "Paint");
        minimized.minimized = true;
        let mut tool = raw(4, "code.exe", "palette");
        tool.tool = true;
        let mut dialog = raw(5, "code.exe", "Save As");
        dialog.owned = true;
        let mut owned_app = raw(6, "chat.exe", "Chat");
        owned_app.owned = true;
        owned_app.app_window = true;
        let mut taskbar = raw(7, "explorer.exe", "taskbar");
        taskbar.class = "Shell_TrayWnd".into();
        let untitled = raw(8, "svc.exe", " ");
        let ours_app = raw(9, "tmuxedo-windows.exe", "Dashboard");
        let ours_title = raw(10, "firefox.exe", "Machines — tmuxedo");
        let mut ours_pid = raw(11, "cmd.exe", "shell");
        ours_pid.pid = me;
        // EnumWindows order: top first.
        let top_first = vec![
            raw(20, "firefox.exe", "search"),
            hidden,
            cloaked,
            minimized,
            tool,
            dialog,
            owned_app,
            taskbar,
            untitled,
            ours_app,
            ours_title,
            ours_pid,
            raw(21, "code.exe", "main.rs"),
            raw(22, "firefox.exe", "docs"),
        ];
        let got = pick(&top_first, me);
        let ids: Vec<u32> = got.iter().map(|(w, _)| w.id).collect();
        // Firefox (front window first, both of its windows), then Chat, then Code.
        assert_eq!(ids, [20, 22, 6, 21]);
        assert_eq!(got[0].0.app.as_deref(), Some("firefox"));
        assert_eq!(got[0].0.pid, Some(2020));
        assert_eq!(got[0].1, (800, 600));
    }

    #[test]
    fn big_windows_list_at_the_largest_picture() {
        let mut w = raw(1, "game.exe", "Game");
        (w.width, w.height) = (3840, 2160);
        assert_eq!(pick(&[w], 1)[0].1, (1280, 720));
    }

    #[test]
    fn listed_windows_pass_the_host_rules() {
        let w = to_win(&raw(0x10_0a, "notepad.exe", "notes.txt"));
        let mut s = super::super::info_for(&w, 640, 480);
        s.id = source_id(w.id);
        let p = crate::live_source::Plugged::new(
            Box::new(super::super::WindowShare::new(
                super::super::Desk::from_env(None, None),
                None,
            )),
            "builtin",
        )
        .unwrap();
        assert_eq!(p.refuse(&s, std::process::id()), None);
        let own = to_win(&raw(3, "tmuxedo.exe", "x"));
        let s = super::super::info_for(&own, 640, 480);
        assert!(
            p.refuse(&s, std::process::id()).is_some(),
            "the program name tmuxedo is refused by the host too"
        );
    }

    #[test]
    fn reasons_say_why_nothing_is_offered() {
        assert_eq!(reasons(true, true), Vec::<String>::new());
        assert_eq!(reasons(false, true), vec![NO_DESKTOP.to_string()]);
        assert_eq!(reasons(false, false), vec![NO_DESKTOP.to_string()]);
        assert_eq!(reasons(true, false), vec![OLD_WINDOWS.to_string()]);
    }

    #[test]
    fn bgra_rows_become_rgb_skipping_the_pitch_padding() {
        // 2×2, pitch 12 (4 bytes of padding a row).
        let data = [
            1, 2, 3, 255, 4, 5, 6, 255, 9, 9, 9, 9, //
            7, 8, 9, 255, 10, 11, 12, 255,
        ];
        assert_eq!(
            bgra_to_rgb(&data, 12, 2, 2).unwrap(),
            [3, 2, 1, 6, 5, 4, 9, 8, 7, 12, 11, 10]
        );
        assert_eq!(bgra_to_rgb(&data[..19], 12, 2, 2), None);
        assert_eq!(bgra_to_rgb(&data, 4, 2, 2), None, "a pitch shorter than a row");
        assert_eq!(bgra_to_rgb(&[], 0, 0, 0).unwrap(), Vec::<u8>::new());
    }

    const WIN: Rect = Rect {
        x: 100,
        y: 50,
        w: 1000,
        h: 500,
    };
    const VIRT: Rect = Rect {
        x: -1920,
        y: 0,
        w: 3840,
        h: 1080,
    };

    #[test]
    fn points_land_on_the_window_and_stay_inside_it() {
        let pic = (500, 250);
        assert_eq!(point_on(0.0, 0.0, pic, WIN), (100, 50));
        assert_eq!(point_on(0.5, 0.5, pic, WIN), (600, 300));
        assert_eq!(point_on(1.0, 1.0, pic, WIN), (1098, 548));
        // Out of range (a drag past the edge): clamped to the window.
        assert_eq!(point_on(-3.0, 9.0, pic, WIN), (100, 548));
        assert_eq!(point_on(f64::NAN, 0.0, pic, WIN).1, 50);
        // A window off the left of the primary screen.
        let left = Rect {
            x: -1900,
            y: 10,
            w: 200,
            h: 100,
        };
        assert_eq!(point_on(0.0, 0.0, (200, 100), left), (-1900, 10));
    }

    #[test]
    fn absolute_coordinates_span_the_virtual_desktop() {
        assert_eq!(absolute((-1920, 0), VIRT), (0, 0));
        assert_eq!(absolute((1919, 1079), VIRT), (65535, 65535));
        assert_eq!(absolute((0, 540), VIRT).0, 32776);
        // Off the desktop: clamped.
        assert_eq!(absolute((-5000, 5000), VIRT), (0, 65535));
        // A degenerate desktop does not divide by zero.
        assert_eq!(absolute((0, 0), Rect::default()), (0, 0));
    }

    #[test]
    fn pointer_input_moves_then_clicks() {
        let ev = [
            LiveEvent::Pointer {
                action: PointerAction::Down,
                x: 0.5,
                y: 0.5,
                button: None,
            },
            LiveEvent::Pointer {
                action: PointerAction::Up,
                x: 0.5,
                y: 0.5,
                button: Some(2),
            },
            LiveEvent::Pointer {
                action: PointerAction::Down,
                x: 0.0,
                y: 0.0,
                button: Some(9),
            },
        ];
        let got = map_input(&ev, (500, 250), WIN, VIRT, false);
        let mv = WIn::Move {
            abs: absolute((600, 300), VIRT),
            at: (600, 300),
        };
        assert_eq!(got[0], mv);
        assert_eq!(got[1], WIn::Button(0, true));
        assert_eq!(got[2], mv);
        assert_eq!(got[3], WIn::Button(2, false));
        // An unknown button is clamped to forward (X2), never something else.
        assert_eq!(got[5], WIn::Button(4, true));
        assert!(got.iter().all(|e| e.is_pointer()));
    }

    #[test]
    fn scrolls_are_wheel_deltas() {
        let ev = [LiveEvent::Scroll {
            x: 0.1,
            y: 0.1,
            dx: -50.0,
            dy: 120.0,
        }];
        let got = map_input(&ev, (500, 250), WIN, VIRT, false);
        assert!(matches!(got[0], WIn::Move { .. }));
        // Down two clicks is a negative wheel; left one click a negative horizontal one.
        assert_eq!(
            got[1..],
            [
                WIn::Wheel {
                    delta: -240,
                    horizontal: false
                },
                WIn::Wheel {
                    delta: -120,
                    horizontal: true
                }
            ]
        );
        let up = map_input(
            &[LiveEvent::Scroll {
                x: 0.0,
                y: 0.0,
                dx: 0.0,
                dy: -9999.0,
            }],
            (500, 250),
            WIN,
            VIRT,
            false,
        );
        assert_eq!(
            up[1..],
            [WIn::Wheel {
                delta: 1200,
                horizontal: false
            }]
        );
    }

    #[test]
    fn keys_become_virtual_keys_and_characters_unicode() {
        let key = |k: &str, down: bool| LiveEvent::Key { down, key: k.into() };
        let got = map_input(
            &[
                key("a", true),
                key("a", false),
                key("Enter", true),
                key("F12", true),
                key("ArrowLeft", false),
                key("Meta", true),
                key("Dead", true),
                key("F25", true),
                LiveEvent::Text("é\n😀".into()),
            ],
            (1, 1),
            WIN,
            VIRT,
            false,
        );
        assert_eq!(
            got,
            [
                WIn::Char('a' as u16, true),
                WIn::Char('a' as u16, false),
                WIn::Key(VK_RETURN, true),
                WIn::Key(0x7b, true),
                WIn::Key(0x25, false),
                // No Windows key in a window share; no dead keys, no F25.
                WIn::Char(0xe9, true),
                WIn::Char(0xe9, false),
                WIn::Key(VK_RETURN, true),
                WIn::Key(VK_RETURN, false),
                WIn::Char(0xd83d, true),
                WIn::Char(0xde00, true),
                WIn::Char(0xd83d, false),
                WIn::Char(0xde00, false),
            ]
        );
        // On the whole screen the Windows key goes through.
        assert_eq!(
            map_input(&[key("Meta", true)], (1, 1), WIN, VIRT, true),
            [WIn::Key(VK_LWIN, true)]
        );
        assert!(extended(0x25) && extended(VK_LWIN) && !extended(VK_RETURN) && !extended(0x41));
        assert_eq!(vk_for("F1"), Some(0x70));
        assert_eq!(vk_for("F24"), Some(0x87));
        assert_eq!(vk_for("F0"), None);
    }

    #[test]
    fn input_reaches_only_the_shared_window() {
        // Whole screen: anywhere.
        assert!(pointer_allowed(true, 0, 7));
        assert!(keys_allowed(true, 0, 7));
        // A window share: the window or what it owns, nothing else.
        assert!(pointer_allowed(false, 7, 7));
        assert!(!pointer_allowed(false, 8, 7));
        assert!(!pointer_allowed(false, 0, 0), "no window under the point");
        assert!(keys_allowed(false, 7, 7));
        assert!(!keys_allowed(false, 8, 7));
        assert!(!keys_allowed(false, 0, 0), "nothing in front");
    }
}
