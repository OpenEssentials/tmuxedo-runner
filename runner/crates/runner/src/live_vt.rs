//! Hardware H.264 on macOS through VideoToolbox (D-LV8).
//!
//! The frameworks are opened at run time (`dlopen`), not linked: release
//! runners for macOS are cross-built with zig, which has no Apple SDK to link
//! against, and a runner on a Mac without them simply offers no H.264. The
//! session asks for the **hardware** encoder only
//! (`RequireHardwareAcceleratedVideoEncoder`), so a Mac in a VM without one
//! falls back to VP8/VP9 rather than to a software H.264 encoder.
//!
//! VideoToolbox hands back AVCC (length-prefixed NAL units) with the
//! parameter sets in the format description; the viewer decodes Annex B
//! (start codes) with the SPS and PPS in front of every key frame, which
//! [`annex_b`] builds. That part is plain Rust and tested on every platform.

/// AVCC sample data (`nal_len`-byte big-endian lengths) to Annex B, with
/// `params` (SPS, PPS) in front. None when a length runs past the end.
pub fn annex_b(avcc: &[u8], nal_len: usize, params: &[&[u8]]) -> Option<Vec<u8>> {
    if !(1..=4).contains(&nal_len) {
        return None;
    }
    let mut out = Vec::with_capacity(avcc.len() + 32);
    for p in params {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(p);
    }
    let mut at = 0;
    while at < avcc.len() {
        let head = avcc.get(at..at + nal_len)?;
        let n = head.iter().fold(0usize, |n, &b| (n << 8) | b as usize);
        let nal = avcc.get(at + nal_len..at + nal_len + n)?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        at += nal_len + n;
    }
    Some(out)
}

#[cfg(target_os = "macos")]
pub use mac::open;

#[cfg(not(target_os = "macos"))]
pub fn open(_w: u32, _h: u32, _fps: u32) -> Option<Box<dyn crate::live_video::VideoEncoder>> {
    None
}

#[cfg(target_os = "macos")]
mod mac {
    use crate::live_video::{Chunk, VideoEncoder, I420};
    use std::ffi::{c_void, CString};
    use std::os::raw::c_char;
    use std::ptr::null;
    use std::sync::{Mutex, OnceLock};

    type Ref = *const c_void;
    type Status = i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime {
        value: i64,
        timescale: i32,
        flags: u32,
        epoch: i64,
    }
    const TIME_VALID: u32 = 1;
    const INVALID: CMTime = CMTime {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };

    const AVC1: u32 = u32::from_be_bytes(*b"avc1");
    /// kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange (`420v`).
    const NV12: u32 = u32::from_be_bytes(*b"420v");
    const SINT32: isize = 3; // kCFNumberSInt32Type

    type OutputFn = extern "C" fn(*mut c_void, *mut c_void, Status, u32, Ref);

    /// Every function and constant the encoder uses, looked up once.
    struct Vt {
        cf_release: unsafe extern "C" fn(Ref),
        cf_number: unsafe extern "C" fn(Ref, isize, *const c_void) -> Ref,
        cf_dict: unsafe extern "C" fn(Ref, *const Ref, *const Ref, isize, Ref, Ref) -> Ref,
        cf_dict_get: unsafe extern "C" fn(Ref, Ref) -> Ref,
        cf_array_count: unsafe extern "C" fn(Ref) -> isize,
        cf_array_get: unsafe extern "C" fn(Ref, isize) -> Ref,
        cf_bool_value: unsafe extern "C" fn(Ref) -> u8,
        key_callbacks: Ref,
        value_callbacks: Ref,
        cf_true: Ref,
        cf_false: Ref,

        pb_create: unsafe extern "C" fn(Ref, usize, usize, u32, Ref, *mut Ref) -> Status,
        pb_lock: unsafe extern "C" fn(Ref, u64) -> Status,
        pb_unlock: unsafe extern "C" fn(Ref, u64) -> Status,
        pb_plane: unsafe extern "C" fn(Ref, usize) -> *mut u8,
        pb_stride: unsafe extern "C" fn(Ref, usize) -> usize,

        sb_attachments: unsafe extern "C" fn(Ref, u8) -> Ref,
        sb_data: unsafe extern "C" fn(Ref) -> Ref,
        sb_format: unsafe extern "C" fn(Ref) -> Ref,
        bb_len: unsafe extern "C" fn(Ref) -> usize,
        bb_copy: unsafe extern "C" fn(Ref, usize, usize, *mut c_void) -> Status,
        h264_param: unsafe extern "C" fn(Ref, usize, *mut *const u8, *mut usize, *mut usize, *mut i32) -> Status,
        not_sync: Ref,

        session_create:
            unsafe extern "C" fn(Ref, i32, i32, u32, Ref, Ref, Ref, OutputFn, *mut c_void, *mut Ref) -> Status,
        set_property: unsafe extern "C" fn(Ref, Ref, Ref) -> Status,
        prepare: unsafe extern "C" fn(Ref) -> Status,
        encode_frame: unsafe extern "C" fn(Ref, Ref, CMTime, CMTime, Ref, *mut c_void, *mut u32) -> Status,
        complete: unsafe extern "C" fn(Ref, CMTime) -> Status,
        invalidate: unsafe extern "C" fn(Ref),
        require_hw: Ref,
        real_time: Ref,
        profile: Ref,
        baseline: Ref,
        reorder: Ref,
        max_key_interval: Ref,
        bit_rate: Ref,
        frame_rate: Ref,
        force_key: Ref,
    }

    // SAFETY: the table holds function pointers and immutable framework
    // constants, valid for the life of the process.
    unsafe impl Send for Vt {}
    unsafe impl Sync for Vt {}

    fn framework(name: &str) -> Option<*mut c_void> {
        let path = CString::new(format!("/System/Library/Frameworks/{name}.framework/{name}")).ok()?;
        // SAFETY: a NUL-terminated path; the handle is kept for the process.
        let h = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        (!h.is_null()).then_some(h)
    }

    fn sym(h: *mut c_void, name: &str) -> Option<*mut c_void> {
        let c = CString::new(name).ok()?;
        // SAFETY: a valid handle and a NUL-terminated name.
        let p = unsafe { libc::dlsym(h, c.as_ptr() as *const c_char) };
        (!p.is_null()).then_some(p)
    }

    /// A framework constant: the symbol is the address of a `CFTypeRef`.
    fn constant(h: *mut c_void, name: &str) -> Option<Ref> {
        // SAFETY: Apple's exported constants are initialised CFTypeRefs.
        sym(h, name)
            .map(|p| unsafe { *(p as *const Ref) })
            .filter(|r| !r.is_null())
    }

    // Every `f!` below names its signature where the pointer lands (the struct
    // field, or the `let`'s type), so repeating it in the transmute adds nothing.
    #[allow(clippy::missing_transmute_annotations)]
    fn load() -> Option<Vt> {
        let cf = framework("CoreFoundation")?;
        let cv = framework("CoreVideo")?;
        let cm = framework("CoreMedia")?;
        let vt = framework("VideoToolbox")?;
        macro_rules! f {
            ($h:expr, $n:literal) => {
                // SAFETY: the symbol is the C function named, with the
                // signature its field declares (Apple's headers).
                unsafe { std::mem::transmute::<*mut c_void, _>(sym($h, $n)?) }
            };
        }
        Some(Vt {
            cf_release: f!(cf, "CFRelease"),
            cf_number: f!(cf, "CFNumberCreate"),
            cf_dict: f!(cf, "CFDictionaryCreate"),
            cf_dict_get: f!(cf, "CFDictionaryGetValue"),
            cf_array_count: f!(cf, "CFArrayGetCount"),
            cf_array_get: f!(cf, "CFArrayGetValueAtIndex"),
            cf_bool_value: f!(cf, "CFBooleanGetValue"),
            key_callbacks: sym(cf, "kCFTypeDictionaryKeyCallBacks")?,
            value_callbacks: sym(cf, "kCFTypeDictionaryValueCallBacks")?,
            cf_true: constant(cf, "kCFBooleanTrue")?,
            cf_false: constant(cf, "kCFBooleanFalse")?,
            pb_create: f!(cv, "CVPixelBufferCreate"),
            pb_lock: f!(cv, "CVPixelBufferLockBaseAddress"),
            pb_unlock: f!(cv, "CVPixelBufferUnlockBaseAddress"),
            pb_plane: f!(cv, "CVPixelBufferGetBaseAddressOfPlane"),
            pb_stride: f!(cv, "CVPixelBufferGetBytesPerRowOfPlane"),
            sb_attachments: f!(cm, "CMSampleBufferGetSampleAttachmentsArray"),
            sb_data: f!(cm, "CMSampleBufferGetDataBuffer"),
            sb_format: f!(cm, "CMSampleBufferGetFormatDescription"),
            bb_len: f!(cm, "CMBlockBufferGetDataLength"),
            bb_copy: f!(cm, "CMBlockBufferCopyDataBytes"),
            h264_param: f!(cm, "CMVideoFormatDescriptionGetH264ParameterSetAtIndex"),
            not_sync: constant(cm, "kCMSampleAttachmentKey_NotSync")?,
            session_create: f!(vt, "VTCompressionSessionCreate"),
            set_property: f!(vt, "VTSessionSetProperty"),
            prepare: f!(vt, "VTCompressionSessionPrepareToEncodeFrames"),
            encode_frame: f!(vt, "VTCompressionSessionEncodeFrame"),
            complete: f!(vt, "VTCompressionSessionCompleteFrames"),
            invalidate: f!(vt, "VTCompressionSessionInvalidate"),
            require_hw: constant(
                vt,
                "kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder",
            )?,
            real_time: constant(vt, "kVTCompressionPropertyKey_RealTime")?,
            profile: constant(vt, "kVTCompressionPropertyKey_ProfileLevel")?,
            baseline: constant(vt, "kVTProfileLevel_H264_Baseline_AutoLevel")?,
            reorder: constant(vt, "kVTCompressionPropertyKey_AllowFrameReordering")?,
            max_key_interval: constant(vt, "kVTCompressionPropertyKey_MaxKeyFrameInterval")?,
            bit_rate: constant(vt, "kVTCompressionPropertyKey_AverageBitRate")?,
            frame_rate: constant(vt, "kVTCompressionPropertyKey_ExpectedFrameRate")?,
            force_key: constant(vt, "kVTEncodeFrameOptionKey_ForceKeyFrame")?,
        })
    }

    fn vt() -> Option<&'static Vt> {
        static VT: OnceLock<Option<Vt>> = OnceLock::new();
        VT.get_or_init(load).as_ref()
    }

    impl Vt {
        fn number(&self, v: i32) -> Ref {
            // SAFETY: CFNumberCreate copies the i32 it is pointed at.
            unsafe { (self.cf_number)(null(), SINT32, &v as *const i32 as *const c_void) }
        }
        fn dict(&self, key: Ref, value: Ref) -> Ref {
            // SAFETY: one key and one value, retained by the dictionary.
            unsafe { (self.cf_dict)(null(), &key, &value, 1, self.key_callbacks, self.value_callbacks) }
        }
    }

    /// What the output callback fills, behind a stable address.
    struct Out {
        vt: &'static Vt,
        chunks: Mutex<Vec<Chunk>>,
        failed: Mutex<Option<String>>,
    }

    extern "C" fn output(refcon: *mut c_void, _frame: *mut c_void, status: Status, _flags: u32, sb: Ref) {
        // SAFETY: refcon is the Box<Out> the session was created with, alive
        // until the session is invalidated.
        let out = unsafe { &*(refcon as *const Out) };
        let fail = |why: String| *out.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
        if status != 0 {
            return fail(format!("h264 encode status {status}"));
        }
        if sb.is_null() {
            return; // a dropped frame
        }
        match chunk(out.vt, sb) {
            Some(c) => out.chunks.lock().unwrap_or_else(|e| e.into_inner()).push(c),
            None => fail("h264 sample unreadable".into()),
        }
    }

    /// One encoded sample as an Annex B chunk.
    fn chunk(vt: &Vt, sb: Ref) -> Option<Chunk> {
        // SAFETY: sb is a valid CMSampleBuffer for the callback's duration;
        // every pointer below is checked before use.
        unsafe {
            let key = {
                let a = (vt.sb_attachments)(sb, 0);
                if a.is_null() || (vt.cf_array_count)(a) == 0 {
                    true
                } else {
                    let d = (vt.cf_array_get)(a, 0);
                    let v = (vt.cf_dict_get)(d, vt.not_sync);
                    v.is_null() || (vt.cf_bool_value)(v) == 0
                }
            };
            let bb = (vt.sb_data)(sb);
            if bb.is_null() {
                return None;
            }
            let len = (vt.bb_len)(bb);
            let mut data = vec![0u8; len];
            if (vt.bb_copy)(bb, 0, len, data.as_mut_ptr() as *mut c_void) != 0 {
                return None;
            }
            let fd = (vt.sb_format)(sb);
            let mut params: Vec<&[u8]> = Vec::new();
            let mut nal_len: i32 = 4;
            if key && !fd.is_null() {
                let mut count = 0usize;
                let (mut p, mut n) = (null(), 0usize);
                if (vt.h264_param)(fd, 0, &mut p, &mut n, &mut count, &mut nal_len) != 0 {
                    return None;
                }
                for i in 0..count {
                    if (vt.h264_param)(fd, i, &mut p, &mut n, null_mut(), null_mut()) != 0 || p.is_null() {
                        return None;
                    }
                    params.push(std::slice::from_raw_parts(p, n));
                }
            }
            let data = super::annex_b(&data, nal_len as usize, &params)?;
            Some(Chunk { key, data })
        }
    }

    fn null_mut<T>() -> *mut T {
        std::ptr::null_mut()
    }

    struct Encoder {
        vt: &'static Vt,
        session: Ref,
        out: Box<Out>,
        size: (u32, u32),
        fps: u32,
    }

    // SAFETY: the session is used from one thread at a time (the stream's
    // encoder thread owns the Encoder); VideoToolbox sessions are not tied to
    // the thread that made them.
    unsafe impl Send for Encoder {}

    fn session(vt: &'static Vt, out: &Out, w: u32, h: u32, fps: u32) -> Option<Ref> {
        let spec = vt.dict(vt.require_hw, vt.cf_true);
        let mut s: Ref = null();
        // SAFETY: valid dictionary, callback and refcon (out outlives the
        // session: Encoder invalidates the session before dropping out).
        let st = unsafe {
            (vt.session_create)(
                null(),
                w as i32,
                h as i32,
                AVC1,
                spec,
                null(),
                null(),
                output,
                out as *const Out as *mut c_void,
                &mut s,
            )
        };
        // SAFETY: spec came from CFDictionaryCreate.
        unsafe { (vt.cf_release)(spec) };
        if st != 0 || s.is_null() {
            return None;
        }
        let kbps = crate::live_video::kbps(w, h, fps) as i32;
        let set = |k: Ref, v: Ref| {
            // SAFETY: a live session, a property key and a CF value.
            unsafe { (vt.set_property)(s, k, v) };
        };
        set(vt.real_time, vt.cf_true);
        set(vt.profile, vt.baseline);
        set(vt.reorder, vt.cf_false);
        let nums = [
            (vt.max_key_interval, vt.number((fps * 4) as i32)),
            (vt.bit_rate, vt.number(kbps.saturating_mul(1000))),
            (vt.frame_rate, vt.number(fps as i32)),
        ];
        for (k, v) in nums {
            set(k, v);
            // SAFETY: from CFNumberCreate, retained by the session.
            unsafe { (vt.cf_release)(v) };
        }
        // SAFETY: a live session.
        unsafe { (vt.prepare)(s) };
        Some(s)
    }

    /// A hardware H.264 encoder, or None (no VideoToolbox, or no hardware
    /// encoder on this Mac).
    pub fn open(w: u32, h: u32, fps: u32) -> Option<Box<dyn VideoEncoder>> {
        let vt = vt()?;
        let out = Box::new(Out {
            vt,
            chunks: Mutex::new(Vec::new()),
            failed: Mutex::new(None),
        });
        let fps = fps.max(1);
        let session = session(vt, &out, w, h, fps)?;
        Some(Box::new(Encoder {
            vt,
            session,
            out,
            size: (w, h),
            fps,
        }))
    }

    impl Encoder {
        fn close(&mut self) {
            if !self.session.is_null() {
                // SAFETY: invalidate waits for callbacks, then release.
                unsafe {
                    (self.vt.invalidate)(self.session);
                    (self.vt.cf_release)(self.session);
                }
                self.session = null();
            }
        }

        fn buffer(&self, pic: &I420) -> Option<Ref> {
            let vt = self.vt;
            let (w, h) = (pic.width as usize, pic.height as usize);
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            if pic.y.len() < w * h || pic.u.len() < cw * ch || pic.v.len() < cw * ch {
                return None;
            }
            let mut pb: Ref = null();
            // SAFETY: CVPixelBufferCreate writes a new buffer to pb; the
            // planes are written within their reported strides while locked.
            unsafe {
                if (vt.pb_create)(null(), w, h, NV12, null(), &mut pb) != 0 || pb.is_null() {
                    return None;
                }
                if (vt.pb_lock)(pb, 0) != 0 {
                    (vt.cf_release)(pb);
                    return None;
                }
                let (y, ys) = ((vt.pb_plane)(pb, 0), (vt.pb_stride)(pb, 0));
                let (uv, uvs) = ((vt.pb_plane)(pb, 1), (vt.pb_stride)(pb, 1));
                if y.is_null() || uv.is_null() || ys < w || uvs < cw * 2 {
                    (vt.pb_unlock)(pb, 0);
                    (vt.cf_release)(pb);
                    return None;
                }
                for r in 0..h {
                    std::ptr::copy_nonoverlapping(pic.y[r * w..].as_ptr(), y.add(r * ys), w);
                }
                for r in 0..ch {
                    let row = std::slice::from_raw_parts_mut(uv.add(r * uvs), cw * 2);
                    for c in 0..cw {
                        row[c * 2] = pic.u[r * cw + c];
                        row[c * 2 + 1] = pic.v[r * cw + c];
                    }
                }
                (vt.pb_unlock)(pb, 0);
            }
            Some(pb)
        }
    }

    impl Drop for Encoder {
        fn drop(&mut self) {
            self.close();
        }
    }

    impl VideoEncoder for Encoder {
        fn codec(&self) -> &'static str {
            "h264"
        }

        fn encode(&mut self, pic: &I420, pts_ms: u64, key: bool) -> Result<Vec<Chunk>, String> {
            let mut key = key;
            if (pic.width, pic.height) != self.size {
                self.close();
                self.session = session(self.vt, &self.out, pic.width, pic.height, self.fps)
                    .ok_or("h264 encoder did not reopen")?;
                self.size = (pic.width, pic.height);
                key = true;
            }
            let pb = self.buffer(pic).ok_or("h264 picture buffer")?;
            let vt = self.vt;
            let pts = CMTime {
                value: pts_ms as i64,
                timescale: 1000,
                flags: TIME_VALID,
                epoch: 0,
            };
            let props = if key { vt.dict(vt.force_key, vt.cf_true) } else { null() };
            // SAFETY: a live session and pixel buffer; CompleteFrames returns
            // after the output callback has run for this picture.
            let st = unsafe {
                let st = (vt.encode_frame)(self.session, pb, pts, INVALID, props, null_mut(), null_mut());
                if st == 0 {
                    (vt.complete)(self.session, pts);
                }
                (vt.cf_release)(pb);
                if !props.is_null() {
                    (vt.cf_release)(props);
                }
                st
            };
            if st != 0 {
                return Err(format!("h264 encode status {st}"));
            }
            if let Some(why) = self.out.failed.lock().unwrap_or_else(|e| e.into_inner()).take() {
                return Err(why);
            }
            Ok(std::mem::take(
                &mut *self.out.chunks.lock().unwrap_or_else(|e| e.into_inner()),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avcc_becomes_annex_b_with_the_parameter_sets_in_front() {
        let sps = [0x67, 0x42, 0xc0, 0x1f];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        // Two NAL units with 4-byte lengths: an IDR slice and an SEI.
        let avcc = [0, 0, 0, 3, 0x65, 0x88, 0x84, 0, 0, 0, 2, 0x06, 0x05];
        let out = annex_b(&avcc, 4, &[&sps, &pps]).unwrap();
        let mut want = vec![0, 0, 0, 1];
        want.extend_from_slice(&sps);
        want.extend_from_slice(&[0, 0, 0, 1]);
        want.extend_from_slice(&pps);
        want.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0, 0, 0, 1, 0x06, 0x05]);
        assert_eq!(out, want);
        // A delta frame: no parameter sets; 2-byte lengths work too.
        assert_eq!(
            annex_b(&[0, 2, 0x41, 0x9a], 2, &[]).unwrap(),
            vec![0, 0, 0, 1, 0x41, 0x9a]
        );
    }

    #[test]
    fn a_length_past_the_end_or_a_bad_prefix_size_is_refused() {
        assert!(annex_b(&[0, 0, 0, 9, 0x65], 4, &[]).is_none());
        assert!(annex_b(&[0, 0], 4, &[]).is_none());
        assert!(annex_b(&[1, 0x65], 0, &[]).is_none());
        assert!(annex_b(&[], 4, &[]).unwrap().is_empty());
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn no_videotoolbox_off_a_mac() {
        assert!(open(16, 16, 5).is_none());
    }

    /// On a Mac with a hardware encoder: a key frame with SPS and PPS first,
    /// then deltas, and a forced key frame. Skipped where there is none (a
    /// macOS VM without the encoder).
    #[cfg(target_os = "macos")]
    #[test]
    fn videotoolbox_encodes_key_frames_with_parameter_sets() {
        use crate::live_video::I420;
        let Some(mut enc) = open(320, 240, 10) else {
            eprintln!("no hardware H.264 encoder here; skipped");
            return;
        };
        let pic = |n: u32| {
            let rgb: Vec<u8> = (0..320 * 240)
                .flat_map(|i| [(i + n * 7) as u8, (i / 320) as u8, n as u8])
                .collect();
            I420::from_rgb(320, 240, &rgb)
        };
        let types = |d: &[u8]| -> Vec<u8> {
            d.windows(5)
                .filter(|w| w[..4] == [0, 0, 0, 1])
                .map(|w| w[4] & 0x1f)
                .collect()
        };
        let first = enc.encode(&pic(0), 0, true).unwrap();
        assert!(first[0].key);
        let t = types(&first[0].data);
        assert!(t.starts_with(&[7, 8]), "SPS, PPS first: {t:?}");
        assert!(t.contains(&5), "an IDR slice: {t:?}");
        let mut keys = 0;
        for n in 1..6 {
            for c in enc.encode(&pic(n), n as u64 * 100, false).unwrap() {
                keys += c.key as u32;
            }
        }
        assert_eq!(keys, 0, "deltas only");
        let forced = enc.encode(&pic(6), 600, true).unwrap();
        assert!(forced.iter().any(|c| c.key && types(&c.data).starts_with(&[7, 8])));
        // A new size reopens on a key frame.
        let small = I420::from_rgb(160, 120, &vec![90; 160 * 120 * 3]);
        assert!(enc.encode(&small, 700, false).unwrap().iter().any(|c| c.key));
    }
}
