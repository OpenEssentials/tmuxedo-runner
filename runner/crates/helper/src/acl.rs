//! Who a folder's DACL lets in (windows.md §8.1, "the owner's profile needs
//! no lock"): separate-user mode is refused when the owner's profile folder
//! can be listed or read by every user, or by the account itself. The
//! Windows half reads the entries; the verdict is here.

/// Principals that stand for "everyone on this PC" (or more).
pub const BROAD: &[(&str, &str)] = &[
    ("S-1-1-0", "Everyone"),
    ("S-1-5-7", "Anonymous Logon"),
    ("S-1-5-11", "Authenticated Users"),
    ("S-1-5-4", "Interactive"),
    ("S-1-5-32-545", "Users"),
    ("S-1-5-32-546", "Guests"),
];

const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_READ: u32 = 0x8000_0000;
/// `FILE_LIST_DIRECTORY` (same bit as `FILE_READ_DATA`).
const LIST_OR_READ: u32 = 0x0000_0001;
/// The entry applies only to what inherits it, not to the folder itself.
pub const INHERIT_ONLY: u8 = 0x08;

/// One access control entry, as read from a DACL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ace {
    pub allow: bool,
    pub sid: String,
    pub mask: u32,
    pub flags: u8,
}

/// The principals (by name, or the SID for one in `also`) an allow entry
/// lets list or read the folder itself. Deny entries are not subtracted:
/// a broad allow is reported even when a deny might cover it, so the check
/// errs on the side of refusing.
pub fn exposed(aces: &[Ace], also: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for a in aces {
        if !a.allow || a.flags & INHERIT_ONLY != 0 || a.mask & (GENERIC_ALL | GENERIC_READ | LIST_OR_READ) == 0 {
            continue;
        }
        let name = BROAD
            .iter()
            .find(|(s, _)| *s == a.sid)
            .map(|(_, n)| n.to_string())
            .or_else(|| also.contains(&a.sid.as_str()).then(|| a.sid.clone()));
        if let Some(n) = name {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allow(sid: &str, mask: u32) -> Ace {
        Ace {
            allow: true,
            sid: sid.into(),
            mask,
            flags: 0x03,
        }
    }

    const OWNER: &str = "S-1-5-21-1-2-3-1001";
    const ACCOUNT: &str = "S-1-5-21-1-2-3-1009";

    #[test]
    fn a_default_profile_is_private() {
        // SYSTEM, Administrators and the owner, full control.
        let aces = [
            allow("S-1-5-18", 0x1f01ff),
            allow("S-1-5-32-544", 0x1f01ff),
            allow(OWNER, 0x1f01ff),
        ];
        assert!(exposed(&aces, &[ACCOUNT]).is_empty());
    }

    #[test]
    fn users_everyone_or_the_account_reading_it_is_exposed() {
        let aces = [
            allow(OWNER, 0x1f01ff),
            allow("S-1-5-32-545", 0x1200a9),
            allow("S-1-1-0", GENERIC_READ),
            allow("S-1-1-0", 0x1200a9),
            allow(ACCOUNT, 0x1),
        ];
        assert_eq!(exposed(&aces, &[ACCOUNT]), ["Users", "Everyone", ACCOUNT]);
    }

    #[test]
    fn traverse_only_inherit_only_and_denies_do_not_count() {
        let mut inherit_only = allow("S-1-5-32-545", 0x1200a9);
        inherit_only.flags |= INHERIT_ONLY;
        let deny = Ace {
            allow: false,
            sid: "S-1-1-0".into(),
            mask: 0x1f01ff,
            flags: 0,
        };
        // 0x20: FILE_TRAVERSE only.
        let aces = [allow("S-1-5-11", 0x20), inherit_only, deny];
        assert!(exposed(&aces, &[]).is_empty());
        assert_eq!(exposed(&[allow("S-1-5-11", GENERIC_ALL)], &[]), ["Authenticated Users"]);
    }
}
