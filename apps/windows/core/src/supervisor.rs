//! The runner's supervisor policy (the Mac's `Supervisor`):
//!
//! ```text
//! off/notPaired --start--> connecting --"connected to"--> connected
//! connected --"gateway disconnected"--> connecting
//! any running --exit after stop--> off
//! any running --exit 78 (4003 revoked / proof_failed, 4001 replaced)--> refused (never retried)
//! any running --other exit--> restart after backoff (1 s, 2 s, 4 s … 60 s);
//!                             the backoff resets once a run lasted 60 s
//! ```
//!
//! Refused means "This PC was unpaired": the app offers to pair again and
//! never retries the credential.

use std::time::Duration;

/// The runner's exit code for "do not restart me" (`EXIT_NO_RESTART`).
pub const EXIT_NO_RESTART: u32 = 78;
pub const HEALTHY_RUN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Backoff {
    current: Duration,
}

impl Backoff {
    pub const MIN: Duration = Duration::from_secs(1);
    pub const MAX: Duration = Duration::from_secs(60);

    pub fn next_delay(&mut self) -> Duration {
        self.current = if self.current.is_zero() {
            Self::MIN
        } else {
            (self.current * 2).min(Self::MAX)
        };
        self.current
    }

    pub fn reset(&mut self) {
        self.current = Duration::ZERO;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterExit {
    /// Stopped on purpose (Unpair, quit, the kill switch).
    Off,
    /// The server refused this PC's credential: unpaired, never retried.
    Refused,
    Restart(Duration),
}

/// What to do when the runner exits.
pub fn after_exit(code: u32, stopping: bool, ran_for: Duration, backoff: &mut Backoff) -> AfterExit {
    if stopping {
        return AfterExit::Off;
    }
    if code == EXIT_NO_RESTART {
        return AfterExit::Refused;
    }
    if ran_for >= HEALTHY_RUN {
        backoff.reset();
    }
    AfterExit::Restart(backoff.next_delay())
}

/// What the tray shows, from the runner's log lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    NotPaired,
    Off,
    Connecting,
    Connected,
    /// "This PC was unpaired".
    Refused,
}

/// A runner log line that changes the status, if any.
pub fn status_from_line(line: &str) -> Option<Status> {
    if line.contains("connected to") && !line.contains("disconnected") {
        Some(Status::Connected)
    } else if line.contains("gateway disconnected") {
        Some(Status::Connecting)
    } else {
        None
    }
}

/// `welcomed as machine M (user U, web has events up to N)` → (M, U): the
/// account this PC serves, learned at the first connection (the Mac's
/// `parseWelcome`); from then on the runner is started with `--allow-user U`.
pub fn parse_welcome(line: &str) -> Option<(String, String)> {
    const W: &str = "welcomed as machine ";
    let rest = &line[line.find(W)? + W.len()..];
    let open = rest.find(" (user ")?;
    let machine = &rest[..open];
    let after = &rest[open + " (user ".len()..];
    let user = &after[..after.find(',')?];
    let ok = |s: &str| crate::launch::valid_user_id(s);
    (ok(machine) && ok(user)).then(|| (machine.to_string(), user.to_string()))
}

/// `tmuxedo-runner holder-info`'s answer → the running holder's pid (the
/// kill switch ends it, and with it every pane's job).
pub fn holder_pid(json: &str) -> Option<u32> {
    let v: serde_json::Value = serde_json::from_str(json.trim()).ok()?;
    if v["running"].as_bool() != Some(true) {
        return None;
    }
    v["pid"].as_u64().filter(|p| *p > 4).and_then(|p| u32::try_from(p).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_to_a_minute_and_resets_after_a_healthy_run() {
        let mut b = Backoff::default();
        let secs: Vec<u64> = (0..8).map(|_| b.next_delay().as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(
            after_exit(1, false, Duration::from_secs(61), &mut b),
            AfterExit::Restart(Duration::from_secs(1))
        );
        assert_eq!(
            after_exit(1, false, Duration::from_secs(5), &mut b),
            AfterExit::Restart(Duration::from_secs(2))
        );
    }

    #[test]
    fn exit_78_is_never_retried_and_a_stop_is_off() {
        let mut b = Backoff::default();
        assert_eq!(after_exit(78, false, Duration::ZERO, &mut b), AfterExit::Refused);
        assert_eq!(after_exit(78, true, Duration::ZERO, &mut b), AfterExit::Off);
        assert_eq!(after_exit(0, true, Duration::ZERO, &mut b), AfterExit::Off);
        assert_eq!(
            after_exit(0, false, Duration::ZERO, &mut b),
            AfterExit::Restart(Duration::from_secs(1))
        );
    }

    #[test]
    fn lines() {
        assert_eq!(
            status_from_line("connected to wss://tmuxedo.dev/gw/runner"),
            Some(Status::Connected)
        );
        assert_eq!(status_from_line("gateway disconnected: eof"), Some(Status::Connecting));
        assert_eq!(status_from_line("hello"), None);
    }

    #[test]
    fn holder_pids() {
        assert_eq!(holder_pid(r#"{"running":true,"pid":4242,"version":"1"}"#), Some(4242));
        assert_eq!(holder_pid(r#"{"running":false}"#), None);
        assert_eq!(
            holder_pid(r#"{"running":true,"pid":4}"#),
            None,
            "never the System process"
        );
        assert_eq!(holder_pid("junk"), None);
    }

    #[test]
    fn welcome_lines() {
        assert_eq!(
            parse_welcome("12:00:01 welcomed as machine m_1 (user u-2, web has events up to 9)"),
            Some(("m_1".into(), "u-2".into()))
        );
        assert_eq!(parse_welcome("welcomed as machine m (user , web)"), None);
        assert_eq!(parse_welcome("welcomed as machine m (user a b, x)"), None);
        assert_eq!(parse_welcome("connected to x"), None);
    }
}
