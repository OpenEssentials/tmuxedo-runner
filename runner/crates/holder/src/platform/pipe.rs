//! Local IPC endpoints on Windows: named pipe names and the security
//! descriptors they are created with (docs/design/windows.md §4.1).
//!
//! Pure string logic, tested on every OS; `platform::windows` creates the
//! pipes from these strings.

use std::fmt;

/// The four local endpoints (§4.1 table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    /// Replaces `holder.sock`.
    Holder,
    /// Replaces `runner.sock` (the local API).
    Runner,
    /// The secret-exec socket.
    Exec,
    /// The ssh-agent socket.
    SshAgent,
    /// The live window provider (`live.sock`, the desktop app's window share).
    Live,
}

impl Endpoint {
    pub fn suffix(self) -> &'static str {
        match self {
            Endpoint::Holder => "holder",
            Endpoint::Runner => "runner",
            Endpoint::Exec => "exec",
            Endpoint::SshAgent => "ssh-agent",
            Endpoint::Live => "live",
        }
    }
}

/// A SID string was not of the form `S-1-<authority>(-<subauthority>)*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadSid(pub String);

impl fmt::Display for BadSid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "not a SID: {:?}", self.0)
    }
}

impl std::error::Error for BadSid {}

/// A checked SID string (`S-1-5-21-…`). Only digits and dashes get through,
/// so it is safe inside a pipe name and an SDDL string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Sid(String);

impl Sid {
    pub fn parse(s: &str) -> Result<Sid, BadSid> {
        let bad = || BadSid(s.to_string());
        let rest = s.strip_prefix("S-1-").ok_or_else(bad)?;
        let mut n = 0;
        for part in rest.split('-') {
            // Authority up to 48 bits, sub-authorities 32 bits: at most 15 digits.
            if part.is_empty() || part.len() > 15 || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad());
            }
            n += 1;
        }
        // One authority and at most 15 sub-authorities (SID_MAX_SUB_AUTHORITIES).
        if n > 16 {
            return Err(bad());
        }
        Ok(Sid(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Sid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `\\.\pipe\tmuxedo-<user SID>-<endpoint>`. The SID in the name keeps two
/// accounts on one PC apart; the DACL, not the name, is what keeps others out.
pub fn pipe_name(user: &Sid, ep: Endpoint) -> String {
    format!(r"\\.\pipe\{}-{}-{}", crate::NAME, user, ep.suffix())
}

/// The pipe for `ep` beside the runner's pipe `runner` (the Windows form
/// of `runner.sock`'s sibling sockets): same prefix and SID, another
/// suffix. None when `runner` is not a runner pipe name.
pub fn sibling_pipe(runner: &str, ep: Endpoint) -> Option<String> {
    if !is_pipe_name(runner) {
        return None;
    }
    let stem = runner.strip_suffix(Endpoint::Runner.suffix())?.strip_suffix('-')?;
    Some(format!("{stem}-{}", ep.suffix()))
}

/// True for a `\\.\pipe\…` name (what a "socket path" is on Windows).
pub fn is_pipe_name(s: &str) -> bool {
    s.len() > 9 && s[..9].eq_ignore_ascii_case(r"\\.\pipe\")
}

/// The SDDL for a server pipe: a protected DACL (nothing inherited) that
/// gives full access to exactly `allowed`, in order, deduplicated. SYSTEM,
/// Everyone and Anonymous are never added unless named. `allowed` empty is
/// refused: a DACL with no entries would lock everyone out, the owner too.
///
/// Holder: the user only. Runner: the runner's user, plus the owner's SID in
/// separate-user mode. Exec and ssh-agent: the runner's user only.
pub fn pipe_sddl(allowed: &[&Sid]) -> Option<String> {
    if allowed.is_empty() {
        return None;
    }
    let mut out = String::from("D:P");
    let mut seen: Vec<&str> = Vec::new();
    for sid in allowed {
        if seen.contains(&sid.as_str()) {
            continue;
        }
        seen.push(sid.as_str());
        out.push_str(&format!("(A;;GA;;;{sid})"));
    }
    Some(out)
}

/// The SDDL for the runner's own folders (§6, the equivalent of 0700): the
/// user and SYSTEM, full control, inherited by files and subfolders, and
/// protected so nothing comes from a parent the user did not create.
pub fn dir_sddl(user: &Sid) -> String {
    format!("D:P(A;OICI;FA;;;{user})(A;OICI;FA;;;SY)")
}

#[cfg(test)]
mod tests {
    use super::*;

    const USER: &str = "S-1-5-21-111111111-222222222-333333333-1001";
    const OWNER: &str = "S-1-5-21-111111111-222222222-333333333-1002";

    #[test]
    fn sids_are_checked() {
        assert!(Sid::parse(USER).is_ok());
        assert!(Sid::parse("S-1-5-18").is_ok());
        for bad in [
            "",
            "S-1-",
            "S-1-5-",
            "S-2-5-18",
            "s-1-5-18",
            "S-1-5-x",
            "S-1-5-18)(A;;GA;;;WD",
            "S-1-5-18\\..",
            "S-1-1-1-1-1-1-1-1-1-1-1-1-1-1-1-1-1-1",
            "S-1-5-1234567890123456",
        ] {
            assert!(Sid::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn pipe_names_carry_the_user_sid() {
        let u = Sid::parse(USER).unwrap();
        assert_eq!(
            pipe_name(&u, Endpoint::Holder),
            r"\\.\pipe\tmuxedo-S-1-5-21-111111111-222222222-333333333-1001-holder"
        );
        assert!(pipe_name(&u, Endpoint::Runner).ends_with("-1001-runner"));
        assert!(pipe_name(&u, Endpoint::Exec).ends_with("-1001-exec"));
        assert!(pipe_name(&u, Endpoint::SshAgent).ends_with("-1001-ssh-agent"));
        assert!(is_pipe_name(&pipe_name(&u, Endpoint::Holder)));
        assert!(is_pipe_name(r"\\.\PIPE\x"));
        assert!(!is_pipe_name(r"\\.\pipe\"));
        assert!(!is_pipe_name("/run/user/1000/tmuxedo/holder.sock"));
    }

    #[test]
    fn sibling_pipes_share_the_runner_pipes_prefix() {
        let u = Sid::parse(USER).unwrap();
        let runner = pipe_name(&u, Endpoint::Runner);
        assert_eq!(
            sibling_pipe(&runner, Endpoint::Exec).unwrap(),
            pipe_name(&u, Endpoint::Exec)
        );
        assert_eq!(
            sibling_pipe(&runner, Endpoint::SshAgent).unwrap(),
            pipe_name(&u, Endpoint::SshAgent)
        );
        assert!(sibling_pipe(&runner, Endpoint::Live).unwrap().ends_with("-1001-live"));
        assert_eq!(
            sibling_pipe(r"\\.\pipe\custom-runner", Endpoint::Exec).unwrap(),
            r"\\.\pipe\custom-exec"
        );
        assert_eq!(sibling_pipe(&pipe_name(&u, Endpoint::Holder), Endpoint::Exec), None);
        assert_eq!(sibling_pipe("/run/user/1000/tmuxedo/runner.sock", Endpoint::Exec), None);
        assert_eq!(sibling_pipe(r"\\.\pipe\runner", Endpoint::Exec), None);
    }

    #[test]
    fn pipe_sddl_grants_only_the_named_sids() {
        let u = Sid::parse(USER).unwrap();
        let o = Sid::parse(OWNER).unwrap();
        assert_eq!(pipe_sddl(&[&u]).unwrap(), format!("D:P(A;;GA;;;{USER})"));
        assert_eq!(
            pipe_sddl(&[&u, &o, &u]).unwrap(),
            format!("D:P(A;;GA;;;{USER})(A;;GA;;;{OWNER})")
        );
        assert_eq!(pipe_sddl(&[]), None);
        let s = pipe_sddl(&[&u]).unwrap();
        for absent in [";;;WD)", ";;;AN)", ";;;SY)", ";;;NU)"] {
            assert!(!s.contains(absent), "{s} grants {absent}");
        }
    }

    #[test]
    fn dir_sddl_is_user_and_system_inherited_and_protected() {
        let u = Sid::parse(USER).unwrap();
        assert_eq!(dir_sddl(&u), format!("D:P(A;OICI;FA;;;{USER})(A;OICI;FA;;;SY)"));
    }
}
