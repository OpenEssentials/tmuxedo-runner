//! Counters for the runner perf gate (runner/perf-budgets.toml, crates/perf):
//! how often the daemon loop wakes and what it does then. Relaxed atomics, a
//! few nanoseconds each; nothing reads them in a real runner.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

macro_rules! counters {
    ($($name:ident),* $(,)?) => {
        /// Totals since the process started.
        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
        pub struct Counts { $(pub $name: u64),* }
        #[allow(non_upper_case_globals)]
        pub mod c { use super::AtomicU64; $(pub static $name: AtomicU64 = AtomicU64::new(0);)* }
        /// The totals now.
        pub fn snapshot() -> Counts { Counts { $($name: c::$name.load(super::perf::Relaxed)),* } }
        impl Counts {
            /// `self - earlier`, field by field.
            pub fn since(&self, earlier: &Counts) -> Counts { Counts { $($name: self.$name - earlier.$name),* } }
            /// (name, value) for each counter.
            pub fn fields(&self) -> Vec<(&'static str, u64)> { vec![$((stringify!($name), self.$name)),*] }
        }
    };
}

counters!(
    // One per pass of the daemon's select loop (any event or timer).
    loop_wakeups,
    // on_tick runs (coalesce / gate / timers / detection cadence).
    ticks,
    // Detection rounds (every pane's foreground job and screen).
    detects,
    // Holder data events and their bytes.
    holder_events,
    holder_bytes,
);

#[inline]
pub fn add(c: &AtomicU64, n: u64) {
    c.fetch_add(n, Relaxed);
}
