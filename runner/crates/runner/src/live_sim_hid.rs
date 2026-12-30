//! Headless input for iOS Simulators (D-LV3): touches, keys and the Home
//! button sent straight to a booted simulator, with no Simulator.app window,
//! the way Meta's idb does it.
//!
//! simctl has no way to tap, so this goes through Apple's private
//! frameworks: CoreSimulator finds the device by UDID, SimulatorKit's
//! `SimDeviceLegacyHIDClient` sends it Indigo HID messages, and SimulatorKit's
//! own `IndigoHIDMessageFor…` functions build them, so no message layout is
//! written by hand here. Everything is opened at run time (`dlopen`, the
//! Objective-C runtime), as in `live_vt`: release runners are cross-built
//! with no Apple SDK, and a Mac without Xcode, or an Xcode that renamed any
//! of it, simply has no headless input: [`supported`] is false and the
//! simulator stays watch-only, driven through its window instead.
//!
//! Checked on Xcode 26.3 (arm64): tap, swipe, typing and Home. The C
//! signatures were read from SimulatorKit's disassembly there:
//!
//! ```c
//! IndigoMessage *IndigoHIDMessageForMouseNSEvent(const CGPoint *p, const CGPoint *p1 /*NULL*/,
//!     uint32_t target, int64_t nsEventType, int64_t edge, CGSize size);
//! IndigoMessage *IndigoHIDMessageForKeyboardArbitrary(uint32_t usage, uint32_t direction);
//! IndigoMessage *IndigoHIDMessageForButton(uint32_t source, uint32_t direction, uint32_t target);
//! ```
//!
//! Turning viewer events into HID steps ([`sim_input`], [`key_usage`]) is
//! plain Rust and tested on every platform.

use std::time::{Duration, Instant};
use tmuxedo_protocol::live::{LiveEvent, PointerAction};

/// SimulatorKit returns no message for drags closer together than ~16 ms.
pub const DRAG_GAP: Duration = Duration::from_millis(20);
/// How long a key or button is held.
pub const PRESS_MS: u64 = 40;
/// The USB HID usage of Left Shift.
pub const SHIFT: u32 = 0xe1;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Phase {
    Down,
    Drag,
    Up,
}

/// One step sent to the simulator. Points are 0..1 of the screen.
#[derive(Debug, Clone, PartialEq)]
pub enum Hid {
    Touch { x: f64, y: f64, phase: Phase },
    Key { usage: u32, down: bool },
    Home { down: bool },
    Wait(u64),
}

/// Where the finger is, between calls.
#[derive(Debug, Default)]
pub struct Finger {
    down: bool,
    at: (f64, f64),
    last_drag: Option<Instant>,
}

/// The USB HID keyboard usage (page 0x07) for a viewer's key or character,
/// and whether Shift must be held for it.
pub fn key_usage(key: &str) -> Option<(u32, bool)> {
    let named = match key {
        "Enter" => Some(0x28),
        "Escape" => Some(0x29),
        "Backspace" => Some(0x2a),
        "Tab" => Some(0x2b),
        "Delete" => Some(0x4c),
        "Home" => Some(0x4a),
        "End" => Some(0x4d),
        "PageUp" => Some(0x4b),
        "PageDown" => Some(0x4e),
        "ArrowRight" => Some(0x4f),
        "ArrowLeft" => Some(0x50),
        "ArrowDown" => Some(0x51),
        "ArrowUp" => Some(0x52),
        _ => None,
    };
    if let Some(u) = named {
        return Some((u, false));
    }
    let mut chars = key.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    const PLAIN: &str = "-=[]\\;'`,./";
    const PLAIN_USAGE: [u32; 11] = [0x2d, 0x2e, 0x2f, 0x30, 0x31, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38];
    const SHIFTED: &str = "_+{}|:\"~<>?";
    const DIGIT_SHIFTED: &str = ")!@#$%^&*(";
    Some(match c {
        'a'..='z' => (0x04 + (c as u32 - 'a' as u32), false),
        'A'..='Z' => (0x04 + (c as u32 - 'A' as u32), true),
        '0' => (0x27, false),
        '1'..='9' => (0x1e + (c as u32 - '1' as u32), false),
        ' ' => (0x2c, false),
        '\n' => (0x28, false),
        '\t' => (0x2b, false),
        c => {
            if let Some(i) = PLAIN.find(c) {
                (PLAIN_USAGE[i], false)
            } else if let Some(i) = SHIFTED.find(c) {
                (PLAIN_USAGE[i], true)
            } else {
                let i = DIGIT_SHIFTED.find(c)?;
                (if i == 0 { 0x27 } else { 0x1e + i as u32 - 1 }, true)
            }
        }
    })
}

/// A whole key press: down, held, up (inside Shift when it needs it).
fn press(out: &mut Vec<Hid>, (usage, shift): (u32, bool)) {
    if shift {
        out.push(Hid::Key {
            usage: SHIFT,
            down: true,
        });
    }
    out.push(Hid::Key { usage, down: true });
    out.push(Hid::Wait(PRESS_MS));
    out.push(Hid::Key { usage, down: false });
    if shift {
        out.push(Hid::Key {
            usage: SHIFT,
            down: false,
        });
    }
}

/// The HID steps for a viewer's `events`. A pointer is a finger: down, drag
/// (no closer together than [`DRAG_GAP`]) and up; a scroll is a short swipe
/// the other way; keys and text are presses. Characters with no key on a
/// US keyboard are skipped.
pub fn sim_input(events: &[LiveEvent], f: &mut Finger) -> Vec<Hid> {
    let mut out = vec![];
    for e in events {
        match e {
            LiveEvent::Pointer {
                action: PointerAction::Down,
                x,
                y,
                ..
            } => {
                f.down = true;
                f.at = (*x, *y);
                f.last_drag = None;
                out.push(Hid::Touch {
                    x: *x,
                    y: *y,
                    phase: Phase::Down,
                });
            }
            LiveEvent::Pointer {
                action: PointerAction::Move,
                x,
                y,
                ..
            } if f.down => {
                f.at = (*x, *y);
                let now = Instant::now();
                if f.last_drag.is_none_or(|t| now.duration_since(t) >= DRAG_GAP) {
                    f.last_drag = Some(now);
                    out.push(Hid::Touch {
                        x: *x,
                        y: *y,
                        phase: Phase::Drag,
                    });
                }
            }
            LiveEvent::Pointer {
                action: PointerAction::Up,
                x,
                y,
                ..
            } if f.down => {
                f.down = false;
                out.push(Hid::Touch {
                    x: *x,
                    y: *y,
                    phase: Phase::Up,
                });
            }
            LiveEvent::Pointer { .. } => {}
            // The swipe would be a second finger-down on top of the held one.
            LiveEvent::Scroll { .. } if f.down => {}
            LiveEvent::Scroll { x, y, dx, dy } => {
                // Content follows the finger, so the swipe goes against the scroll.
                let tx = (x - (dx / 1000.0).clamp(-0.4, 0.4)).clamp(0.0, 1.0);
                let ty = (y - (dy / 1000.0).clamp(-0.4, 0.4)).clamp(0.0, 1.0);
                out.push(Hid::Touch {
                    x: *x,
                    y: *y,
                    phase: Phase::Down,
                });
                const STEPS: u32 = 8;
                for i in 1..=STEPS {
                    let t = i as f64 / STEPS as f64;
                    out.push(Hid::Wait(DRAG_GAP.as_millis() as u64));
                    out.push(Hid::Touch {
                        x: x + (tx - x) * t,
                        y: y + (ty - y) * t,
                        phase: Phase::Drag,
                    });
                }
                out.push(Hid::Touch {
                    x: tx,
                    y: ty,
                    phase: Phase::Up,
                });
            }
            LiveEvent::Key { down: true, key } => {
                if let Some(k) = key_usage(key) {
                    press(&mut out, k);
                }
            }
            LiveEvent::Key { .. } => {}
            LiveEvent::Text(t) => {
                for c in t.chars() {
                    if let Some(k) = key_usage(&c.to_string()) {
                        press(&mut out, k);
                    }
                }
            }
        }
    }
    out
}

/// The steps that let go of anything held: a finger left down.
pub fn release(f: &mut Finger) -> Vec<Hid> {
    if std::mem::take(&mut f.down) {
        let (x, y) = f.at;
        vec![Hid::Touch { x, y, phase: Phase::Up }]
    } else {
        vec![]
    }
}

/// Home, pressed and let go.
pub fn home() -> Vec<Hid> {
    vec![Hid::Home { down: true }, Hid::Wait(60), Hid::Home { down: false }]
}

#[cfg(target_os = "macos")]
pub use mac::{supported, Client};

/// Whether this Mac can send a simulator input without its window.
#[cfg(not(target_os = "macos"))]
pub fn supported() -> bool {
    false
}

/// A simulator's input (never opens off macOS).
#[cfg(not(target_os = "macos"))]
pub struct Client;

#[cfg(not(target_os = "macos"))]
impl Client {
    pub fn open(_udid: &str) -> Result<Client, String> {
        Err("headless simulator input needs a Mac with Xcode".into())
    }
    pub fn send(&mut self, _steps: &[Hid]) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::{Hid, Phase};
    use std::ffi::{c_void, CStr, CString};
    use std::os::raw::c_char;
    use std::ptr::{null, null_mut};
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::time::Duration;

    type Id = *mut c_void;
    type Sel = *const c_void;

    #[repr(C)]
    struct Point {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    struct Size {
        w: f64,
        h: f64,
    }

    const DOWN: u32 = 1;
    const UP: u32 = 2;
    const NS_MOUSE_DOWN: i64 = 1;
    const NS_MOUSE_UP: i64 = 2;
    const NS_MOUSE_DRAGGED: i64 = 6;
    const TARGET_DIGITIZER: u32 = 0x32;
    const TARGET_HARDWARE: u32 = 0x33;
    const BUTTON_HOME: u32 = 0;
    /// `BLOCK_IS_GLOBAL`: a block with no captures that is never copied.
    const BLOCK_IS_GLOBAL: i32 = 1 << 28;
    const SEND_TIMEOUT: Duration = Duration::from_secs(5);

    /// A global Objective-C block literal (the ABI clang emits).
    #[repr(C)]
    struct Block {
        isa: *const c_void,
        flags: i32,
        reserved: i32,
        invoke: extern "C" fn(*const Block, Id),
        descriptor: *const BlockDescriptor,
    }
    #[repr(C)]
    struct BlockDescriptor {
        reserved: usize,
        size: usize,
    }

    struct Kit {
        get_class: unsafe extern "C" fn(*const c_char) -> Id,
        sel: unsafe extern "C" fn(*const c_char) -> Sel,
        msg_send: *const c_void,
        pool_push: unsafe extern "C" fn() -> *mut c_void,
        pool_pop: unsafe extern "C" fn(*mut c_void),
        cf_string: unsafe extern "C" fn(*const c_void, *const c_char, u32) -> Id,
        cf_release: unsafe extern "C" fn(Id),
        queue: Id,
        done: Block,
        mouse: unsafe extern "C" fn(*const Point, *const Point, u32, i64, i64, Size) -> *mut c_void,
        key: unsafe extern "C" fn(u32, u32) -> *mut c_void,
        button: unsafe extern "C" fn(u32, u32, u32) -> *mut c_void,
        developer_dir: CString,
    }
    // SAFETY: function pointers, a dispatch queue and a global block, all
    // valid for the life of the process.
    unsafe impl Send for Kit {}
    unsafe impl Sync for Kit {}

    static DESCRIPTOR: BlockDescriptor = BlockDescriptor {
        reserved: 0,
        size: std::mem::size_of::<Block>(),
    };

    /// Completions so far, and whether the last one carried an error. One
    /// message is in flight at a time across every simulator ([`SENDING`]),
    /// so the count tells whose it was.
    static SENDING: Mutex<()> = Mutex::new(());
    static SENT: (Mutex<(u64, bool)>, Condvar) = (Mutex::new((0, false)), Condvar::new());

    extern "C" fn on_sent(_block: *const Block, error: Id) {
        let mut s = SENT.0.lock().unwrap_or_else(|e| e.into_inner());
        s.0 += 1;
        s.1 = !error.is_null();
        SENT.1.notify_all();
    }

    fn open(path: &str) -> Option<*mut c_void> {
        let p = CString::new(path).ok()?;
        // SAFETY: a NUL-terminated path; the handle is kept for the process.
        let h = unsafe { libc::dlopen(p.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) };
        (!h.is_null()).then_some(h)
    }

    fn sym(h: *mut c_void, name: &str) -> Option<*mut c_void> {
        let c = CString::new(name).ok()?;
        // SAFETY: a valid handle and a NUL-terminated name.
        let p = unsafe { libc::dlsym(h, c.as_ptr()) };
        (!p.is_null()).then_some(p)
    }

    fn developer_dir() -> Option<String> {
        if let Some(d) = std::env::var("DEVELOPER_DIR").ok().filter(|d| !d.is_empty()) {
            return Some(d);
        }
        let out = std::process::Command::new("/usr/bin/xcode-select")
            .arg("-p")
            .output()
            .ok()?;
        let d = String::from_utf8(out.stdout).ok()?.trim().to_string();
        (out.status.success() && !d.is_empty()).then_some(d)
    }

    // Every `f!` below names its signature where the pointer lands (the struct
    // field, or the `let`'s type), so repeating it in the transmute adds nothing.
    #[allow(clippy::missing_transmute_annotations)]
    fn load() -> Option<Kit> {
        let dev = developer_dir()?;
        let objc = open("/usr/lib/libobjc.A.dylib")?;
        let cf = open("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")?;
        open("/System/Library/Frameworks/Foundation.framework/Foundation")?;
        open("/Library/Developer/PrivateFrameworks/CoreSimulator.framework/CoreSimulator")?;
        let sk = open(&format!(
            "{dev}/Library/PrivateFrameworks/SimulatorKit.framework/SimulatorKit"
        ))?;
        let system = open("/usr/lib/libSystem.B.dylib")?;
        macro_rules! f {
            ($h:expr, $n:literal) => {
                // SAFETY: the symbol is the C function named, with the
                // signature its field declares (Apple's headers, or for
                // SimulatorKit the disassembly in the module docs).
                unsafe { std::mem::transmute::<*mut c_void, _>(sym($h, $n)?) }
            };
        }
        let queue_create: unsafe extern "C" fn(*const c_char, *const c_void) -> Id =
            f!(system, "dispatch_queue_create");
        // SAFETY: a static label and a serial queue (no attributes).
        let queue = unsafe { queue_create(c"dev.tmuxedo.sim-hid".as_ptr(), null()) };
        if queue.is_null() {
            return None;
        }
        Some(Kit {
            get_class: f!(objc, "objc_getClass"),
            sel: f!(objc, "sel_registerName"),
            msg_send: sym(objc, "objc_msgSend")?,
            pool_push: f!(objc, "objc_autoreleasePoolPush"),
            pool_pop: f!(objc, "objc_autoreleasePoolPop"),
            cf_string: f!(cf, "CFStringCreateWithCString"),
            cf_release: f!(cf, "CFRelease"),
            queue,
            done: Block {
                isa: sym(system, "_NSConcreteGlobalBlock")?,
                flags: BLOCK_IS_GLOBAL,
                reserved: 0,
                invoke: on_sent,
                descriptor: &DESCRIPTOR,
            },
            mouse: f!(sk, "IndigoHIDMessageForMouseNSEvent"),
            key: f!(sk, "IndigoHIDMessageForKeyboardArbitrary"),
            button: f!(sk, "IndigoHIDMessageForButton"),
            developer_dir: CString::new(dev).ok()?,
        })
        .filter(|h| h.class("SimServiceContext").is_some() && h.class(CLIENT_CLASS).is_some())
    }

    const CLIENT_CLASS: &str = "_TtC12SimulatorKit24SimDeviceLegacyHIDClient";

    fn hid() -> Option<&'static Kit> {
        static HID: OnceLock<Option<Kit>> = OnceLock::new();
        HID.get_or_init(load).as_ref()
    }

    /// Whether this Mac can send a simulator input without its window: Xcode
    /// is there and its private frameworks have what this needs.
    pub fn supported() -> bool {
        hid().is_some()
    }

    impl Kit {
        fn class(&self, name: &str) -> Option<Id> {
            let c = CString::new(name).ok()?;
            // SAFETY: a NUL-terminated class name.
            let k = unsafe { (self.get_class)(c.as_ptr()) };
            (!k.is_null()).then_some(k)
        }
        fn sel(&self, name: &CStr) -> Sel {
            // SAFETY: a NUL-terminated selector name.
            unsafe { (self.sel)(name.as_ptr()) }
        }
        /// `objc_msgSend` cast to the method's C signature.
        ///
        /// # Safety
        /// `F` must be the method's real signature, `extern "C" fn(Id, Sel, …)`.
        unsafe fn msg<F: Copy>(&self) -> F {
            debug_assert_eq!(std::mem::size_of::<F>(), std::mem::size_of::<*const c_void>());
            unsafe { std::mem::transmute_copy(&self.msg_send) }
        }
        /// An NSError's description, for a sentence.
        fn describe(&self, err: Id) -> String {
            if err.is_null() {
                return "no reason given".into();
            }
            // SAFETY: -localizedDescription and -UTF8String with their real signatures.
            unsafe {
                let send: unsafe extern "C" fn(Id, Sel) -> Id = self.msg();
                let text = send(err, self.sel(c"localizedDescription"));
                let utf8: unsafe extern "C" fn(Id, Sel) -> *const c_char = self.msg();
                let p = if text.is_null() {
                    null()
                } else {
                    utf8(text, self.sel(c"UTF8String"))
                };
                if p.is_null() {
                    "no reason given".into()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            }
        }
    }

    /// The HID connection to one booted simulator. Opening it takes a moment,
    /// so a stream keeps one for its life.
    pub struct Client {
        hid: &'static Kit,
        client: Id,
    }
    // SAFETY: the client object is only used from the thread that owns the
    // Client; its sends complete on our own serial queue.
    unsafe impl Send for Client {}

    impl Client {
        pub fn open(udid: &str) -> Result<Client, String> {
            let hid = hid().ok_or("this Mac's Xcode has no headless simulator input")?;
            let udid = CString::new(udid).map_err(|_| "a bad simulator id")?;
            // SAFETY: each message is sent with its real signature, inside an
            // autorelease pool; the CF strings are released after use.
            unsafe {
                let pool = (hid.pool_push)();
                let r = (|| {
                    const UTF8: u32 = 0x0800_0100;
                    let mut err: Id = null_mut();
                    let dir = (hid.cf_string)(null(), hid.developer_dir.as_ptr(), UTF8);
                    let shared: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id = hid.msg();
                    let ctx = shared(
                        hid.class("SimServiceContext").ok_or("no SimServiceContext")?,
                        hid.sel(c"sharedServiceContextForDeveloperDir:error:"),
                        dir,
                        &mut err,
                    );
                    (hid.cf_release)(dir);
                    if ctx.is_null() {
                        return Err(format!("CoreSimulator did not start: {}", hid.describe(err)));
                    }
                    let set_of: unsafe extern "C" fn(Id, Sel, *mut Id) -> Id = hid.msg();
                    let set = set_of(ctx, hid.sel(c"defaultDeviceSetWithError:"), &mut err);
                    if set.is_null() {
                        return Err(format!("no simulators: {}", hid.describe(err)));
                    }
                    let get: unsafe extern "C" fn(Id, Sel) -> Id = hid.msg();
                    let by_udid = get(set, hid.sel(c"devicesByUDID"));
                    let new: unsafe extern "C" fn(Id, Sel) -> Id = hid.msg();
                    let uuid = new(hid.class("NSUUID").ok_or("no NSUUID")?, hid.sel(c"alloc"));
                    let s = (hid.cf_string)(null(), udid.as_ptr(), UTF8);
                    let init_uuid: unsafe extern "C" fn(Id, Sel, Id) -> Id = hid.msg();
                    let uuid = init_uuid(uuid, hid.sel(c"initWithUUIDString:"), s);
                    (hid.cf_release)(s);
                    if uuid.is_null() || by_udid.is_null() {
                        return Err("that simulator is not here".into());
                    }
                    let lookup: unsafe extern "C" fn(Id, Sel, Id) -> Id = hid.msg();
                    let device = lookup(by_udid, hid.sel(c"objectForKey:"), uuid);
                    let release: unsafe extern "C" fn(Id, Sel) = hid.msg();
                    release(uuid, hid.sel(c"release"));
                    if device.is_null() {
                        return Err("that simulator is not here".into());
                    }
                    let alloc = new(hid.class(CLIENT_CLASS).ok_or("no HID client")?, hid.sel(c"alloc"));
                    let init: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id = hid.msg();
                    let client = init(alloc, hid.sel(c"initWithDevice:error:"), device, &mut err);
                    if client.is_null() {
                        return Err(format!("the simulator refused input: {}", hid.describe(err)));
                    }
                    Ok(Client { hid, client })
                })();
                (hid.pool_pop)(pool);
                r
            }
        }

        /// Send `steps` in order, waiting for each to be delivered.
        pub fn send(&mut self, steps: &[Hid]) -> Result<(), String> {
            for step in steps {
                let h = self.hid;
                let one = Size { w: 1.0, h: 1.0 };
                // SAFETY: SimulatorKit's constructors with the signatures in the
                // module docs; a size of 1×1 makes the point the 0..1 ratio.
                let m = unsafe {
                    match *step {
                        Hid::Wait(ms) => {
                            std::thread::sleep(Duration::from_millis(ms));
                            continue;
                        }
                        Hid::Touch { x, y, phase } => {
                            let p = Point { x, y };
                            let kind = match phase {
                                Phase::Down => NS_MOUSE_DOWN,
                                Phase::Drag => NS_MOUSE_DRAGGED,
                                Phase::Up => NS_MOUSE_UP,
                            };
                            (h.mouse)(&p, null(), TARGET_DIGITIZER, kind, 0, one)
                        }
                        Hid::Key { usage, down } => (h.key)(usage, if down { DOWN } else { UP }),
                        Hid::Home { down } => (h.button)(BUTTON_HOME, if down { DOWN } else { UP }, TARGET_HARDWARE),
                    }
                };
                if m.is_null() {
                    // A drag too soon after the last one is expected; anything
                    // else lost (a lift above all) must not pass as sent.
                    if matches!(step, Hid::Touch { phase: Phase::Drag, .. }) {
                        continue;
                    }
                    return Err("SimulatorKit built no message for that input".into());
                }
                self.deliver(m)?;
            }
            Ok(())
        }

        fn deliver(&mut self, m: *mut c_void) -> Result<(), String> {
            let h = self.hid;
            let _one = SENDING.lock().unwrap_or_else(|e| e.into_inner());
            let before = SENT.0.lock().unwrap_or_else(|e| e.into_inner()).0;
            // SAFETY: -sendWithMessage:freeWhenDone:completionQueue:completion:
            // with its real signature; the client frees the message (it is
            // SimulatorKit's malloc), and the block is global.
            unsafe {
                let send: unsafe extern "C" fn(Id, Sel, *mut c_void, i8, Id, *const Block) = h.msg();
                send(
                    self.client,
                    h.sel(c"sendWithMessage:freeWhenDone:completionQueue:completion:"),
                    m,
                    1,
                    h.queue,
                    &h.done,
                );
            }
            let (lock, cv) = &SENT;
            let s = lock.lock().unwrap_or_else(|e| e.into_inner());
            let (s, t) = cv
                .wait_timeout_while(s, SEND_TIMEOUT, |s| s.0 == before)
                .unwrap_or_else(|e| e.into_inner());
            if t.timed_out() {
                return Err("the simulator stopped taking input".into());
            }
            if s.1 {
                return Err("the simulator refused that input".into());
            }
            Ok(())
        }
    }

    impl Drop for Client {
        fn drop(&mut self) {
            // SAFETY: the client was +1 from alloc/init.
            unsafe {
                let release: unsafe extern "C" fn(Id, Sel) = self.hid.msg();
                release(self.client, self.hid.sel(c"release"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ptr(action: PointerAction, x: f64, y: f64) -> LiveEvent {
        LiveEvent::Pointer {
            action,
            x,
            y,
            button: Some(0),
        }
    }

    #[test]
    fn keys_map_to_usb_usages_with_shift_where_needed() {
        assert_eq!(key_usage("a"), Some((0x04, false)));
        assert_eq!(key_usage("Z"), Some((0x1d, true)));
        assert_eq!(key_usage("1"), Some((0x1e, false)));
        assert_eq!(key_usage("0"), Some((0x27, false)));
        assert_eq!(key_usage("!"), Some((0x1e, true)));
        assert_eq!(key_usage(")"), Some((0x27, true)));
        assert_eq!(key_usage("@"), Some((0x1f, true)));
        assert_eq!(key_usage("/"), Some((0x38, false)));
        assert_eq!(key_usage("?"), Some((0x38, true)));
        assert_eq!(key_usage("\""), Some((0x34, true)));
        assert_eq!(key_usage(" "), Some((0x2c, false)));
        assert_eq!(key_usage("Enter"), Some((0x28, false)));
        assert_eq!(key_usage("Backspace"), Some((0x2a, false)));
        assert_eq!(key_usage("ArrowUp"), Some((0x52, false)));
        assert_eq!(key_usage("é"), None);
        assert_eq!(key_usage("Shift"), None);
        assert_eq!(key_usage(""), None);
    }

    #[test]
    fn a_finger_goes_down_drags_no_faster_than_the_gap_and_lifts() {
        let mut f = Finger::default();
        // A move with no finger down is nothing.
        assert!(sim_input(&[ptr(PointerAction::Move, 0.1, 0.1)], &mut f).is_empty());
        let out = sim_input(
            &[
                ptr(PointerAction::Down, 0.2, 0.3),
                ptr(PointerAction::Move, 0.25, 0.3),
                ptr(PointerAction::Move, 0.26, 0.3), // too soon: dropped
            ],
            &mut f,
        );
        assert_eq!(
            out,
            vec![
                Hid::Touch {
                    x: 0.2,
                    y: 0.3,
                    phase: Phase::Down
                },
                Hid::Touch {
                    x: 0.25,
                    y: 0.3,
                    phase: Phase::Drag
                },
            ]
        );
        std::thread::sleep(DRAG_GAP);
        let out = sim_input(
            &[ptr(PointerAction::Move, 0.3, 0.3), ptr(PointerAction::Up, 0.31, 0.3)],
            &mut f,
        );
        assert_eq!(
            out,
            vec![
                Hid::Touch {
                    x: 0.3,
                    y: 0.3,
                    phase: Phase::Drag
                },
                Hid::Touch {
                    x: 0.31,
                    y: 0.3,
                    phase: Phase::Up
                },
            ]
        );
        // A second up is nothing, and release has nothing to lift.
        assert!(sim_input(&[ptr(PointerAction::Up, 0.3, 0.3)], &mut f).is_empty());
        assert!(release(&mut f).is_empty());
    }

    #[test]
    fn a_finger_left_down_is_lifted_on_release() {
        let mut f = Finger::default();
        sim_input(&[ptr(PointerAction::Down, 0.5, 0.5)], &mut f);
        std::thread::sleep(DRAG_GAP);
        sim_input(&[ptr(PointerAction::Move, 0.6, 0.4)], &mut f);
        // A scroll with the finger held is not a second finger.
        assert!(sim_input(
            &[LiveEvent::Scroll {
                x: 0.5,
                y: 0.5,
                dx: 0.0,
                dy: 100.0
            }],
            &mut f
        )
        .is_empty());
        assert_eq!(
            release(&mut f),
            vec![Hid::Touch {
                x: 0.6,
                y: 0.4,
                phase: Phase::Up
            }]
        );
        assert!(release(&mut f).is_empty());
    }

    #[test]
    fn a_scroll_is_a_swipe_against_it_and_text_is_presses() {
        let mut f = Finger::default();
        let out = sim_input(
            &[LiveEvent::Scroll {
                x: 0.5,
                y: 0.5,
                dx: 0.0,
                dy: 200.0,
            }],
            &mut f,
        );
        assert_eq!(
            out.first(),
            Some(&Hid::Touch {
                x: 0.5,
                y: 0.5,
                phase: Phase::Down
            })
        );
        assert_eq!(
            out.last(),
            Some(&Hid::Touch {
                x: 0.5,
                y: 0.3,
                phase: Phase::Up
            })
        );
        assert_eq!(
            out.iter()
                .filter(|h| matches!(h, Hid::Touch { phase: Phase::Drag, .. }))
                .count(),
            8
        );
        assert!(!f.down);

        let out = sim_input(&[LiveEvent::Text("hI".into())], &mut f);
        assert_eq!(
            out,
            vec![
                Hid::Key {
                    usage: 0x0b,
                    down: true
                },
                Hid::Wait(PRESS_MS),
                Hid::Key {
                    usage: 0x0b,
                    down: false
                },
                Hid::Key {
                    usage: SHIFT,
                    down: true
                },
                Hid::Key {
                    usage: 0x0c,
                    down: true
                },
                Hid::Wait(PRESS_MS),
                Hid::Key {
                    usage: 0x0c,
                    down: false
                },
                Hid::Key {
                    usage: SHIFT,
                    down: false
                },
            ]
        );
        // A key's up is nothing (the down was a whole press); unknown keys are skipped.
        let out = sim_input(
            &[
                LiveEvent::Key {
                    down: false,
                    key: "a".into(),
                },
                LiveEvent::Key {
                    down: true,
                    key: "F13".into(),
                },
            ],
            &mut f,
        );
        assert!(out.is_empty());
    }

    /// On a Mac with a booted simulator: `TMUXEDO_SIM_UDID=<udid> cargo test
    /// -p tmuxedo-runner --lib real_simulator -- --ignored --nocapture`, with
    /// screenshots before and after (`xcrun simctl io <udid> screenshot`).
    /// It presses Home, taps the middle of the screen, scrolls and types.
    #[test]
    #[ignore = "needs a Mac with a booted simulator"]
    fn real_simulator_takes_home_a_tap_a_scroll_and_text() {
        let udid = std::env::var("TMUXEDO_SIM_UDID").expect("TMUXEDO_SIM_UDID");
        assert!(supported(), "this Mac has no headless simulator input");
        let mut c = Client::open(&udid).expect("open");
        let mut f = Finger::default();
        let pause = || std::thread::sleep(Duration::from_secs(2)); // two quick Homes open the app switcher
        c.send(&home()).expect("home");
        pause();
        let tap = sim_input(&[ptr(PointerAction::Down, 0.5, 0.5)], &mut f);
        c.send(&tap).expect("down");
        std::thread::sleep(Duration::from_millis(60));
        c.send(&sim_input(&[ptr(PointerAction::Up, 0.5, 0.5)], &mut f))
            .expect("up");
        pause();
        c.send(&home()).expect("home");
        pause();
        c.send(&sim_input(
            &[LiveEvent::Scroll {
                x: 0.5,
                y: 0.5,
                dx: -300.0,
                dy: 0.0,
            }],
            &mut f,
        ))
        .expect("scroll");
        c.send(&sim_input(&[LiveEvent::Text("Hi!".into())], &mut f))
            .expect("text");
        eprintln!("sent; compare screenshots");
    }

    #[test]
    fn off_a_mac_there_is_no_headless_input() {
        if cfg!(not(target_os = "macos")) {
            assert!(!supported());
            assert!(Client::open("U1").is_err());
        }
    }
}
