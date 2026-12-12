//! The platform layer (docs/design/windows.md §2, slice W0): every place the
//! holder, and the runner through it, needs something only one OS has goes
//! through here instead of scattering `cfg` over the code.
//!
//! - [`paths`] and [`pipe`] are pure string logic for Windows (known-folder
//!   layout, root rules, pipe names, SDDL), compiled and tested everywhere.
//! - `unix` is today's behaviour, moved here unchanged.
//! - `windows` implements what exists so far and answers the rest with
//!   [`unsupported`] (an error, never a panic); the stubs are listed in the
//!   design doc's Progress section.

pub mod paths;
pub mod pipe;
pub mod spawn;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
pub use windows::*;
#[cfg(windows)]
mod conpty;
#[cfg(windows)]
pub use conpty::{spawn_pane, spawn_pipe};

use crate::wire::ExitInfo;
use std::io;

/// What a child needs to start: argv, the full environment (already
/// scrubbed) and the folder to start in.
pub struct ChildSpec<'a> {
    pub argv: &'a [String],
    pub env: &'a [(String, String)],
    pub cwd: Option<&'a str>,
}

/// The pane's handle on its child, kept for the pane's life: resizes and
/// signals go through it, and dropping it lets go of the child's terminal
/// (a pane's job object on Windows ends the tree that is still in it).
pub trait Control: Send + Sync {
    /// New terminal size; a no-op for a pipe child.
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
    /// A wire signal (`sig::*`) to the child's process group or job.
    fn signal(&self, sig: i32) -> io::Result<()>;
    /// Whether process `pid` is in this child's group: its job object on
    /// Windows, its session on Unix.
    fn contains(&self, pid: u32) -> bool;
    /// The fds a re-exec must keep open for this child (PTY master, or
    /// stdin and stdout), by number. None where the platform has no such fds.
    fn handoff_fds(&self) -> crate::state::PaneFds {
        crate::state::PaneFds::default()
    }
}

/// A started child: its output, its input, control and a blocking wait
/// for its exit.
pub struct Spawned {
    pub pid: u32,
    pub reader: Box<dyn io::Read + Send>,
    pub writer: Box<dyn io::Write + Send>,
    pub control: Box<dyn Control>,
    pub wait: Box<dyn FnOnce() -> ExitInfo + Send>,
}

/// A wire signal's name, as exit reports and errors spell it.
pub fn signal_name(n: i32) -> String {
    match n {
        sig::SIGHUP => "SIGHUP".into(),
        sig::SIGINT => "SIGINT".into(),
        sig::SIGKILL => "SIGKILL".into(),
        sig::SIGTERM => "SIGTERM".into(),
        sig::SIGPIPE => "SIGPIPE".into(),
        n => format!("SIG{n}"),
    }
}

/// The error every not-yet-built Windows path returns.
pub fn unsupported(what: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        format!("{what}: unsupported on Windows yet"),
    )
}

/// The wire protocol's signal numbers (`Kill { sig }`). POSIX values, the
/// same on Linux and macOS; on Windows the holder maps them (§3.4).
pub mod sig {
    pub const SIGHUP: i32 = 1;
    pub const SIGINT: i32 = 2;
    pub const SIGKILL: i32 = 9;
    pub const SIGPIPE: i32 = 13;
    pub const SIGTERM: i32 = 15;
}

#[cfg(test)]
mod tests {
    #[test]
    fn unsupported_is_an_error_with_a_clear_message() {
        let e = super::unsupported("job objects");
        assert_eq!(e.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(e.to_string(), "job objects: unsupported on Windows yet");
    }

    #[test]
    fn signal_names() {
        assert_eq!(super::signal_name(super::sig::SIGTERM), "SIGTERM");
        assert_eq!(super::signal_name(10), "SIG10");
    }

    #[cfg(unix)]
    #[test]
    fn wire_signal_numbers_match_this_os() {
        use super::sig::*;
        assert_eq!(
            [SIGHUP, SIGINT, SIGKILL, SIGPIPE, SIGTERM],
            [libc::SIGHUP, libc::SIGINT, libc::SIGKILL, libc::SIGPIPE, libc::SIGTERM]
        );
    }
}
