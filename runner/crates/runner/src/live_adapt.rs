//! Adaptive picture for live view (docs/protocol.md "Live view", design
//! §3.2): the frame-rate controller and the fit-to-size scaling.
//!
//! - **Size.** The viewer says how big its picture shows, in device pixels
//!   (`live.open {fit}`, `live.adapt {fit}`); the stream sends pictures of
//!   [`tmuxedo_protocol::live::fit_size`], never above the source. Scaling is
//!   nearest-neighbour on palette indices ([`scale_px`]), which keeps text
//!   crisp and costs one lookup a pixel.
//! - **Frame rate.** [`RateCtl`] lowers the rate when frames back up (the
//!   runner's outbound queue dropped a picture, encoding took most of the
//!   frame's time, or the viewer reports its pictures arrive late) and raises
//!   it again once things stay clear: a quarter down at most once a second,
//!   one frame a second up after two clear seconds, always between
//!   [`FPS_MIN`] (or the source's rate when lower) and the source's rate
//!   (at most [`FPS_MAX`]).

use std::time::{Duration, Instant};

use tmuxedo_protocol::live::{FPS_MAX, FPS_MIN, LAG_HIGH_MS, LAG_LOW_MS, LAG_REPORT_MS};

/// What one beat of a stream said about the conditions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// Frames back up: slow down.
    Congested,
    /// Plenty of room: may speed up after a while.
    Clear,
    /// Neither: hold the rate.
    Hold,
}

/// The gap between two slow-downs.
const DOWN_GAP: Duration = Duration::from_secs(1);
/// How long it must stay clear before one more frame a second.
const UP_AFTER: Duration = Duration::from_secs(2);
/// A viewer's lag report counts for this long (it reports every
/// [`LAG_REPORT_MS`]; one missed report is fine).
const LAG_FRESH: Duration = Duration::from_millis(LAG_REPORT_MS * 5 / 2);

/// One stream's frame rate.
#[derive(Debug, Clone)]
pub struct RateCtl {
    fps: u32,
    min: u32,
    max: u32,
    last_down: Option<Instant>,
    clear_since: Option<Instant>,
}

impl RateCtl {
    /// For a source that draws `source_fps` pictures a second: starts there
    /// (at most [`FPS_MAX`]).
    pub fn new(source_fps: u32) -> Self {
        let max = source_fps.clamp(1, FPS_MAX);
        Self {
            fps: max,
            min: FPS_MIN.min(max),
            max,
            last_down: None,
            clear_since: None,
        }
    }

    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// The time between two pictures now.
    pub fn interval(&self) -> Duration {
        Duration::from_millis(1000 / self.fps.max(1) as u64)
    }

    /// Take one beat's signal; returns the frame rate from now on.
    pub fn observe(&mut self, now: Instant, s: Signal) -> u32 {
        match s {
            Signal::Congested => {
                self.clear_since = None;
                if self.last_down.is_none_or(|t| now.duration_since(t) >= DOWN_GAP) {
                    self.last_down = Some(now);
                    // A quarter less, at least one frame.
                    let down = (self.fps / 4).max(1);
                    self.fps = self.fps.saturating_sub(down).max(self.min);
                }
            }
            Signal::Clear => {
                let since = *self.clear_since.get_or_insert(now);
                if self.fps < self.max && now.duration_since(since) >= UP_AFTER {
                    self.fps += 1;
                    self.clear_since = Some(now);
                }
            }
            Signal::Hold => self.clear_since = None,
        }
        self.fps
    }
}

/// The signal of one beat: `dropped` (the outbound queue lost a picture
/// since the last beat), how long the picture took to make (`encode`)
/// against the frame's time at `fps`, and the viewer's last `lag` report
/// (ms, and when it came; stale reports are ignored).
pub fn signal(dropped: bool, encode: Duration, fps: u32, lag: Option<(u32, Instant)>, now: Instant) -> Signal {
    let budget = Duration::from_millis(1000 / fps.max(1) as u64);
    let lag = lag
        .filter(|(_, at)| now.duration_since(*at) <= LAG_FRESH)
        .map(|(l, _)| l);
    if dropped || encode * 5 > budget * 4 || lag.is_some_and(|l| l > LAG_HIGH_MS) {
        Signal::Congested
    } else if encode * 2 <= budget && lag.is_none_or(|l| l <= LAG_LOW_MS) {
        Signal::Clear
    } else {
        Signal::Hold
    }
}

/// Scale a `w`×`h` picture of palette indices (row-major, top row first) to
/// `nw`×`nh`, nearest neighbour. The same size comes back unchanged.
pub fn scale_px(px: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    scale(px, w, h, nw, nh, 1)
}

/// [`scale_px`] for true colour: three bytes (R, G, B) a pixel.
pub fn scale_rgb(rgb: &[u8], w: u32, h: u32, nw: u32, nh: u32) -> Vec<u8> {
    scale(rgb, w, h, nw, nh, 3)
}

fn scale(px: &[u8], w: u32, h: u32, nw: u32, nh: u32, bpp: usize) -> Vec<u8> {
    if (w, h) == (nw, nh) || w == 0 || h == 0 {
        return px.to_vec();
    }
    let (w, h, nw, nh) = (w as usize, h as usize, nw as usize, nh as usize);
    let cols: Vec<usize> = (0..nw)
        .map(|x| (x * w + w / 2) / nw.max(1))
        .map(|x| x.min(w - 1))
        .collect();
    let mut out = Vec::with_capacity(nw * nh * bpp);
    for y in 0..nh {
        let sy = ((y * h + h / 2) / nh.max(1)).min(h - 1);
        let row = &px[sy * w * bpp..(sy + 1) * w * bpp];
        for &x in &cols {
            out.extend_from_slice(&row[x * bpp..(x + 1) * bpp]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_at_the_source_rate_capped_at_the_max() {
        assert_eq!(RateCtl::new(60).fps(), FPS_MAX);
        assert_eq!(RateCtl::new(12).fps(), 12);
        // A slow source never goes below its own rate or above it.
        let mut r = RateCtl::new(3);
        let t = Instant::now();
        assert_eq!(r.observe(t, Signal::Congested), 3);
        assert_eq!(r.observe(t + Duration::from_secs(9), Signal::Clear), 3);
        assert_eq!(r.interval(), Duration::from_millis(333));
    }

    #[test]
    fn backs_off_at_most_once_a_second_down_to_the_min() {
        let mut r = RateCtl::new(30);
        let t = Instant::now();
        assert_eq!(r.observe(t, Signal::Congested), 23);
        // Within the gap: no second cut.
        assert_eq!(r.observe(t + Duration::from_millis(500), Signal::Congested), 23);
        let mut at = t;
        for _ in 0..20 {
            at += DOWN_GAP;
            r.observe(at, Signal::Congested);
        }
        assert_eq!(r.fps(), FPS_MIN);
    }

    #[test]
    fn climbs_back_one_frame_after_two_clear_seconds_and_hold_resets() {
        let mut r = RateCtl::new(30);
        let t = Instant::now();
        r.observe(t, Signal::Congested);
        assert_eq!(r.fps(), 23);
        assert_eq!(r.observe(t + Duration::from_millis(100), Signal::Clear), 23);
        assert_eq!(r.observe(t + Duration::from_millis(2099), Signal::Clear), 23);
        assert_eq!(r.observe(t + Duration::from_millis(2100), Signal::Clear), 24);
        // A held beat restarts the clear clock.
        r.observe(t + Duration::from_millis(3000), Signal::Hold);
        assert_eq!(r.observe(t + Duration::from_millis(4200), Signal::Clear), 24);
        assert_eq!(r.observe(t + Duration::from_millis(6200), Signal::Clear), 25);
        // Never above the max.
        let mut at = t + Duration::from_secs(7);
        for _ in 0..40 {
            at += UP_AFTER;
            r.observe(at, Signal::Clear);
        }
        assert_eq!(r.fps(), 30);
    }

    #[test]
    fn signals_from_drops_encode_time_and_viewer_lag() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        // 10 fps: 100 ms a frame.
        assert_eq!(signal(false, ms(10), 10, None, t), Signal::Clear);
        assert_eq!(signal(true, ms(10), 10, None, t), Signal::Congested);
        assert_eq!(signal(false, ms(81), 10, None, t), Signal::Congested);
        assert_eq!(signal(false, ms(60), 10, None, t), Signal::Hold);
        assert_eq!(
            signal(false, ms(10), 10, Some((LAG_HIGH_MS + 1, t)), t),
            Signal::Congested
        );
        assert_eq!(signal(false, ms(10), 10, Some((LAG_LOW_MS + 1, t)), t), Signal::Hold);
        assert_eq!(signal(false, ms(10), 10, Some((LAG_LOW_MS, t)), t), Signal::Clear);
        // A stale report no longer counts.
        assert_eq!(
            signal(false, ms(10), 10, Some((5000, t)), t + LAG_FRESH + ms(1)),
            Signal::Clear
        );
    }

    #[test]
    fn scaling_picks_the_nearest_pixel_and_keeps_the_same_size() {
        // 4×2: columns 0..4 in row 0, 4..8 in row 1.
        let px: Vec<u8> = (0..8).collect();
        assert_eq!(scale_px(&px, 4, 2, 4, 2), px);
        assert_eq!(scale_px(&px, 4, 2, 2, 1), vec![5, 7]);
        assert_eq!(scale_px(&px, 4, 2, 2, 2), vec![1, 3, 5, 7]);
        let rgb: Vec<u8> = px.iter().flat_map(|&p| [p, p + 10, p + 20]).collect();
        assert_eq!(scale_rgb(&rgb, 4, 2, 2, 1), vec![5, 15, 25, 7, 17, 27]);
        let big = scale_px(&px, 4, 2, 8, 4);
        assert_eq!(big.len(), 32);
        assert_eq!(&big[..8], &[0, 0, 1, 1, 2, 2, 3, 3]);
        assert_eq!(&big[24..], &[4, 4, 5, 5, 6, 6, 7, 7]);
    }
}
