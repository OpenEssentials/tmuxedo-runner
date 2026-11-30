//! Grants (windows.md §8.1): the owner gives the account one folder, as
//! themselves. An explicit allow entry for the account, inherited by files
//! and folders below; the owner keeps full control. "Bypass traverse
//! checking" lets the account reach a folder deep in the profile without
//! listing the folders above it.
//!
//! Never grantable: a drive root, the profile folder or anything above it,
//! system folders, network and device paths, the credential folders below
//! (`AppData`, `.ssh`, `.aws`, …) and anything inside them, the profile's
//! `Documents`, `Desktop` and `Downloads` themselves (a project inside them
//! is fine), folders the owner does not own, and reparse points (checked on
//! the final path by the Windows half).

use tmuxedo_holder::platform::paths::{classify, root_refusal, WinPath};

/// What the account gets: Modify (read, write, run, delete; not change
/// permissions or take ownership).
pub const MODIFY: u32 = 0x0013_01BF;

/// Folders whose names hold credentials or configuration: never granted,
/// nor anything inside them, wherever they are.
pub const SECRET_FOLDERS: &[&str] = &[
    "AppData", ".ssh", ".aws", ".azure", ".kube", ".docker", ".claude", ".config", ".gnupg",
];

/// The profile's own folders that hold everything personal: never granted
/// themselves (a project folder inside them may be).
pub const PERSONAL_FOLDERS: &[&str] = &["Documents", "Desktop", "Downloads", "OneDrive"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Not a local absolute folder (network, device, relative).
    NotLocal(&'static str),
    /// Drive root, the profile or above it, a system folder.
    TooBroad(&'static str),
    Secret(String),
    Personal(String),
    NotOwned,
    ReparsePoint,
    NotAFolder,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::NotLocal(w) => write!(f, "not a local folder ({w})"),
            Refusal::TooBroad(w) => write!(f, "too broad to share ({w})"),
            Refusal::Secret(n) => write!(f, "{n} holds credentials and is never shared"),
            Refusal::Personal(n) => write!(f, "all of {n} cannot be shared; choose a project folder inside it"),
            Refusal::NotOwned => f.write_str("you do not own this folder"),
            Refusal::ReparsePoint => f.write_str("the folder is a link or junction (choose the folder it points to)"),
            Refusal::NotAFolder => f.write_str("not a folder"),
        }
    }
}

impl Refusal {
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::NotLocal(_) => "not_local",
            Refusal::TooBroad(_) => "too_broad",
            Refusal::Secret(_) => "secret_folder",
            Refusal::Personal(_) => "personal_folder",
            Refusal::NotOwned => "not_owned",
            Refusal::ReparsePoint => "reparse_point",
            Refusal::NotAFolder => "not_a_folder",
        }
    }
}

/// The lexical half: why `dir` (a final path) may not be granted, given the
/// owner's `profile`. None: the Windows half still checks the owner and
/// reparse points.
pub fn lexical_refusal(dir: &str, profile: &str) -> Option<Refusal> {
    let parts = match classify(dir) {
        WinPath::Drive { parts, .. } => parts,
        WinPath::Network => return Some(Refusal::NotLocal("network location")),
        WinPath::Device => return Some(Refusal::NotLocal("device path")),
        WinPath::Relative => return Some(Refusal::NotLocal("not an absolute path")),
    };
    if let Some(why) = root_refusal(dir, profile, &[]) {
        return Some(Refusal::TooBroad(why));
    }
    if let Some(p) = parts
        .iter()
        .find(|p| SECRET_FOLDERS.iter().any(|s| s.eq_ignore_ascii_case(p)))
    {
        return Some(Refusal::Secret(p.clone()));
    }
    if let (WinPath::Drive { letter, parts: pp }, WinPath::Drive { letter: dl, .. }) =
        (classify(profile), classify(dir))
    {
        // Exactly one level below the profile, and one of its personal folders.
        if letter == dl && parts.len() == pp.len() + 1 && parts.iter().zip(&pp).all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            let last = &parts[parts.len() - 1];
            if PERSONAL_FOLDERS.iter().any(|n| n.eq_ignore_ascii_case(last)) {
                return Some(Refusal::Personal(last.clone()));
            }
        }
    }
    None
}

/// The ACE a grant adds, in SDDL (for logs and tests): allow Modify,
/// inherited by folders and files below.
pub fn ace_sddl(account_sid: &str) -> String {
    format!("(A;OICI;0x{MODIFY:x};;;{account_sid})")
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = r"C:\Users\ann";

    #[test]
    fn project_folders_are_grantable() {
        for d in [
            r"C:\Users\ann\code\app",
            r"C:\Users\ann\Documents\app",
            r"C:\Users\ann\Desktop\x\y",
            r"D:\work\app",
            r"C:\src",
            r"\\?\C:\Users\ann\code",
        ] {
            assert_eq!(lexical_refusal(d, P), None, "{d}");
        }
    }

    #[test]
    fn broad_and_system_folders_are_not() {
        for d in [r"C:\", r"D:\", r"C:\Users", r"C:\Users\ann", r"c:\users\ANN"] {
            assert!(matches!(lexical_refusal(d, P), Some(Refusal::TooBroad(_))), "{d}");
        }
        for d in [r"C:\Windows\Temp", r"C:\Program Files\x", r"C:\ProgramData\x"] {
            assert!(matches!(lexical_refusal(d, P), Some(Refusal::TooBroad(_))), "{d}");
        }
        assert!(matches!(
            lexical_refusal(r"\\srv\share\x", P),
            Some(Refusal::NotLocal(_))
        ));
        assert!(matches!(lexical_refusal(r"\\.\pipe\x", P), Some(Refusal::NotLocal(_))));
        assert!(matches!(lexical_refusal(r"code\app", P), Some(Refusal::NotLocal(_))));
    }

    #[test]
    fn credential_folders_and_their_insides_are_not() {
        for d in [
            r"C:\Users\ann\AppData",
            r"C:\Users\ann\appdata\Local\x",
            r"C:\Users\ann\.ssh",
            r"C:\Users\ann\.aws\sso",
            r"C:\Users\ann\.kube",
            r"C:\Users\ann\.docker",
            r"C:\Users\ann\.claude",
            r"C:\Users\ann\.config\gh",
            r"C:\Users\ann\.azure",
            r"D:\work\app\.ssh",
        ] {
            assert!(matches!(lexical_refusal(d, P), Some(Refusal::Secret(_))), "{d}");
        }
    }

    #[test]
    fn personal_folders_are_not_but_projects_inside_them_are() {
        for d in [
            r"C:\Users\ann\Documents",
            r"C:\Users\ann\desktop",
            r"C:\Users\ann\Downloads",
            r"C:\Users\ann\OneDrive",
        ] {
            let r = lexical_refusal(d, P);
            assert!(matches!(r, Some(Refusal::Personal(_))), "{d}: {r:?}");
            assert_eq!(r.unwrap().code(), "personal_folder");
        }
        // Only below the profile: a project named Documents elsewhere is fine.
        assert_eq!(lexical_refusal(r"D:\Documents", P), None);
        assert_eq!(lexical_refusal(r"C:\Users\ann\code\Documents", P), None);
    }

    #[test]
    fn the_ace() {
        assert_eq!(
            ace_sddl("S-1-5-21-1-2-3-1009"),
            "(A;OICI;0x1301bf;;;S-1-5-21-1-2-3-1009)"
        );
        assert_eq!(
            Refusal::Personal("Documents".into()).to_string(),
            "all of Documents cannot be shared; choose a project folder inside it"
        );
    }
}
