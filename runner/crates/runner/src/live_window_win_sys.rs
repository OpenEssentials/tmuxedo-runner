//! The system side of [`super`] (Windows only): listing windows, thumbnails,
//! Windows.Graphics.Capture and `SendInput`. Rects and points are physical
//! pixels: each entry point makes its thread per-monitor DPI aware first.

use super::*;
use crate::live_source::Capture;
use crate::live_window::{rgb_to_palette, scale_rgb, still, LastPicture, FPS, THUMB_H, THUMB_W};
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{Interface, BOOL};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits, GetMonitorInfoW,
    MonitorFromPoint, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC, HMONITOR,
    MONITORINFO, MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::StationsAndDesktops::{
    GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetSystemMetrics, GetWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible,
    SetForegroundWindow, WindowFromPoint, GA_ROOTOWNER, GWL_EXSTYLE, GW_OWNER, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

/// `PW_RENDERFULLCONTENT`: what DWM composes, so modern apps are not black.
const PW_RENDERFULLCONTENT: u32 = 2;
/// How long a new capture waits for its first frame.
const FIRST_FRAME: Duration = Duration::from_millis(500);

fn dpi_aware() {
    // SAFETY: a per-thread setting with a system-defined context.
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn hwnd(h: u32) -> HWND {
    HWND(h as usize as *mut c_void)
}

fn handle(h: HWND) -> u32 {
    h.0 as usize as u32
}

fn wide(buf: &[u16], n: i32) -> String {
    String::from_utf16_lossy(&buf[..(n.max(0) as usize).min(buf.len())])
}

fn rect(r: RECT) -> Rect {
    Rect {
        x: r.left,
        y: r.top,
        w: (r.right - r.left).max(0) as u32,
        h: (r.bottom - r.top).max(0) as u32,
    }
}

/// A window's visible bounds (without the invisible resize borders).
fn window_rect(h: HWND) -> Option<Rect> {
    let mut r = RECT::default();
    // SAFETY: r outlives both calls and has the size given.
    let ok = unsafe {
        DwmGetWindowAttribute(
            h,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok()
        || unsafe { GetWindowRect(h, &mut r) }.is_ok();
    ok.then(|| rect(r)).filter(|r| r.w > 0 && r.h > 0)
}

fn primary_monitor() -> (HMONITOR, Option<Rect>) {
    // SAFETY: plain values; mi has its size set.
    unsafe {
        let m = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let r = GetMonitorInfoW(m, &mut mi).as_bool().then(|| rect(mi.rcMonitor));
        (m, r)
    }
}

fn virtual_desktop() -> Rect {
    // SAFETY: plain system metrics.
    unsafe {
        Rect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN),
            y: GetSystemMetrics(SM_YVIRTUALSCREEN),
            w: GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32,
            h: GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32,
        }
    }
}

fn exe_of(pid: u32) -> Option<String> {
    // SAFETY: the handle is closed once; buf and len outlive the call.
    unsafe {
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(p);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn describe(h: HWND) -> RawWin {
    // SAFETY: read-only queries on a window handle (one that has gone away
    // answers empty or false); every buffer outlives its call.
    unsafe {
        let mut title = [0u16; 512];
        let n = GetWindowTextW(h, &mut title);
        let mut class = [0u16; 256];
        let c = GetClassNameW(h, &mut class);
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, 4);
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        let owned = GetWindow(h, GW_OWNER).is_ok_and(|o| !o.is_invalid());
        let r = window_rect(h).unwrap_or_default();
        RawWin {
            hwnd: handle(h),
            title: wide(&title, n),
            class: wide(&class, c),
            exe: exe_of(pid),
            pid,
            visible: IsWindowVisible(h).as_bool(),
            cloaked: cloaked != 0,
            minimized: IsIconic(h).as_bool(),
            tool: ex & WS_EX_TOOLWINDOW.0 != 0,
            app_window: ex & WS_EX_APPWINDOW.0 != 0,
            no_activate: ex & WS_EX_NOACTIVATE.0 != 0,
            owned,
            width: r.w,
            height: r.h,
        }
    }
}

unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> BOOL {
    // SAFETY: l is the &mut Vec<HWND> passed to EnumWindows below, alive for the call.
    let v = unsafe { &mut *(l.0 as *mut Vec<HWND>) };
    v.push(h);
    BOOL(1)
}

fn top_level() -> Vec<HWND> {
    let mut v: Vec<HWND> = vec![];
    // SAFETY: the callback only pushes to v, which outlives the call.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut v as *mut Vec<HWND> as isize)) };
    v
}

pub fn list(own_pid: u32) -> Vec<(Win, (u32, u32))> {
    if !status().0 {
        return vec![];
    }
    dpi_aware();
    let raw: Vec<RawWin> = top_level()
        .into_iter()
        // Cheap checks first: most top-level windows are hidden.
        .filter(|h| unsafe { IsWindowVisible(*h) }.as_bool())
        .map(describe)
        .collect();
    pick(&raw, own_pid)
}

pub fn screen_size() -> Option<(u32, u32)> {
    if !status().0 {
        return None;
    }
    dpi_aware();
    primary_monitor().1.map(|r| (r.w, r.h))
}

/// (an interactive desktop, Graphics.Capture supported). Asked once.
pub fn status() -> (bool, bool) {
    use std::sync::OnceLock;
    static STATUS: OnceLock<(bool, bool)> = OnceLock::new();
    *STATUS.get_or_init(|| {
        // SAFETY: f outlives the call and has the size given.
        let interactive = unsafe {
            GetProcessWindowStation().is_ok_and(|ws| {
                let mut f = USEROBJECTFLAGS::default();
                GetUserObjectInformationW(
                    HANDLE(ws.0),
                    UOI_FLAGS,
                    Some(&mut f as *mut USEROBJECTFLAGS as *mut c_void),
                    std::mem::size_of::<USEROBJECTFLAGS>() as u32,
                    None,
                )
                .is_ok()
                    && f.dwFlags & 1 != 0 // WSF_VISIBLE
            })
        };
        let supported = crate::live_mf::mta() && GraphicsCaptureSession::IsSupported().unwrap_or(false);
        (interactive, supported)
    })
}

/// The pixels of a GDI device context's `w`×`h` area at (`x`, `y`), drawn
/// by `draw` into a memory bitmap, as packed RGB.
fn gdi_grab(w: u32, h: u32, draw: impl FnOnce(HDC, HDC) -> bool) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return None;
    }
    // SAFETY: every GDI object made here is selected out and deleted before
    // returning; the buffer and header outlive GetDIBits.
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w as i32, h as i32);
        let old = SelectObject(mem, bmp.into());
        let mut out = None;
        if draw(mem, screen) {
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    // Negative: top-down rows.
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut px = vec![0u8; (w * h * 4) as usize];
            SelectObject(mem, old);
            let n = GetDIBits(
                mem,
                bmp,
                0,
                h,
                Some(px.as_mut_ptr() as *mut c_void),
                &mut info,
                DIB_RGB_COLORS,
            );
            if n == h as i32 {
                out = bgra_to_rgb(&px, w as usize * 4, w, h);
            }
        } else {
            SelectObject(mem, old);
        }
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        out
    }
}

pub fn thumbnail(t: WinTarget) -> Option<Vec<u8>> {
    dpi_aware();
    let (rgb, w, h) = match t {
        WinTarget::Window(id) => {
            let h = hwnd(id);
            // A hung program would hold PrintWindow up: no thumbnail for it.
            // SAFETY: plain queries on a handle.
            if !unsafe { IsWindow(Some(h)) }.as_bool() || unsafe { IsHungAppWindow(h) }.as_bool() {
                return None;
            }
            let r = window_rect(h)?;
            let rgb = gdi_grab(r.w, r.h, |mem, _| {
                // SAFETY: mem is a memory DC with a bitmap of the window's size selected.
                unsafe { PrintWindow(h, mem, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)) }.as_bool()
            })?;
            (rgb, r.w, r.h)
        }
        WinTarget::Screen => {
            let r = primary_monitor().1?;
            let rgb = gdi_grab(r.w, r.h, |mem, screen| {
                // SAFETY: both DCs are valid for the call.
                unsafe { BitBlt(mem, 0, 0, r.w as i32, r.h as i32, Some(screen), r.x, r.y, SRCCOPY) }.is_ok()
            })?;
            (rgb, r.w, r.h)
        }
    };
    let (tw, th) = fit(w, h, THUMB_W, THUMB_H);
    Some(crate::live_window::bmp24(tw, th, &scale_rgb(&rgb, w, h, tw, th)))
}

// ── Graphics.Capture ─────────────────────────────────────────────────────

fn d3d_device() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
    for kind in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
        let (mut dev, mut ctx) = (None, None);
        // SAFETY: the out pointers outlive the call.
        let r = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE(kind.0),
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
        };
        if let (Ok(()), Some(d), Some(c)) = (r, dev, ctx) {
            return Some((d, c));
        }
    }
    None
}

/// One Graphics.Capture session and its newest picture.
struct Grabber {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    d3d: IDirect3DDevice,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    last: Option<(Vec<u8>, u32, u32)>,
    started: Instant,
}

// SAFETY: the grabber lives behind a Mutex (one thread at a time); the
// Direct3D device is free-threaded, the immediate context is only used
// under that lock, and the WinRT objects are agile (process MTA).
unsafe impl Send for Grabber {}

impl Grabber {
    fn new(t: WinTarget) -> Option<Grabber> {
        if !crate::live_mf::mta() {
            return None;
        }
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().ok()?;
        // SAFETY: a window handle or the primary monitor; the interop checks them.
        let item: GraphicsCaptureItem = unsafe {
            match t {
                WinTarget::Window(id) => interop.CreateForWindow(hwnd(id)).ok()?,
                WinTarget::Screen => interop.CreateForMonitor(primary_monitor().0).ok()?,
            }
        };
        let (device, ctx) = d3d_device()?;
        let dxgi: IDXGIDevice = device.cast().ok()?;
        // SAFETY: a live DXGI device.
        let d3d: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
            .ok()?
            .cast()
            .ok()?;
        let size = item.Size().ok()?;
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)
                .ok()?;
        let session = pool.CreateCaptureSession(&item).ok()?;
        let _ = session.SetIsCursorCaptureEnabled(true);
        session.StartCapture().ok()?;
        Some(Grabber {
            device,
            ctx,
            d3d,
            pool,
            session,
            pool_size: size,
            staging: None,
            last: None,
            started: Instant::now(),
        })
    }

    /// The newest picture (or the last one when nothing changed), as packed
    /// RGB with its size.
    fn rgb(&mut self) -> Option<(Vec<u8>, u32, u32)> {
        let mut newest = None;
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(f) => newest = Some(f),
                Err(_) => {
                    if newest.is_some() || self.last.is_some() || self.started.elapsed() > FIRST_FRAME {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        if let Some(f) = newest {
            if let Some(p) = self.read(&f) {
                self.last = Some(p);
            }
            if let Ok(cs) = f.ContentSize() {
                if (cs.Width, cs.Height) != (self.pool_size.Width, self.pool_size.Height)
                    && cs.Width > 0
                    && cs.Height > 0
                {
                    let _ = self
                        .pool
                        .Recreate(&self.d3d, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, cs);
                    self.pool_size = cs;
                }
            }
            let _ = f.Close();
        }
        self.last.clone()
    }

    fn read(&mut self, f: &windows::Graphics::Capture::Direct3D11CaptureFrame) -> Option<(Vec<u8>, u32, u32)> {
        let cs = f.ContentSize().ok()?;
        let access: IDirect3DDxgiInterfaceAccess = f.Surface().ok()?.cast().ok()?;
        // SAFETY: COM calls on owned interfaces; the mapped memory is read
        // only between Map and Unmap, for RowPitch × height bytes.
        unsafe {
            let tex: ID3D11Texture2D = access.GetInterface().ok()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            if self
                .staging
                .as_ref()
                .is_none_or(|s| (s.1, s.2) != (desc.Width, desc.Height))
            {
                let sd = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: desc.SampleDesc,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut t = None;
                self.device.CreateTexture2D(&sd, None, Some(&mut t)).ok()?;
                self.staging = Some((t?, desc.Width, desc.Height));
            }
            let staging = self.staging.as_ref()?.0.clone();
            self.ctx.CopyResource(&staging, &tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m)).ok()?;
            let w = (cs.Width.max(0) as u32).min(desc.Width);
            let h = (cs.Height.max(0) as u32).min(desc.Height);
            let pitch = m.RowPitch as usize;
            let len = pitch * desc.Height as usize;
            let rgb = if m.pData.is_null() {
                None
            } else {
                bgra_to_rgb(std::slice::from_raw_parts(m.pData as *const u8, len), pitch, w, h)
            };
            self.ctx.Unmap(&staging, 0);
            rgb.map(|p| (p, w, h))
        }
    }
}

impl Drop for Grabber {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// An open window or screen share.
struct WinCapture {
    target: WinTarget,
    size: (u32, u32),
    grab: Mutex<Grabber>,
    last: LastPicture,
    /// Buttons and keys a viewer holds down, let go on release.
    held: Vec<WIn>,
    /// The last pointer move landed on the shared window.
    on_target: bool,
}

impl WinCapture {
    fn picture(&self, frame: u64) -> Arc<Vec<u8>> {
        let (w, h) = self.size;
        self.last.get(frame, || {
            let alive = match self.target {
                // SAFETY: a plain query on a handle.
                WinTarget::Window(id) => unsafe { IsWindow(Some(hwnd(id))) }.as_bool(),
                WinTarget::Screen => true,
            };
            let got = if alive {
                self.grab.lock().unwrap_or_else(|e| e.into_inner()).rgb()
            } else {
                None
            };
            match got {
                Some((rgb, sw, sh)) => scale_rgb(&rgb, sw, sh, w, h),
                // Gone or unreadable: black.
                None => vec![0; (w * h * 3) as usize],
            }
        })
    }

    fn screen(&self) -> bool {
        self.target == WinTarget::Screen
    }

    /// The shared window's root owner (0 for the screen).
    fn target_root(&self) -> u32 {
        match self.target {
            // SAFETY: a plain query on a handle.
            WinTarget::Window(id) => match handle(unsafe { GetAncestor(hwnd(id), GA_ROOTOWNER) }) {
                0 => id,
                r => r,
            },
            WinTarget::Screen => 0,
        }
    }

    fn root_at(p: (i32, i32)) -> u32 {
        // SAFETY: plain queries.
        unsafe { handle(GetAncestor(WindowFromPoint(POINT { x: p.0, y: p.1 }), GA_ROOTOWNER)) }
    }

    fn front_root() -> u32 {
        // SAFETY: plain queries.
        unsafe { handle(GetAncestor(GetForegroundWindow(), GA_ROOTOWNER)) }
    }

    fn bounds(&self) -> Option<Rect> {
        match self.target {
            WinTarget::Window(id) => window_rect(hwnd(id)),
            WinTarget::Screen => primary_monitor().1,
        }
    }

    fn send(&mut self, e: WIn) {
        let input = match e {
            WIn::Move { abs, .. } => mouse(
                abs,
                0,
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            ),
            WIn::Button(b, down) => {
                let (flags, data) = match (b, down) {
                    (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                    (0, false) => (MOUSEEVENTF_LEFTUP, 0),
                    (1, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                    (1, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                    (2, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                    (2, false) => (MOUSEEVENTF_RIGHTUP, 0),
                    (b, true) => (MOUSEEVENTF_XDOWN, b as u32 - 2),
                    (b, false) => (MOUSEEVENTF_XUP, b as u32 - 2),
                };
                mouse((0, 0), data, flags)
            }
            WIn::Wheel { delta, horizontal } => mouse(
                (0, 0),
                delta as u32,
                if horizontal {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                },
            ),
            WIn::Key(vk, down) => {
                let mut f = KEYBD_EVENT_FLAGS(0);
                if !down {
                    f |= KEYEVENTF_KEYUP;
                }
                if extended(vk) {
                    f |= KEYEVENTF_EXTENDEDKEY;
                }
                key(vk, 0, f)
            }
            WIn::Char(unit, down) => {
                let mut f = KEYEVENTF_UNICODE;
                if !down {
                    f |= KEYEVENTF_KEYUP;
                }
                key(0, unit, f)
            }
        };
        // SAFETY: one well-formed INPUT, its size given.
        unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
        match e {
            WIn::Button(_, down) | WIn::Key(_, down) | WIn::Char(_, down) => {
                let held = match e {
                    WIn::Button(b, _) => WIn::Button(b, true),
                    WIn::Key(k, _) => WIn::Key(k, true),
                    WIn::Char(c, _) => WIn::Char(c, true),
                    other => other,
                };
                self.held.retain(|h| *h != held);
                if down {
                    self.held.push(held);
                }
            }
            _ => {}
        }
    }
}

fn mouse(abs: (i32, i32), data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: abs.0,
                dy: abs.1,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

impl Capture for WinCapture {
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
        dpi_aware();
        let Some(win) = self.bounds() else { return };
        let screen = self.screen();
        let target = self.target_root();
        for e in map_input(events, self.size, win, virtual_desktop(), screen) {
            if let WIn::Move { at, .. } = e {
                let mut on = pointer_allowed(screen, Self::root_at(at), target);
                if !on && !screen {
                    // Covered: bring the shared window to the front once and look again.
                    if let WinTarget::Window(id) = self.target {
                        // SAFETY: a plain call on a handle.
                        unsafe {
                            let _ = SetForegroundWindow(hwnd(id));
                        }
                        on = pointer_allowed(screen, Self::root_at(at), target);
                    }
                }
                self.on_target = on;
            }
            let ok = if e.is_pointer() {
                self.on_target
            } else {
                keys_allowed(screen, Self::front_root(), target)
            };
            // A release is always let through, so nothing stays held down.
            let release = matches!(e, WIn::Button(_, false) | WIn::Key(_, false) | WIn::Char(_, false))
                && self.held.iter().any(|h| match (h, e) {
                    (WIn::Button(a, _), WIn::Button(b, _)) => *a == b,
                    (WIn::Key(a, _), WIn::Key(b, _)) => *a == b,
                    (WIn::Char(a, _), WIn::Char(b, _)) => *a == b,
                    _ => false,
                });
            if ok || release {
                self.send(e);
            }
        }
    }
    /// Let go of anything a viewer left held down.
    fn release(&mut self) {
        for h in std::mem::take(&mut self.held) {
            let up = match h {
                WIn::Button(b, _) => WIn::Button(b, false),
                WIn::Key(k, _) => WIn::Key(k, false),
                WIn::Char(c, _) => WIn::Char(c, false),
                other => other,
            };
            self.send(up);
        }
        self.held.clear();
        self.on_target = false;
    }
}

impl Drop for WinCapture {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn open(t: WinTarget) -> Option<Box<dyn Capture>> {
    if !status().0 {
        return None;
    }
    dpi_aware();
    let (w, h) = match t {
        WinTarget::Window(id) => {
            let h = hwnd(id);
            // Only what the picker would list (a guessed handle is refused).
            // SAFETY: a plain query on a handle.
            if !unsafe { IsWindow(Some(h)) }.as_bool() {
                return None;
            }
            let me = std::process::id();
            if pick(&[describe(h)], me).is_empty() {
                return None;
            }
            let r = window_rect(h)?;
            (r.w, r.h)
        }
        WinTarget::Screen => {
            let r = primary_monitor().1?;
            (r.w, r.h)
        }
    };
    let grab = Grabber::new(t)?;
    Some(Box::new(WinCapture {
        target: t,
        size: fit(w, h, MAX_W, MAX_H),
        grab: Mutex::new(grab),
        last: LastPicture::default(),
        held: vec![],
        on_target: false,
    }))
}
