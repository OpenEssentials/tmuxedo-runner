//! The runner perf gate (docs/design/runner-perf-gate.md).
//!
//! Runs a real holder and the runner daemon in this process, the daemon as in
//! `tmuxedo-runner run` (`block_on(daemon::run)` on a thread of its own), with
//! a fake gateway, through fixed scenarios, and reads what the daemon thread
//! did: loop wakeups, coalescing ticks, detection rounds (the daemon's own
//! counters, `tmuxedo_runner::perf`), its read syscalls and context switches
//! (`/proc/self/task/<tid>`), its heap allocations (a counting allocator) and
//! its CPU time. Counts, not wall time, are what is gated: they hold still on
//! a noisy CI machine; CPU time is printed but not gated.
//!
//! ```text
//! cargo run -p tmuxedo-perf --profile perf -- --check            # gate on runner/perf-budgets.toml
//! cargo run -p tmuxedo-perf --profile perf -- --only idle,spinners
//! ```
//!
//! `--check` exits 1 when a gated metric is over its budget; every metric is
//! printed (and written to `$GITHUB_STEP_SUMMARY` when set) with its budget,
//! actual value and the delta.

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux::main());
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("tmuxedo-perf runs on Linux only (it reads /proc for the daemon thread)");
}
