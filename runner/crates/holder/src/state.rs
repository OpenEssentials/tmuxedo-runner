//! The holder's hand-off state (plan holder-reexec, item rx-state): what a
//! holder writes before it re-execs itself, and what the new holder reads
//! back with `holder --resume-state <fd>` to rebuild its tables from the
//! file descriptors it inherited, so every pane and pipe child keeps running.
//!
//! Layout (all integers big-endian):
//!
//! ```text
//! "TXHS" | u32 version | u32 header length | header (JSON) | rings
//! ```
//!
//! The header is a JSON [`HolderState`] without the ring bytes; the rings
//! follow it in pane order, each `end - start` bytes long. The version comes
//! before anything else, so a holder that does not know a version refuses it
//! before reading further ([`ResumeError::Version`]), and the caller falls
//! back to today's restart. The header refuses fields it does not know
//! (`deny_unknown_fields`) instead of dropping them: a state from a newer
//! holder that forgot to bump the version fails loudly, naming the field.

use crate::wire::ExitInfo;
use serde::{Deserialize, Serialize};
use std::fmt;

/// The state format this holder writes and the only one it reads.
pub const STATE_VERSION: u32 = 1;
const MAGIC: &[u8; 4] = b"TXHS";
/// The longest header a holder reads (the rings are not counted).
const MAX_HEADER: usize = 16 * 1024 * 1024;

/// The holder's tables at hand-off time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HolderState {
    /// The wire protocol ([`crate::HOLDER_PROTO`]) the writing holder spoke.
    pub proto: u32,
    /// [`crate::BUILD`] of the writing holder.
    pub build: String,
    /// Ring size per pane, in bytes.
    pub ring_capacity: u64,
    /// The listening socket's fd.
    pub listener_fd: i32,
    /// The fd holding the lock beside the socket.
    pub lock_fd: i32,
    /// Every pane and pipe child, running or exited, sorted by id.
    pub panes: Vec<PaneState>,
}

/// One pane (or pipe child) at hand-off time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneState {
    pub id: String,
    /// The child's pid (a session and process-group leader).
    pub pid: u32,
    /// The child's process group at hand-off time (0 if it had gone).
    pub pgid: u32,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    /// A pipe child (`spawn_pipe`) rather than a terminal pane.
    pub pipe: bool,
    /// The spawn's `keep_env` names.
    pub keep_env: Vec<String>,
    /// Ring offsets: oldest byte held, and one past the newest.
    pub start: u64,
    pub end: u64,
    /// The output side had reached end of file.
    pub closed: bool,
    pub exited: Option<ExitInfo>,
    pub fds: PaneFds,
    /// The ring's bytes (`end - start` of them); written after the header.
    #[serde(skip)]
    pub ring: Vec<u8>,
}

/// The fds a pane's child is reached through. A terminal pane has its PTY
/// master; a pipe child its stdin (written) and stdout (read). None once
/// the pane has exited and let go of them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaneFds {
    pub master: Option<i32>,
    pub stdin: Option<i32>,
    pub stdout: Option<i32>,
}

/// Why a state could not be resumed. Every case means the same thing to the
/// caller: fall back to today's restart (see [`ResumeError::fallback`]).
#[derive(Debug)]
pub enum ResumeError {
    /// The state is in a version this holder does not read.
    Version { found: u32, supported: u32 },
    /// The bytes are not a holder state, or the header is wrong.
    Format(String),
    /// Reading the state or rebuilding from its fds failed.
    Io(std::io::Error),
}

impl ResumeError {
    /// True for every resume failure: the caller restarts the holder the way
    /// it did before re-exec existed. A method, not a constant, so a later
    /// error that is safe to retry can say no.
    pub fn fallback(&self) -> bool {
        true
    }
}

impl fmt::Display for ResumeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResumeError::Version { found, supported } => write!(
                f,
                "holder state version {found} is not one this holder reads (it reads {supported}); \
                 fall back to restarting the holder"
            ),
            ResumeError::Format(m) => write!(f, "holder state is unreadable: {m}; fall back to restarting the holder"),
            ResumeError::Io(e) => write!(
                f,
                "holder state could not be resumed: {e}; fall back to restarting the holder"
            ),
        }
    }
}

impl std::error::Error for ResumeError {}

impl From<std::io::Error> for ResumeError {
    fn from(e: std::io::Error) -> Self {
        ResumeError::Io(e)
    }
}

/// The state as bytes, in [`STATE_VERSION`].
pub fn encode(state: &HolderState) -> Vec<u8> {
    encode_version(state, STATE_VERSION)
}

fn encode_version(state: &HolderState, version: u32) -> Vec<u8> {
    let header = serde_json::to_vec(state).expect("holder state serialises");
    let rings: usize = state.panes.iter().map(|p| p.ring.len()).sum();
    let mut out = Vec::with_capacity(12 + header.len() + rings);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(&(header.len() as u32).to_be_bytes());
    out.extend_from_slice(&header);
    for p in &state.panes {
        out.extend_from_slice(&p.ring);
    }
    out
}

/// Read a state. The version is checked before anything after it is read.
pub fn decode(bytes: &[u8]) -> Result<HolderState, ResumeError> {
    let fmt = |m: &str| ResumeError::Format(m.to_string());
    if bytes.len() < 12 || &bytes[..4] != MAGIC {
        return Err(fmt("not a holder state (bad magic)"));
    }
    let version = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
    if version != STATE_VERSION {
        return Err(ResumeError::Version {
            found: version,
            supported: STATE_VERSION,
        });
    }
    let hlen = u32::from_be_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if hlen > MAX_HEADER || bytes.len() < 12 + hlen {
        return Err(fmt("header length past the end"));
    }
    let mut state: HolderState =
        serde_json::from_slice(&bytes[12..12 + hlen]).map_err(|e| ResumeError::Format(e.to_string()))?;
    let mut rest = &bytes[12 + hlen..];
    for p in &mut state.panes {
        let n = p
            .end
            .checked_sub(p.start)
            .ok_or_else(|| fmt(&format!("pane {}: ring end before start", p.id)))?;
        if n > state.ring_capacity || n as usize > rest.len() {
            return Err(fmt(&format!("pane {}: ring of {n} bytes runs past the end", p.id)));
        }
        let (ring, tail) = rest.split_at(n as usize);
        p.ring = ring.to_vec();
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(fmt(&format!("{} bytes after the last ring", rest.len())));
    }
    Ok(state)
}

/// Read a whole state from `fd` (a memfd or temp file from the old holder,
/// read from its start; a pipe works too) and close it.
#[cfg(unix)]
pub fn read_fd(fd: i32) -> Result<Vec<u8>, ResumeError> {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    // SAFETY: fstat only checks the fd is open before we take ownership of it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if fd < 0 || unsafe { libc::fstat(fd, &mut st) } != 0 {
        return Err(ResumeError::Io(std::io::Error::other(format!(
            "state fd {fd} is not open"
        ))));
    }
    // SAFETY: the fd was handed to us to read and is ours from here on.
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    // A pipe cannot seek; it starts at the beginning anyway.
    unsafe { libc::lseek(fd, 0, libc::SEEK_SET) };
    let mut out = Vec::new();
    f.read_to_end(&mut out)?;
    Ok(out)
}

#[cfg(test)]
pub(crate) fn encode_as(state: &HolderState, version: u32) -> Vec<u8> {
    encode_version(state, version)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(id: &str, pipe: bool, start: u64, ring: &[u8]) -> PaneState {
        PaneState {
            id: id.into(),
            pid: 100,
            pgid: 100,
            argv: vec!["sh".into()],
            cwd: Some("/tmp".into()),
            cols: 80,
            rows: 24,
            pipe,
            keep_env: if pipe {
                vec!["CLAUDE_CODE_OAUTH_TOKEN".into()]
            } else {
                vec![]
            },
            start,
            end: start + ring.len() as u64,
            closed: false,
            exited: None,
            fds: if pipe {
                PaneFds {
                    master: None,
                    stdin: Some(7),
                    stdout: Some(8),
                }
            } else {
                PaneFds {
                    master: Some(9),
                    ..Default::default()
                }
            },
            ring: ring.to_vec(),
        }
    }

    fn sample() -> HolderState {
        HolderState {
            proto: crate::HOLDER_PROTO,
            build: crate::BUILD.into(),
            ring_capacity: 4096,
            listener_fd: 3,
            lock_fd: 4,
            panes: vec![
                pane("a", false, 0, b"hello\r\n"),
                pane("b", false, 1 << 33, &[0, 255, 27, b'[', b'm']),
                pane("c", false, 5, b""),
                pane("chat", true, 10, b"{\"type\":\"x\"}\n"),
            ],
        }
    }

    #[test]
    fn a_state_round_trips_byte_for_byte_proof_holder_reexec_rx_state() {
        let s = sample();
        let bytes = encode(&s);
        let back = decode(&bytes).unwrap();
        assert_eq!(back, s);
        assert_eq!(encode(&back), bytes);
    }

    #[test]
    fn another_version_is_the_fallback_error_proof_holder_reexec_rx_state() {
        for v in [0, STATE_VERSION + 1, u32::MAX] {
            let e = decode(&encode_as(&sample(), v)).unwrap_err();
            assert!(matches!(e, ResumeError::Version { found, supported: STATE_VERSION } if found == v));
            assert!(e.fallback());
            assert!(e.to_string().contains("fall back to restarting the holder"), "{e}");
        }
    }

    #[test]
    fn an_unknown_header_field_is_refused_by_name_proof_holder_reexec_rx_state() {
        let mut v = serde_json::to_value(sample()).unwrap();
        v["panes"][0]["future_thing"] = serde_json::json!(1);
        let header = serde_json::to_vec(&v).unwrap();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&STATE_VERSION.to_be_bytes());
        bytes.extend_from_slice(&(header.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&header);
        for p in sample().panes {
            bytes.extend_from_slice(&p.ring);
        }
        let e = decode(&bytes).unwrap_err();
        assert!(e.to_string().contains("future_thing"), "{e}");
    }

    #[test]
    fn junk_and_truncation_are_errors_not_panics() {
        assert!(matches!(decode(b""), Err(ResumeError::Format(_))));
        assert!(matches!(decode(b"nope-nope-nope"), Err(ResumeError::Format(_))));
        let bytes = encode(&sample());
        for cut in [11, 20, bytes.len() - 1] {
            assert!(decode(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        let mut long = bytes.clone();
        long.push(0);
        assert!(decode(&long).is_err());
    }
}
