//! Hardware H.264 on Windows through Media Foundation (D-LV8).
//!
//! The `h264` seam in [`crate::live_video`] opens this after VideoToolbox
//! (macOS only). Only a **hardware** encoder transform is asked for
//! (`MFTEnumEx` with `MFT_ENUM_FLAG_HARDWARE`: the GPU's own, from Intel, AMD
//! or NVIDIA), so a PC without one (or a VM) keeps VP8/VP9 through libvpx
//! rather than falling to a software H.264 encoder. Baseline profile, low
//! latency, progressive NV12 in, Annex B out.
//!
//! Hardware transforms are asynchronous: they say when they want a picture
//! (`METransformNeedInput`) and when a chunk is ready
//! (`METransformHaveOutput`). [`open`]'s encoder answers both from
//! `encode` without a thread of its own, waiting a little for the chunk of the
//! picture it just gave so the stream stays live; a chunk that comes later
//! goes out with the next picture.
//!
//! The viewer decodes Annex B with the SPS and PPS in front of every key
//! frame (WebCodecs `avc1.42E01F`); [`Framer`] makes sure of that whatever
//! the encoder does (some put the parameter sets only in the media type's
//! sequence header). That part, and the NV12 packing, are plain Rust and
//! tested on every platform.

use crate::live_video::I420;

/// NAL unit types the framing looks at.
pub const NAL_IDR: u8 = 5;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
/// Access unit delimiters carry nothing the viewer needs.
pub const NAL_AUD: u8 = 9;

/// The NAL units of Annex B `data` (start codes of three or four bytes),
/// without their start codes or trailing zero bytes. Bytes before the first
/// start code are not a NAL unit and are skipped.
pub fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = vec![];
    for (n, &s) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(data.len());
        let mut nal = &data[s + 3..end];
        while let [rest @ .., 0] = nal {
            nal = rest;
        }
        if !nal.is_empty() {
            out.push(nal);
        }
    }
    out
}

/// A NAL unit's type (the low five bits of its first byte).
pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1f)
}

/// Turns the encoder's samples into the frames the viewer decodes: four-byte
/// start codes, no delimiters, and the last SPS and PPS in front of every key
/// frame that lacks them.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Framer {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl Framer {
    /// Remember the parameter sets in Annex B `data` (a sequence header or a
    /// sample).
    pub fn learn(&mut self, data: &[u8]) {
        for nal in nal_units(data) {
            match nal_type(nal) {
                NAL_SPS => self.sps = Some(nal.to_vec()),
                NAL_PPS => self.pps = Some(nal.to_vec()),
                _ => {}
            }
        }
    }

    /// One encoded sample as `(key, Annex B)`. None for a sample with no
    /// picture in it, or a key frame before any parameter sets are known
    /// (the viewer could not decode it).
    pub fn frame(&mut self, sample: &[u8]) -> Option<(bool, Vec<u8>)> {
        self.learn(sample);
        let nals: Vec<&[u8]> = nal_units(sample)
            .into_iter()
            .filter(|n| nal_type(n) != NAL_AUD)
            .collect();
        let has = |t: u8| nals.iter().any(|n| nal_type(n) == t);
        if !nals.iter().any(|n| matches!(nal_type(n), 1..=5)) {
            return None;
        }
        let key = has(NAL_IDR);
        let mut out = Vec::with_capacity(sample.len() + 64);
        if key && !(has(NAL_SPS) && has(NAL_PPS)) {
            let (sps, pps) = (self.sps.as_ref()?, self.pps.as_ref()?);
            for p in [sps, pps] {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(p);
            }
        }
        for n in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(n);
        }
        Some((key, out))
    }
}

/// `pic` as NV12 (the Y plane, then U and V interleaved), the encoder's
/// input. None when the planes do not match the size.
pub fn nv12(pic: &I420) -> Option<Vec<u8>> {
    let (w, h) = (pic.width as usize, pic.height as usize);
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    if pic.y.len() != w * h || pic.u.len() != cw * ch || pic.v.len() != cw * ch {
        return None;
    }
    let mut out = Vec::with_capacity(w * h + cw * ch * 2);
    out.extend_from_slice(&pic.y);
    for (u, v) in pic.u.iter().zip(&pic.v) {
        out.extend_from_slice(&[*u, *v]);
    }
    Some(out)
}

/// Two 32-bit values in one 64-bit attribute (`MF_MT_FRAME_SIZE`,
/// `MF_MT_FRAME_RATE`): `hi` in the upper half.
pub fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

/// Milliseconds as Media Foundation's 100-nanosecond units.
pub fn ticks(ms: u64) -> i64 {
    (ms as i64).saturating_mul(10_000)
}

/// One picture's duration at `fps`, in 100-nanosecond units.
pub fn frame_ticks(fps: u32) -> i64 {
    10_000_000 / fps.max(1) as i64
}

/// Join the process's multithreaded COM apartment, once. Every thread that
/// has not chosen an apartment then works in it, which Graphics.Capture's
/// free-threaded frame pool and Media Foundation both need.
#[cfg(windows)]
pub(crate) fn mta() -> bool {
    use std::sync::OnceLock;
    static MTA: OnceLock<bool> = OnceLock::new();
    // SAFETY: no arguments; the cookie is kept for the life of the process.
    *MTA.get_or_init(|| unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() }.is_ok())
}

#[cfg(windows)]
pub use mf::open;

/// No Media Foundation off Windows.
#[cfg(not(windows))]
pub fn open(_w: u32, _h: u32, _fps: u32) -> Option<Box<dyn crate::live_video::VideoEncoder>> {
    None
}

#[cfg(windows)]
mod mf {
    use super::{frame_ticks, nv12, pack, ticks, Framer};
    use crate::live_video::{kbps, Chunk, VideoEncoder, I420};
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};
    use windows::core::{Interface, GUID};
    use windows::Win32::Foundation::VARIANT_BOOL;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Variant::{VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4};

    /// How long `encode` waits for the encoder to ask for a picture.
    const NEED_WAIT: Duration = Duration::from_secs(1);
    /// How long it then waits for that picture's chunk.
    const OUT_WAIT: Duration = Duration::from_millis(40);

    fn started() -> bool {
        static STARTED: OnceLock<bool> = OnceLock::new();
        // SAFETY: plain values; Media Foundation stays started for the life of the process.
        *STARTED.get_or_init(|| super::mta() && unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.is_ok())
    }

    fn variant(vt: VARENUM, val: VARIANT_0_0_0) -> VARIANT {
        VARIANT {
            Anonymous: VARIANT_0 {
                Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                    vt,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: val,
                }),
            },
        }
    }

    fn set_u32(api: &ICodecAPI, key: &GUID, v: u32) -> bool {
        let v = variant(VT_UI4, VARIANT_0_0_0 { ulVal: v });
        // SAFETY: both pointers outlive the call; a VT_UI4 holds no resource to free.
        unsafe { api.SetValue(key, &v) }.is_ok()
    }

    fn set_bool(api: &ICodecAPI, key: &GUID, on: bool) -> bool {
        let v = variant(
            VT_BOOL,
            VARIANT_0_0_0 {
                boolVal: VARIANT_BOOL(if on { -1 } else { 0 }),
            },
        );
        // SAFETY: as in set_u32.
        unsafe { api.SetValue(key, &v) }.is_ok()
    }

    /// The first hardware H.264 encoder transform (NV12 in), best first.
    fn hardware_encoder() -> Option<IMFActivate> {
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        // SAFETY: the type infos outlive the call; list/n receive a CoTaskMemAlloc'd array.
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&input),
                Some(&output),
                &mut list,
                &mut n,
            )
        }
        .ok()?;
        if list.is_null() {
            return None;
        }
        // SAFETY: MFTEnumEx returned `n` entries; each is moved out once (the
        // rest released as they drop), then the array itself is freed.
        let first = unsafe {
            let all = std::slice::from_raw_parts_mut(list, n as usize);
            let mut first = None;
            for a in all.iter_mut() {
                let a = a.take();
                if first.is_none() {
                    first = a;
                }
            }
            CoTaskMemFree(Some(list as *const c_void));
            first
        };
        first
    }

    fn media_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> windows::core::Result<IMFMediaType> {
        // SAFETY: plain attribute writes on a fresh media type; the GUIDs outlive each call.
        unsafe {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps.max(1), 1))?;
            t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            Ok(t)
        }
    }

    struct Mf {
        activate: IMFActivate,
        mft: IMFTransform,
        /// An asynchronous (hardware) transform's events.
        events: Option<IMFMediaEventGenerator>,
        codec: Option<ICodecAPI>,
        framer: Framer,
        width: u32,
        height: u32,
        fps: u32,
        /// `METransformNeedInput`s not answered yet.
        need: u32,
        /// The transform allocates its output samples.
        provides: bool,
        out_size: u32,
    }

    // SAFETY: the encoder is used by one thread at a time (it lives in a
    // stream behind the live manager) and every interface is used from the
    // process's multithreaded apartment (super::mta).
    unsafe impl Send for Mf {}

    impl Mf {
        fn build(w: u32, h: u32, fps: u32) -> Option<Mf> {
            if !started() || w < 2 || h < 2 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
                return None;
            }
            let activate = hardware_encoder()?;
            // SAFETY: COM calls on interfaces this function owns; every
            // pointer passed outlives its call.
            unsafe {
                let mft: IMFTransform = activate.ActivateObject().ok()?;
                let attrs = mft.GetAttributes().ok();
                let async_ = attrs.as_ref().and_then(|a| a.GetUINT32(&MF_TRANSFORM_ASYNC).ok()) == Some(1);
                if async_ {
                    attrs.as_ref()?.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).ok()?;
                }
                let codec = mft.cast::<ICodecAPI>().ok();
                if let Some(c) = &codec {
                    set_bool(c, &CODECAPI_AVLowLatencyMode, true);
                }
                let out = media_type(&MFVideoFormat_H264, w, h, fps).ok()?;
                out.SetUINT32(&MF_MT_AVG_BITRATE, kbps(w, h, fps) * 1000).ok()?;
                out.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)
                    .ok()?;
                mft.SetOutputType(0, &out, 0).ok()?;
                let input = media_type(&MFVideoFormat_NV12, w, h, fps).ok()?;
                mft.SetInputType(0, &input, 0).ok()?;
                let mut me = Mf {
                    events: if async_ {
                        mft.cast::<IMFMediaEventGenerator>().ok()
                    } else {
                        None
                    },
                    activate,
                    mft,
                    codec,
                    framer: Framer::default(),
                    width: w,
                    height: h,
                    fps,
                    need: 0,
                    provides: false,
                    out_size: 0,
                };
                if async_ && me.events.is_none() {
                    return None;
                }
                me.output_changed().ok()?;
                me.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0).ok()?;
                me.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).ok()?;
                me.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).ok()?;
                Some(me)
            }
        }

        /// Read the output stream's needs and sequence header (after the
        /// output type is set or changed).
        fn output_changed(&mut self) -> windows::core::Result<()> {
            // SAFETY: COM calls on owned interfaces; the blob buffer is as long as asked for.
            unsafe {
                let info = self.mft.GetOutputStreamInfo(0)?;
                let can = (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
                self.provides = info.dwFlags & can != 0;
                self.out_size = info.cbSize.max(self.width * self.height * 3 / 2);
                if let Ok(t) = self.mft.GetOutputCurrentType(0) {
                    if let Ok(n) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                        let mut b = vec![0u8; n as usize];
                        if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut b, None).is_ok() {
                            self.framer.learn(&b);
                        }
                    }
                }
            }
            Ok(())
        }

        fn sample(&self, data: &[u8], pts_ms: u64) -> windows::core::Result<IMFSample> {
            // SAFETY: the buffer is locked for exactly `data.len()` bytes and unlocked before use.
            unsafe {
                let buf = MFCreateMemoryBuffer(data.len() as u32)?;
                let mut p: *mut u8 = std::ptr::null_mut();
                buf.Lock(&mut p, None, None)?;
                std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
                buf.Unlock()?;
                buf.SetCurrentLength(data.len() as u32)?;
                let s = MFCreateSample()?;
                s.AddBuffer(&buf)?;
                s.SetSampleTime(ticks(pts_ms))?;
                s.SetSampleDuration(frame_ticks(self.fps))?;
                Ok(s)
            }
        }

        /// Take one chunk out of the transform. False when it has none.
        fn pull(&mut self, out: &mut Vec<Chunk>) -> Result<bool, String> {
            for _ in 0..2 {
                let sample = if self.provides {
                    None
                } else {
                    // SAFETY: a fresh sample with one empty buffer of out_size bytes.
                    let s = unsafe {
                        let s = MFCreateSample().map_err(|e| e.message())?;
                        let b = MFCreateMemoryBuffer(self.out_size).map_err(|e| e.message())?;
                        s.AddBuffer(&b).map_err(|e| e.message())?;
                        s
                    };
                    Some(s)
                };
                let mut bufs = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                // SAFETY: bufs and status outlive the call; what the transform
                // puts in the buffer is taken (and released) below exactly once.
                let r = unsafe { self.mft.ProcessOutput(0, &mut bufs, &mut status) };
                let (sample, _events) = unsafe {
                    (
                        ManuallyDrop::take(&mut bufs[0].pSample),
                        ManuallyDrop::take(&mut bufs[0].pEvents),
                    )
                };
                match r {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(false),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        // SAFETY: the transform offers its new output type; set it back.
                        unsafe {
                            let t = self.mft.GetOutputAvailableType(0, 0).map_err(|e| e.message())?;
                            self.mft.SetOutputType(0, &t, 0).map_err(|e| e.message())?;
                        }
                        self.output_changed().map_err(|e| e.message())?;
                        continue;
                    }
                    Err(e) => return Err(format!("H.264 encoder: {}", e.message())),
                    Ok(()) => {}
                }
                let Some(sample) = sample else { return Ok(false) };
                // SAFETY: the buffer is locked for its current length and unlocked after the copy.
                let bytes = unsafe {
                    let b = sample.ConvertToContiguousBuffer().map_err(|e| e.message())?;
                    let mut p: *mut u8 = std::ptr::null_mut();
                    let mut len = 0u32;
                    b.Lock(&mut p, None, Some(&mut len)).map_err(|e| e.message())?;
                    let v = std::slice::from_raw_parts(p, len as usize).to_vec();
                    let _ = b.Unlock();
                    v
                };
                if let Some((key, data)) = self.framer.frame(&bytes) {
                    out.push(Chunk { key, data });
                }
                return Ok(true);
            }
            Ok(false)
        }

        /// Handle one pending event of an asynchronous transform. False
        /// when there was none.
        fn pump(&mut self, ev: &IMFMediaEventGenerator, out: &mut Vec<Chunk>) -> Result<bool, String> {
            // SAFETY: a non-blocking event read on an owned interface.
            let e = match unsafe { ev.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(false),
                Err(e) => return Err(format!("H.264 encoder: {}", e.message())),
            };
            // SAFETY: reading an owned event.
            let ty = unsafe { e.GetType() }.map_err(|e| e.message())? as i32;
            if ty == METransformNeedInput.0 {
                self.need += 1;
            } else if ty == METransformHaveOutput.0 {
                self.pull(out)?;
            } else if ty == MEError.0 {
                return Err("the H.264 encoder reported an error".into());
            }
            Ok(true)
        }
    }

    impl Drop for Mf {
        fn drop(&mut self) {
            // SAFETY: owned interfaces, shut down once.
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
                let _ = self.activate.ShutdownObject();
            }
        }
    }

    impl VideoEncoder for Mf {
        fn codec(&self) -> &'static str {
            "h264"
        }

        fn encode(&mut self, pic: &I420, pts_ms: u64, key: bool) -> Result<Vec<Chunk>, String> {
            let mut key = key;
            if (pic.width, pic.height) != (self.width, self.height) {
                // A new size: a fresh encoder at that size, from a key frame.
                *self = Mf::build(pic.width, pic.height, self.fps)
                    .ok_or("picture size changed and the H.264 encoder would not reopen")?;
                key = true;
            }
            let data = nv12(pic).ok_or("picture size changed")?;
            if key {
                if let Some(c) = &self.codec {
                    set_u32(c, &CODECAPI_AVEncVideoForceKeyFrame, 1);
                }
            }
            let sample = self.sample(&data, pts_ms).map_err(|e| e.message())?;
            let mut out = vec![];
            match self.events.clone() {
                Some(ev) => {
                    let until = Instant::now() + NEED_WAIT;
                    while self.need == 0 {
                        if !self.pump(&ev, &mut out)? {
                            if Instant::now() >= until {
                                return Err("the H.264 encoder stopped asking for pictures".into());
                            }
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                    // SAFETY: the transform asked for a picture; the sample is owned.
                    unsafe { self.mft.ProcessInput(0, &sample, 0) }
                        .map_err(|e| format!("H.264 encoder: {}", e.message()))?;
                    self.need -= 1;
                    let until = Instant::now() + OUT_WAIT;
                    while out.is_empty() && Instant::now() < until {
                        if !self.pump(&ev, &mut out)? {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                    while self.pump(&ev, &mut out)? {}
                }
                None => {
                    // SAFETY: a synchronous transform; the sample is owned.
                    unsafe { self.mft.ProcessInput(0, &sample, 0) }
                        .map_err(|e| format!("H.264 encoder: {}", e.message()))?;
                    while self.pull(&mut out)? {}
                }
            }
            Ok(out)
        }
    }

    pub fn open(w: u32, h: u32, fps: u32) -> Option<Box<dyn VideoEncoder>> {
        Mf::build(w, h, fps).map(|e| Box::new(e) as Box<dyn VideoEncoder>)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0x8c];
    const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x21];
    const P: &[u8] = &[0x41, 0x9a, 0x02];
    const AUD: &[u8] = &[0x09, 0xf0];

    fn annex(nals: &[&[u8]], four: bool) -> Vec<u8> {
        let mut v = vec![];
        for n in nals {
            if four {
                v.extend_from_slice(&[0, 0, 0, 1]);
            } else {
                v.extend_from_slice(&[0, 0, 1]);
            }
            v.extend_from_slice(n);
        }
        v
    }

    #[test]
    fn nal_units_split_on_three_and_four_byte_start_codes() {
        let mut data = vec![0xff];
        data.extend(annex(&[SPS], true));
        data.extend(annex(&[PPS, IDR], false));
        // A trailing zero byte belongs to no NAL.
        data.push(0);
        let got = nal_units(&data);
        assert_eq!(got, vec![SPS, PPS, IDR]);
        assert_eq!(got.iter().map(|n| nal_type(n)).collect::<Vec<_>>(), [7, 8, 5]);
        assert!(nal_units(&[]).is_empty());
        assert!(nal_units(&[1, 2, 3]).is_empty());
        assert!(nal_units(&[0, 0, 1]).is_empty());
        // The IDR's own 0x00 inside it is kept (only trailing zeros go).
        assert_eq!(nal_units(&annex(&[IDR, P], true)), vec![IDR, P]);
    }

    #[test]
    fn key_frames_carry_the_parameter_sets_with_four_byte_start_codes() {
        let mut f = Framer::default();
        // A key frame before any parameter sets: undecodable, held back.
        assert_eq!(f.frame(&annex(&[IDR], false)), None);
        // The sequence header from the media type.
        f.learn(&annex(&[SPS, PPS], false));
        let (key, data) = f.frame(&annex(&[AUD, IDR], false)).unwrap();
        assert!(key);
        assert_eq!(data, annex(&[SPS, PPS, IDR], true));
        // A delta: as is, no delimiter.
        let (key, data) = f.frame(&annex(&[AUD, P], false)).unwrap();
        assert!(!key);
        assert_eq!(data, annex(&[P], true));
        // A key frame that has its own: not doubled, and the new ones are kept.
        let sps2: &[u8] = &[0x67, 0x42, 0xc0, 0x28];
        let (_, data) = f.frame(&annex(&[sps2, PPS, IDR], true)).unwrap();
        assert_eq!(data, annex(&[sps2, PPS, IDR], true));
        let (_, data) = f.frame(&annex(&[IDR], true)).unwrap();
        assert_eq!(data, annex(&[sps2, PPS, IDR], true));
        // Nothing to show: no frame.
        assert_eq!(f.frame(&annex(&[AUD], true)), None);
        assert_eq!(f.frame(&annex(&[SPS, PPS], true)), None);
    }

    #[test]
    fn nv12_interleaves_the_chroma_after_the_luma() {
        let pic = I420 {
            width: 4,
            height: 2,
            y: (0..8).collect(),
            u: vec![100, 101],
            v: vec![200, 201],
        };
        assert_eq!(
            nv12(&pic).unwrap(),
            [0, 1, 2, 3, 4, 5, 6, 7, 100, 200, 101, 201].to_vec()
        );
        let mut bad = pic.clone();
        bad.v.pop();
        assert_eq!(nv12(&bad), None);
        // From RGB through the shared I420 conversion: sizes line up.
        let p = I420::from_rgb(320, 180, &[]);
        assert_eq!(nv12(&p).unwrap().len(), 320 * 180 * 3 / 2);
    }

    #[test]
    fn media_foundation_units() {
        assert_eq!(pack(1280, 720), (1280u64 << 32) | 720);
        assert_eq!(pack(8, 1) >> 32, 8);
        assert_eq!(ticks(1500), 15_000_000);
        assert_eq!(frame_ticks(8), 1_250_000);
        assert_eq!(frame_ticks(0), 10_000_000);
    }

    #[cfg(not(windows))]
    #[test]
    fn no_media_foundation_off_windows() {
        assert!(open(320, 180, 8).is_none());
    }
}
