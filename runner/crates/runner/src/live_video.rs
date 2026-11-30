//! Video encoding for live view (docs/design/live-view.md §3.2, D-LV8).
//!
//! The order of preference is fixed by the owner's decision D-LV8: a
//! platform **H.264** encoder where the machine has one (VideoToolbox,
//! Media Foundation, VAAPI/NVENC), else **VP8/VP9 in software** through
//! libvpx, else still pictures. No software H.264 encoder is ever shipped.
//!
//! What a stream uses is negotiated at `live.open`: the viewer lists the
//! codecs it decodes (`codecs`), [`available`] lists what this runner can
//! encode, and [`tmuxedo_protocol::live::pick_codec`] picks the best of both.
//!
//! An encoder is a [`VideoEncoder`]; [`open`] builds one by codec name. To add
//! a platform H.264 encoder, implement [`VideoEncoder`] for it, report
//! `"h264"` from [`available`] when the platform has one, and build it in
//! [`open`] (see the `h264` seam below). Frames carry the codec tag, so a
//! stream whose encoder fails falls back to stills without a reopen.
//!
//! libvpx comes in only with the `vpx` cargo feature and only where
//! pkg-config finds it (build.rs sets `cfg(tmuxedo_vpx)`); otherwise
//! [`available`] is empty and every stream sends stills.

/// One picture in I420 (Y plane, then quarter-size U and V), rows packed.
#[derive(Debug, Clone, PartialEq)]
pub struct I420 {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

/// BT.601 limited range, integer: RGB → (Y, Cb, Cr).
fn yuv(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let (r, g, b) = (r as i32, g as i32, b as i32);
    let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
    let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
    let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
    (y.clamp(0, 255) as u8, u.clamp(0, 255) as u8, v.clamp(0, 255) as u8)
}

impl I420 {
    /// From palette indices (row-major, top row first) and an RGB palette
    /// (three bytes an entry; an index past its end is black). Chroma is the
    /// top-left pixel of each 2×2 block.
    pub fn from_palette(width: u32, height: u32, px: &[u8], palette: &[u8]) -> I420 {
        let lut: Vec<(u8, u8, u8)> = (0..256)
            .map(|i| {
                let c = palette.get(i * 3..i * 3 + 3).unwrap_or(&[0, 0, 0]);
                yuv(c[0], c[1], c[2])
            })
            .collect();
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut y = vec![16u8; w * h];
        let mut u = vec![128u8; cw * ch];
        let mut v = vec![128u8; cw * ch];
        for row in 0..h {
            for col in 0..w {
                let (ly, lu, lv) = lut[px.get(row * w + col).copied().unwrap_or(0) as usize];
                y[row * w + col] = ly;
                if row % 2 == 0 && col % 2 == 0 {
                    u[(row / 2) * cw + col / 2] = lu;
                    v[(row / 2) * cw + col / 2] = lv;
                }
            }
        }
        I420 { width, height, y, u, v }
    }

    /// From packed RGB (row-major, top row first; missing pixels are
    /// black). Chroma is the top-left pixel of each 2×2 block.
    pub fn from_rgb(width: u32, height: u32, rgb: &[u8]) -> I420 {
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut y = vec![16u8; w * h];
        let mut u = vec![128u8; cw * ch];
        let mut v = vec![128u8; cw * ch];
        for row in 0..h {
            for col in 0..w {
                let i = (row * w + col) * 3;
                let c = rgb.get(i..i + 3).unwrap_or(&[0, 0, 0]);
                let (ly, lu, lv) = yuv(c[0], c[1], c[2]);
                y[row * w + col] = ly;
                if row % 2 == 0 && col % 2 == 0 {
                    u[(row / 2) * cw + col / 2] = lu;
                    v[(row / 2) * cw + col / 2] = lv;
                }
            }
        }
        I420 { width, height, y, u, v }
    }
}

/// One encoded chunk: a key frame or a delta.
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub key: bool,
    pub data: Vec<u8>,
}

/// A video encoder for one stream.
pub trait VideoEncoder: Send {
    /// The codec name (`vp8`, `vp9`, `h264`), as in
    /// [`tmuxedo_protocol::live::VIDEO_CODECS`].
    fn codec(&self) -> &'static str;
    /// Encode one picture taken at `pts_ms` (milliseconds since the stream
    /// opened). `key` forces a key frame. Usually one chunk; none while the
    /// encoder buffers. A picture of another size than the last (the viewer's
    /// panel was resized, crate::live_adapt) restarts the encoder at that
    /// size on a key frame. An error ends the encoder (the stream goes to
    /// stills).
    fn encode(&mut self, pic: &I420, pts_ms: u64, key: bool) -> Result<Vec<Chunk>, String>;
}

/// The video codecs this runner can encode now, best first. Probed once (an
/// encoder is opened and closed), so a library that is present but broken
/// is not offered.
pub fn available() -> Vec<&'static str> {
    use std::sync::OnceLock;
    static AVAILABLE: OnceLock<Vec<&'static str>> = OnceLock::new();
    AVAILABLE
        .get_or_init(|| {
            let mut out = h264::available();
            for c in ["vp9", "vp8"] {
                if vpx::open(c, 16, 16, 5).is_some() {
                    out.push(c);
                }
            }
            out
        })
        .clone()
}

/// An encoder for `codec` at `width`×`height`, `fps` pictures a second, or
/// None when this runner cannot encode it.
pub fn open(codec: &str, width: u32, height: u32, fps: u32) -> Option<Box<dyn VideoEncoder>> {
    match codec {
        "h264" => h264::open(width, height, fps),
        "vp8" | "vp9" => vpx::open(codec, width, height, fps),
        _ => None,
    }
}

/// About 2 bits a pixel a second at the stream's size: plenty for a screen,
/// capped so a big window cannot flood the relay.
#[cfg_attr(not(any(tmuxedo_vpx, target_os = "macos", windows)), allow(dead_code))]
pub(crate) fn kbps(w: u32, h: u32, fps: u32) -> u32 {
    ((w as u64 * h as u64 * fps.max(1) as u64 / 4000) as u32).clamp(150, 4000)
}

/// The platform H.264 seam (D-LV8). VideoToolbox on macOS
/// ([`crate::live_vt`]) and Media Foundation on Windows ([`crate::live_mf`]),
/// both hardware only; VAAPI/NVENC on Linux are not built yet. `"h264"` is
/// reported from `available` only when the hardware encoder opens. The frames are Annex B (codec tag
/// [`tmuxedo_protocol::live::CODEC_H264`]) and the viewer decodes them with
/// WebCodecs `avc1.42E01F`. Never a software H.264 encoder.
mod h264 {
    use super::VideoEncoder;

    pub(super) fn available() -> Vec<&'static str> {
        // TODO(D-LV8): VAAPI / NVENC. Probed at a size every hardware
        // encoder takes (some refuse very small pictures).
        if open(320, 180, 5).is_some() {
            vec!["h264"]
        } else {
            vec![]
        }
    }

    pub(super) fn open(w: u32, h: u32, fps: u32) -> Option<Box<dyn VideoEncoder>> {
        crate::live_vt::open(w, h, fps).or_else(|| crate::live_mf::open(w, h, fps))
    }
}

#[cfg(not(tmuxedo_vpx))]
mod vpx {
    pub(super) fn open(_codec: &str, _w: u32, _h: u32, _fps: u32) -> Option<Box<dyn super::VideoEncoder>> {
        None
    }
}

#[cfg(tmuxedo_vpx)]
mod vpx {
    //! VP8/VP9 through the system libvpx, by way of `csrc/vpx_shim.c`.
    use super::{kbps, Chunk, VideoEncoder, I420};
    use std::ffi::c_void;

    #[repr(C)]
    struct Raw {
        _p: [u8; 0],
    }

    type Sink = extern "C" fn(user: *mut c_void, data: *const u8, len: usize, key: i32);

    extern "C" {
        fn tmx_vpx_open(vp9: i32, w: u32, h: u32, fps: u32, kbps: u32) -> *mut Raw;
        fn tmx_vpx_encode(
            e: *mut Raw,
            y: *const u8,
            u: *const u8,
            v: *const u8,
            pts_ms: i64,
            force_key: i32,
            sink: Sink,
            user: *mut c_void,
        ) -> i32;
        fn tmx_vpx_close(e: *mut Raw);
    }

    struct Vpx {
        raw: *mut Raw,
        codec: &'static str,
        width: u32,
        height: u32,
        fps: u32,
    }

    // SAFETY: the encoder is used by one thread at a time (it lives in a
    // stream behind the live manager); libvpx contexts are not shared.
    unsafe impl Send for Vpx {}

    impl Drop for Vpx {
        fn drop(&mut self) {
            // SAFETY: raw came from tmx_vpx_open and is closed once.
            unsafe { tmx_vpx_close(self.raw) }
        }
    }

    extern "C" fn collect(user: *mut c_void, data: *const u8, len: usize, key: i32) {
        // SAFETY: user is the &mut Vec<Chunk> passed below, alive for the call;
        // data/len is libvpx's packet, valid until the next libvpx call.
        let out = unsafe { &mut *(user as *mut Vec<Chunk>) };
        let data = unsafe { std::slice::from_raw_parts(data, len) }.to_vec();
        out.push(Chunk { key: key != 0, data });
    }

    pub(super) fn open(codec: &str, w: u32, h: u32, fps: u32) -> Option<Box<dyn VideoEncoder>> {
        let (vp9, codec) = match codec {
            "vp8" => (0, "vp8"),
            "vp9" => (1, "vp9"),
            _ => return None,
        };
        // SAFETY: plain values in; NULL on failure.
        let raw = unsafe { tmx_vpx_open(vp9, w, h, fps, kbps(w, h, fps)) };
        if raw.is_null() {
            return None;
        }
        Some(Box::new(Vpx {
            raw,
            codec,
            width: w,
            height: h,
            fps,
        }))
    }

    impl VideoEncoder for Vpx {
        fn codec(&self) -> &'static str {
            self.codec
        }

        fn encode(&mut self, pic: &I420, pts_ms: u64, key: bool) -> Result<Vec<Chunk>, String> {
            let mut key = key;
            if (pic.width, pic.height) != (self.width, self.height) {
                // A new size: a fresh encoder at that size, from a key frame.
                let vp9 = (self.codec == "vp9") as i32;
                let (w, h, fps) = (pic.width, pic.height, self.fps);
                // SAFETY: plain values in; NULL on failure.
                let raw = unsafe { tmx_vpx_open(vp9, w, h, fps, kbps(w, h, fps)) };
                if raw.is_null() {
                    return Err("picture size changed and the encoder would not reopen".into());
                }
                // SAFETY: the old raw came from tmx_vpx_open and is closed once.
                unsafe { tmx_vpx_close(self.raw) };
                self.raw = raw;
                (self.width, self.height) = (w, h);
                key = true;
            }
            let (cw, ch) = (pic.width.div_ceil(2) as usize, pic.height.div_ceil(2) as usize);
            if pic.y.len() != (pic.width * pic.height) as usize || pic.u.len() != cw * ch || pic.v.len() != cw * ch {
                return Err("picture size changed".into());
            }
            let mut out: Vec<Chunk> = vec![];
            // SAFETY: the planes have the sizes the shim reads (checked
            // above); out outlives the call and collect only pushes to it.
            let rc = unsafe {
                tmx_vpx_encode(
                    self.raw,
                    pic.y.as_ptr(),
                    pic.u.as_ptr(),
                    pic.v.as_ptr(),
                    pts_ms as i64,
                    key as i32,
                    collect,
                    &mut out as *mut Vec<Chunk> as *mut c_void,
                )
            };
            if rc != 0 {
                return Err(format!("{} encode failed", self.codec));
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_to_i420_is_bt601_limited_range() {
        // 3×3: odd sizes round the chroma planes up.
        let palette = [0, 0, 0, 255, 255, 255, 255, 0, 0];
        let px = [0, 1, 2, 1, 1, 1, 2, 2, 2];
        let p = I420::from_palette(3, 3, &px, &palette);
        assert_eq!((p.y.len(), p.u.len(), p.v.len()), (9, 4, 4));
        assert_eq!(&p.y[..3], &[16, 235, 82]);
        // Chroma from the top-left of each 2×2 block: black, red; red, red.
        assert_eq!(p.u, vec![128, 90, 90, 90]);
        assert_eq!(p.v, vec![128, 240, 240, 240]);
    }

    #[test]
    fn unknown_codecs_open_nothing_and_h264_only_on_a_mac_or_windows() {
        assert!(open("av1", 16, 16, 5).is_none());
        if !cfg!(any(target_os = "macos", windows)) {
            assert!(open("h264", 16, 16, 5).is_none());
            assert!(!available().contains(&"h264"));
        }
    }

    #[cfg(tmuxedo_vpx)]
    #[test]
    fn vp8_encodes_a_key_frame_then_deltas_and_a_forced_key() {
        assert!(available().contains(&"vp8"));
        let pal = crate::live::palette_rgb();
        let mut e = open("vp8", 320, 180, 5).expect("vp8 opens");
        let mut keys = vec![];
        for f in 0..4u64 {
            let px = crate::live::test_pixels(320, 180, f, &[], None);
            let pic = I420::from_palette(320, 180, &px, &pal);
            let out = e.encode(&pic, f * 200, f == 3).expect("encodes");
            assert_eq!(out.len(), 1);
            // A VP8 key frame starts with the start code 9d 01 2a at byte 3.
            if out[0].key {
                assert_eq!(&out[0].data[3..6], &[0x9d, 0x01, 0x2a]);
            }
            keys.push(out[0].key);
        }
        assert_eq!(keys, vec![true, false, false, true]);
        // A smaller picture (the viewer's panel shrank): a fresh key frame at that size.
        let px = crate::live::test_pixels(160, 90, 4, &[], None);
        let out = e
            .encode(&I420::from_palette(160, 90, &px, &pal), 1000, false)
            .expect("resizes");
        assert!(out[0].key);
        // A key frame carries its size: width and height, 14 bits each, after the start code.
        assert_eq!(u16::from_le_bytes([out[0].data[6], out[0].data[7]]) & 0x3fff, 160);
        assert_eq!(u16::from_le_bytes([out[0].data[8], out[0].data[9]]) & 0x3fff, 90);
        // Planes that do not match the size are refused.
        let mut bad = I420::from_palette(16, 16, &[0; 256], &pal);
        bad.y.pop();
        assert!(e.encode(&bad, 1200, false).is_err());
    }
}

/// D-LV4 (docs/design/live-view.md): what software encoding costs. Run by hand:
/// `cargo test -p tmuxedo-runner --features vpx --release --lib measure_encode_cost -- --ignored --nocapture`.
/// Prints CPU milliseconds per picture (user + system, this process) and the
/// share of one core at the live frame rate, for a busy 1280×720 picture.
// Unix: CPU time from getrusage.
#[cfg(all(test, unix))]
mod measure {
    use super::*;

    fn cpu_ms() -> f64 {
        let mut u: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut u) };
        let t = |v: libc::timeval| v.tv_sec as f64 * 1e3 + v.tv_usec as f64 / 1e3;
        t(u.ru_utime) + t(u.ru_stime)
    }

    /// A screen-like picture that changes a little each frame: bands of text-ish
    /// noise with a moving block (a cursor, a scrolling log).
    fn picture(w: u32, h: u32, n: u32) -> Vec<u8> {
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 3) as usize;
                let text = ((x / 7 + (y + n * 2) / 13) * 2654435761u32) >> 29 == 0 && y % 13 < 9;
                let block = (x + n * 9) % w < 120 && y > 300 && y < 420;
                let v = if block {
                    230
                } else if text {
                    200
                } else {
                    24
                };
                rgb[i..i + 3].copy_from_slice(&[v, v, if block { 40 } else { v }]);
            }
        }
        rgb
    }

    #[test]
    #[ignore]
    fn measure_encode_cost() {
        let (w, h, fps, frames) = (1280, 720, crate::live_window::FPS, 120u32);
        let pics: Vec<I420> = (0..frames).map(|n| I420::from_rgb(w, h, &picture(w, h, n))).collect();
        for codec in available() {
            let Some(mut enc) = open(codec, w, h, fps) else {
                continue;
            };
            let (t0, mut bytes) = (cpu_ms(), 0usize);
            for (n, p) in pics.iter().enumerate() {
                for c in enc.encode(p, n as u64 * 1000 / fps as u64, n == 0).unwrap() {
                    bytes += c.data.len();
                }
            }
            let per = (cpu_ms() - t0) / frames as f64;
            println!(
                "{codec} {w}x{h}@{fps}: {per:.1} ms CPU a picture = {:.0}% of one core; {:.0} kbit/s",
                per * fps as f64 / 10.0,
                bytes as f64 * 8.0 / 1000.0 / (frames as f64 / fps as f64)
            );
        }
    }
}
