//! Window share against a real X server: runs only where `Xvfb` is
//! installed (skipped otherwise, with a note). Starts the virtual display
//! through the plugin, puts two windows on it (one claiming to be ours),
//! and checks listing, capture, XTEST input and that Xvfb stops with the
//! plugin.
#![cfg(target_os = "linux")]

use std::time::{Duration, Instant};

use tmuxedo_protocol::live::{LiveEvent, PointerAction};
use tmuxedo_runner::live_source::LiveSource;
use tmuxedo_runner::live_window::{find_in_path, Desk, WindowShare, VIRTUAL_ID};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, PropMode, WindowClass};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;

#[test]
fn window_share_on_a_virtual_display() {
    let Some(xvfb) = find_in_path("Xvfb", std::env::var_os("PATH").as_deref()) else {
        eprintln!("skipped: Xvfb is not installed");
        return;
    };
    let mut ws = WindowShare::new(Desk::from_env(None, None), Some(xvfb));
    assert_eq!(ws.unavailable(), Vec::<String>::new());
    let listed = ws.sources();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, VIRTUAL_ID);
    assert_eq!(listed[0].name, "Open on a virtual display");

    let screen = ws.open(VIRTUAL_ID).expect("the virtual display opens");
    assert_eq!(screen.size(), (1280, 720));
    assert!(screen.encode(0).starts_with(b"\x89PNG"));
    let display = ws.virtual_display().expect("Xvfb runs");
    assert_eq!(ws.sources()[0].name, format!("Virtual display (DISPLAY={display})"));

    // Two windows: a red one, and one that says it is this process.
    let (c, n) = x11rb::connect(Some(&display)).unwrap();
    let root = c.setup().roots[n].root;
    let make = |class: &[u8], pixel: u32, (x, y): (i16, i16)| {
        let w = c.generate_id().unwrap();
        let aux = CreateWindowAux::new()
            .background_pixel(pixel)
            .event_mask(EventMask::BUTTON_PRESS | EventMask::KEY_PRESS);
        c.create_window(0, w, root, x, y, 200, 100, 0, WindowClass::INPUT_OUTPUT, 0, &aux)
            .unwrap();
        c.change_property8(PropMode::REPLACE, w, AtomEnum::WM_CLASS, AtomEnum::STRING, class)
            .unwrap();
        c.map_window(w).unwrap();
        w
    };
    let red = make(b"probe\0Probe\0", 0xff0000, (100, 50));
    let ours = make(b"other\0Other\0", 0x00ff00, (400, 300));
    let pid = c.intern_atom(false, b"_NET_WM_PID").unwrap().reply().unwrap().atom;
    c.change_property32(PropMode::REPLACE, ours, pid, AtomEnum::CARDINAL, &[std::process::id()])
        .unwrap();
    c.flush().unwrap();
    c.get_input_focus().unwrap().reply().unwrap();

    let desk = WindowShare::new(Desk::from_env(Some(&display), None), None);
    let wins: Vec<_> = desk.sources().into_iter().filter(|s| s.id != "window:screen").collect();
    assert_eq!(wins.len(), 1, "{wins:?}");
    let w = &wins[0];
    assert_eq!(w.id, format!("window:x11-{red:x}"));
    assert_eq!(w.app.as_deref(), Some("Probe"));
    assert_eq!((w.width, w.height), (200, 100));
    assert!(w.thumbnail.as_ref().is_some_and(|t| t.starts_with(b"BM")));

    let mut desk = desk;
    let mut cap = desk.open(&w.id).expect("the window opens");
    let rgb = cap.rgb(0).expect("true colour");
    assert_eq!(&rgb[..3], &[255, 0, 0]);
    assert_eq!(cap.pixels(0)[0], 2, "red in the palette");

    // A click at the middle reaches the window.
    cap.input(&[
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
            button: None,
        },
    ]);
    let until = Instant::now() + Duration::from_secs(5);
    let mut clicked = None;
    while clicked.is_none() && Instant::now() < until {
        match c.poll_for_event().unwrap() {
            Some(Event::ButtonPress(e)) => clicked = Some((e.event, e.event_x, e.event_y, e.detail)),
            Some(_) => {}
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    assert_eq!(clicked, Some((red, 100, 50, 1)));
    drop(cap);
    drop(screen);
    drop(c);

    // The virtual display stops with the plugin.
    let socket = format!("/tmp/.X11-unix/X{}", display.trim_start_matches(':'));
    drop(ws);
    assert!(
        !std::path::Path::new(&socket).exists() || {
            std::thread::sleep(Duration::from_millis(500));
            !std::path::Path::new(&socket).exists()
        }
    );
}
