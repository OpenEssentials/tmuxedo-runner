//! Where things live on Windows (docs/design/windows.md §6), and the lexical
//! rules for Windows paths a root may name.
//!
//! Pure string logic: the inputs are the known-folder values the Windows
//! layer reads (`SHGetKnownFolderPath`), so the rules are tested on every OS.
//! Paths are built with `\` whatever the host, which is why this works on
//! `String`s rather than on `Path::join` (that would use `/` on Linux).

use std::fmt;
use std::path::PathBuf;

/// Why a known-folder value or a path component was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    /// Not an absolute drive path (`C:\…` or `\\?\C:\…`).
    NotAbsolute(String),
    /// A network location (`\\server\share`, `\\?\UNC\…`): a token must not
    /// follow a roaming or redirected profile onto a share.
    Network(String),
    /// A version or build name that is empty or holds a separator, `:` or `..`.
    BadComponent(String),
}

impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathError::NotAbsolute(p) => write!(f, "not an absolute local path: {p}"),
            PathError::Network(p) => write!(f, "a network location is not allowed here: {p}"),
            PathError::BadComponent(c) => write!(f, "not a plain folder name: {c:?}"),
        }
    }
}

impl std::error::Error for PathError {}

/// What a Windows path string is, read lexically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WinPath {
    /// `C:\rest` or `\\?\C:\rest`: the drive letter (upper case) and the
    /// components after the root, without empty or `.` components.
    Drive { letter: char, parts: Vec<String> },
    /// `\\server\share\…` or `\\?\UNC\server\share\…`.
    Network,
    /// `\\.\…` and any other `\\?\` form that is not a drive: devices, pipes,
    /// volume GUIDs.
    Device,
    /// `C:rest` (drive-relative), `\rest` (root of the current drive) or
    /// plainly relative.
    Relative,
}

/// Read `p` lexically; `/` counts as `\`.
pub fn classify(p: &str) -> WinPath {
    let p = p.replace('/', "\\");
    let rest = if let Some(r) = p.strip_prefix(r"\\?\") {
        if r.len() >= 4 && r[..4].eq_ignore_ascii_case(r"UNC\") {
            return WinPath::Network;
        }
        if !is_drive_prefix(r) {
            return WinPath::Device;
        }
        r.to_string()
    } else if p.starts_with(r"\\.\") || p.starts_with(r"\??\") {
        return WinPath::Device;
    } else if p.starts_with(r"\\") {
        return WinPath::Network;
    } else {
        p
    };
    if !is_drive_prefix(&rest) {
        return WinPath::Relative;
    }
    let letter = rest.as_bytes()[0].to_ascii_uppercase() as char;
    let parts = rest[3..]
        .split('\\')
        .filter(|c| !c.is_empty() && *c != ".")
        .map(str::to_string)
        .collect();
    WinPath::Drive { letter, parts }
}

/// `X:\` at the start (an absolute drive path).
fn is_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\'
}

/// A known folder as a plain `X:\a\b` string, or why it cannot be used.
fn local_dir(value: &str) -> Result<String, PathError> {
    match classify(value) {
        WinPath::Drive { letter, parts } => Ok(render(letter, &parts)),
        WinPath::Network => Err(PathError::Network(value.to_string())),
        WinPath::Device | WinPath::Relative => Err(PathError::NotAbsolute(value.to_string())),
    }
}

fn render(letter: char, parts: &[String]) -> String {
    let mut s = format!("{letter}:\\");
    s.push_str(&parts.join("\\"));
    s
}

/// One folder name made from data (a version, a build fingerprint).
fn component(c: &str) -> Result<&str, PathError> {
    let bad = c.is_empty()
        || c == "."
        || c == ".."
        || c.ends_with(['.', ' '])
        || c.chars()
            .any(|ch| matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control());
    if bad {
        return Err(PathError::BadComponent(c.to_string()));
    }
    Ok(c)
}

fn join(base: &str, parts: &[&str]) -> PathBuf {
    let mut s = base.trim_end_matches('\\').to_string();
    for p in parts {
        s.push('\\');
        s.push_str(p);
    }
    PathBuf::from(s)
}

/// The runner's folders on one Windows account (§6 table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowsDirs {
    /// The profile folder (`FOLDERID_Profile`), the Windows `HOME`.
    pub profile: String,
    /// `FOLDERID_LocalAppData` (never the roaming one).
    pub local_app_data: String,
}

impl WindowsDirs {
    /// From the two known folders. Both must be local absolute drive paths.
    pub fn new(profile: &str, local_app_data: &str) -> Result<Self, PathError> {
        Ok(WindowsDirs {
            profile: local_dir(profile)?,
            local_app_data: local_dir(local_app_data)?,
        })
    }

    pub fn home(&self) -> PathBuf {
        PathBuf::from(&self.profile)
    }

    /// `%LOCALAPPDATA%\tmuxedo`.
    pub fn base(&self) -> PathBuf {
        join(&self.local_app_data, &[crate::NAME])
    }

    /// `%LOCALAPPDATA%\tmuxedo\state` (Linux: `~/.local/state/tmuxedo`).
    pub fn state(&self) -> PathBuf {
        join(&self.local_app_data, &[crate::NAME, "state"])
    }

    /// `%LOCALAPPDATA%\tmuxedo\config`, where `runner.toml` lives. Not
    /// roaming: the machine token must not follow the profile.
    pub fn config(&self) -> PathBuf {
        join(&self.local_app_data, &[crate::NAME, "config"])
    }

    /// `%LOCALAPPDATA%\tmuxedo\recordings` (Linux: `~/.local/share/tmuxedo/recordings`).
    pub fn recordings(&self) -> PathBuf {
        join(&self.local_app_data, &[crate::NAME, "recordings"])
    }

    /// `%LOCALAPPDATA%\tmuxedo\app-<version>`: one folder per installed version.
    pub fn app(&self, version: &str) -> Result<PathBuf, PathError> {
        let dir = format!("app-{}", component(version)?);
        Ok(join(&self.local_app_data, &[crate::NAME, &dir]))
    }

    /// `%LOCALAPPDATA%\tmuxedo\holder\<build>`: the holder's own copy, kept
    /// while its build fingerprint is unchanged.
    pub fn holder(&self, build: &str) -> Result<PathBuf, PathError> {
        Ok(join(&self.local_app_data, &[crate::NAME, "holder", component(build)?]))
    }

    /// `%USERPROFILE%\.tmuxedo\worktrees`.
    pub fn worktrees(&self) -> PathBuf {
        join(&self.profile, &[&format!(".{}", crate::NAME), "worktrees"])
    }
}

/// System folders a root may not be or be inside (§6), relative to a drive.
const SYSTEM_SUBTREES: &[&[&str]] = &[
    &["Windows"],
    &["Program Files"],
    &["Program Files (x86)"],
    &["ProgramData"],
];

fn lower(parts: &[String]) -> Vec<String> {
    parts.iter().map(|p| p.to_lowercase()).collect()
}

fn starts_with(path: &[String], prefix: &[String]) -> bool {
    path.len() >= prefix.len() && path.iter().zip(prefix).all(|(a, b)| a == b)
}

/// Why `root` is too broad (or not a local folder) to browse, lexically:
/// a drive root, the profile or anything above it, a system folder or inside
/// one, a network location or device path, or one of the runner's own
/// folders, inside one or holding one. `None` when allowed. Case-insensitive,
/// as NTFS is by default. A mapped network drive is not visible lexically;
/// the Windows jail asks `GetDriveType` for that (W4).
pub fn root_refusal(root: &str, profile: &str, own: &[&str]) -> Option<&'static str> {
    let (letter, parts) = match classify(root) {
        WinPath::Drive { letter, parts } => (letter, lower(&parts)),
        WinPath::Network => return Some("network location"),
        WinPath::Device => return Some("device path"),
        WinPath::Relative => return Some("not an absolute path"),
    };
    if parts.is_empty() {
        return Some("drive root");
    }
    if let WinPath::Drive { letter: hl, parts: hp } = classify(profile) {
        if hl == letter && starts_with(&lower(&hp), &parts) {
            return Some("the profile folder or above it");
        }
    }
    for sys in SYSTEM_SUBTREES {
        let sys: Vec<String> = sys.iter().map(|s| s.to_lowercase()).collect();
        if starts_with(&parts, &sys) {
            return Some("system folder");
        }
    }
    for o in own {
        if let WinPath::Drive { letter: ol, parts: op } = classify(o) {
            let op = lower(&op);
            if ol == letter && (starts_with(&parts, &op) || starts_with(&op, &parts)) {
                return Some("the runner's own folder");
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROFILE: &str = r"C:\Users\user";
    const LOCAL: &str = r"C:\Users\user\AppData\Local";

    fn s(p: PathBuf) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn windows_dirs_follow_the_design_table() {
        let d = WindowsDirs::new(PROFILE, LOCAL).unwrap();
        assert_eq!(s(d.home()), PROFILE);
        assert_eq!(s(d.state()), r"C:\Users\user\AppData\Local\tmuxedo\state");
        assert_eq!(s(d.config()), r"C:\Users\user\AppData\Local\tmuxedo\config");
        assert_eq!(s(d.recordings()), r"C:\Users\user\AppData\Local\tmuxedo\recordings");
        assert_eq!(
            s(d.app("1.4.2").unwrap()),
            r"C:\Users\user\AppData\Local\tmuxedo\app-1.4.2"
        );
        assert_eq!(
            s(d.holder("9f3c").unwrap()),
            r"C:\Users\user\AppData\Local\tmuxedo\holder\9f3c"
        );
        assert_eq!(s(d.worktrees()), r"C:\Users\user\.tmuxedo\worktrees");
    }

    #[test]
    fn windows_dirs_normalise_known_folder_values() {
        let d = WindowsDirs::new(r"\\?\d:\Home\x\", "D:/Data//Local/./").unwrap();
        assert_eq!(d.profile, r"D:\Home\x");
        assert_eq!(s(d.state()), r"D:\Data\Local\tmuxedo\state");
    }

    #[test]
    fn windows_dirs_refuse_network_and_relative_folders() {
        assert!(matches!(
            WindowsDirs::new(r"\\fs01\home\user", LOCAL),
            Err(PathError::Network(_))
        ));
        assert!(matches!(
            WindowsDirs::new(PROFILE, r"\\?\UNC\fs01\user\Local"),
            Err(PathError::Network(_))
        ));
        assert!(matches!(
            WindowsDirs::new("user", LOCAL),
            Err(PathError::NotAbsolute(_))
        ));
        assert!(matches!(
            WindowsDirs::new(r"C:Users\user", LOCAL),
            Err(PathError::NotAbsolute(_))
        ));
        assert!(matches!(
            WindowsDirs::new(PROFILE, r"\\.\pipe\x"),
            Err(PathError::NotAbsolute(_))
        ));
        assert!(matches!(WindowsDirs::new("", LOCAL), Err(PathError::NotAbsolute(_))));
    }

    #[test]
    fn windows_dirs_refuse_bad_version_and_build_names() {
        let d = WindowsDirs::new(PROFILE, LOCAL).unwrap();
        for bad in ["", "..", ".", r"1\..\x", "1/2", "C:", "a.", "a ", "a*b", "a\u{1}"] {
            assert!(d.app(bad).is_err(), "{bad:?}");
            assert!(d.holder(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn classify_reads_each_form() {
        assert_eq!(
            classify(r"c:\a\b"),
            WinPath::Drive {
                letter: 'C',
                parts: vec!["a".into(), "b".into()]
            }
        );
        assert_eq!(classify(r"\\server\share\x"), WinPath::Network);
        assert_eq!(classify(r"\\?\unc\server\share"), WinPath::Network);
        assert_eq!(classify("//server/share"), WinPath::Network);
        assert_eq!(classify(r"\\.\pipe\x"), WinPath::Device);
        assert_eq!(classify(r"\\?\Volume{0a}\x"), WinPath::Device);
        assert_eq!(classify(r"\??\C:\x"), WinPath::Device);
        assert_eq!(classify(r"\x"), WinPath::Relative);
        assert_eq!(classify("C:x"), WinPath::Relative);
    }

    #[test]
    fn roots_too_broad_on_windows() {
        let own = [r"C:\Users\user\AppData\Local\tmuxedo"];
        let refuse = |r: &str| root_refusal(r, PROFILE, &own);
        assert_eq!(refuse(r"C:\"), Some("drive root"));
        assert_eq!(refuse(r"D:\"), Some("drive root"));
        assert_eq!(refuse(r"c:\users"), Some("the profile folder or above it"));
        assert_eq!(refuse(r"C:\Users\USER"), Some("the profile folder or above it"));
        assert_eq!(refuse(r"C:\Windows\System32"), Some("system folder"));
        assert_eq!(refuse(r"C:\Program Files\x"), Some("system folder"));
        assert_eq!(refuse(r"c:\programdata"), Some("system folder"));
        assert_eq!(refuse(r"\\nas\share\code"), Some("network location"));
        assert_eq!(refuse(r"\\?\UNC\nas\share"), Some("network location"));
        assert_eq!(refuse(r"\\.\C:"), Some("device path"));
        assert_eq!(refuse(r"code"), Some("not an absolute path"));
        assert_eq!(refuse(r"C:\Users\user\AppData\Local"), Some("the runner's own folder"));
        assert_eq!(
            refuse(r"C:\Users\user\AppData\Local\tmuxedo\state"),
            Some("the runner's own folder")
        );
        assert_eq!(refuse(r"C:\Users\user\code"), None);
        assert_eq!(refuse(r"D:\work\repo"), None);
        assert_eq!(refuse(r"\\?\D:\work\repo"), None);
        assert_eq!(refuse(r"C:\Windowsish"), None);
    }
}
