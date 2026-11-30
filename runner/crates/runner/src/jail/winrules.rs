//! The Windows jail's decisions as pure functions (docs/design/windows.md
//! §7), compiled and tested on every OS; `windows.rs` feeds them what the
//! system calls returned. Nothing here touches a file.
//!
//! - which `NTSTATUS` from a one-component open means which [`Refusal`];
//! - which `NTSTATUS` from a change means which errno (the file browser's
//!   writer speaks errno, `fs/write.rs`);
//! - what an opened handle must look like (step 6: no reparse point, one
//!   name, the root's volume, the right kind, the size limit);
//! - the final path the system reports (`GetFinalPathNameByHandleW`):
//!   `\\?\C:\…` becomes `C:\…`, a network path is refused, and the stored
//!   name relative to the root is cut out of it (step 7);
//! - a folder listing's records (`FILE_DIRECTORY_INFORMATION`);
//! - the deny list's Windows-only names.

#![cfg_attr(not(windows), allow(dead_code))]

use super::{fold, Limits, Refusal};

// The NTSTATUS values the jail tells apart (ntstatus.h).
pub const STATUS_NO_MORE_FILES: i32 = 0x8000_0006_u32 as i32;
pub const STATUS_STOPPED_ON_SYMLINK: i32 = 0x8000_002D_u32 as i32;
pub const STATUS_INVALID_INFO_CLASS: i32 = 0xC000_0003_u32 as i32;
pub const STATUS_INVALID_PARAMETER: i32 = 0xC000_000D_u32 as i32;
#[cfg_attr(not(test), allow(dead_code))] // tests: statuses with no meaning of their own
pub const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
pub const STATUS_OBJECT_NAME_INVALID: i32 = 0xC000_0033_u32 as i32;
pub const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034_u32 as i32;
pub const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035_u32 as i32;
pub const STATUS_OBJECT_PATH_NOT_FOUND: i32 = 0xC000_003A_u32 as i32;
pub const STATUS_OBJECT_PATH_SYNTAX_BAD: i32 = 0xC000_003B_u32 as i32;
#[cfg_attr(not(test), allow(dead_code))] // tests: statuses with no meaning of their own
pub const STATUS_SHARING_VIOLATION: i32 = 0xC000_0043_u32 as i32;
pub const STATUS_QUOTA_EXCEEDED: i32 = 0xC000_0044_u32 as i32;
pub const STATUS_DELETE_PENDING: i32 = 0xC000_0056_u32 as i32;
pub const STATUS_DISK_FULL: i32 = 0xC000_007F_u32 as i32;
pub const STATUS_FILE_IS_A_DIRECTORY: i32 = 0xC000_00BA_u32 as i32;
pub const STATUS_NOT_SUPPORTED: i32 = 0xC000_00BB_u32 as i32;
pub const STATUS_NOT_SAME_DEVICE: i32 = 0xC000_00D4_u32 as i32;
pub const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101_u32 as i32;
pub const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103_u32 as i32;
pub const STATUS_NAME_TOO_LONG: i32 = 0xC000_0106_u32 as i32;
pub const STATUS_FILE_DELETED: i32 = 0xC000_0123_u32 as i32;
pub const STATUS_IO_REPARSE_TAG_NOT_HANDLED: i32 = 0xC000_0279_u32 as i32;
pub const STATUS_REPARSE_POINT_ENCOUNTERED: i32 = 0xC000_050B_u32 as i32;

/// `FILE_ATTRIBUTE_DIRECTORY`.
pub const ATTR_DIRECTORY: u32 = 0x10;
/// `FILE_ATTRIBUTE_REPARSE_POINT`: a symbolic link, a junction, a mount
/// point, a cloud placeholder, a dedup stub… The jail never enters or reads
/// one.
pub const ATTR_REPARSE_POINT: u32 = 0x400;
/// `FILE_ATTRIBUTE_DEVICE`.
pub const ATTR_DEVICE: u32 = 0x40;

/// Which step an open was: entering a folder on the way, or the last name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// A folder on the way (step 4).
    Enter,
    /// The last component, a file wanted.
    LastFile,
    /// The last component, a folder wanted.
    LastDir,
}

/// The refusal an `NtCreateFile` status means at `step`, or None when it is
/// none of the jail's own reasons (the caller reports it as `Unreadable`
/// with the Win32 error).
pub fn refusal_of_status(status: i32, step: Step) -> Option<Refusal> {
    Some(match status {
        // `OBJ_DONT_REPARSE` met a reparse point, or a link was stopped on.
        STATUS_REPARSE_POINT_ENCOUNTERED | STATUS_STOPPED_ON_SYMLINK | STATUS_IO_REPARSE_TAG_NOT_HANDLED => {
            Refusal::Symlink
        }
        STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND | STATUS_DELETE_PENDING | STATUS_FILE_DELETED => {
            Refusal::NotFound
        }
        // A file where a folder was asked for: on the way it is "not there" (as ENOTDIR is).
        STATUS_NOT_A_DIRECTORY => match step {
            Step::Enter => Refusal::NotFound,
            Step::LastFile | Step::LastDir => Refusal::NotAFile,
        },
        STATUS_FILE_IS_A_DIRECTORY => Refusal::NotAFile,
        STATUS_OBJECT_NAME_INVALID | STATUS_OBJECT_PATH_SYNTAX_BAD | STATUS_NAME_TOO_LONG => Refusal::Invalid,
        STATUS_NOT_SAME_DEVICE => Refusal::Outside,
        _ => return None,
    })
}

/// The errno a change's status means (what `fs/write.rs` maps to its
/// answers), or None for anything else (reported as the raw Win32 error,
/// which the writer answers as `permission_denied`).
pub fn errno_of_status(status: i32) -> Option<i32> {
    Some(match status {
        STATUS_OBJECT_NAME_COLLISION => libc::EEXIST,
        STATUS_DIRECTORY_NOT_EMPTY => libc::ENOTEMPTY,
        STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND | STATUS_DELETE_PENDING | STATUS_FILE_DELETED => {
            libc::ENOENT
        }
        STATUS_REPARSE_POINT_ENCOUNTERED | STATUS_STOPPED_ON_SYMLINK | STATUS_IO_REPARSE_TAG_NOT_HANDLED => libc::ELOOP,
        STATUS_NOT_SAME_DEVICE => libc::EXDEV,
        STATUS_OBJECT_NAME_INVALID | STATUS_OBJECT_PATH_SYNTAX_BAD | STATUS_NAME_TOO_LONG => libc::EINVAL,
        STATUS_DISK_FULL | STATUS_QUOTA_EXCEEDED => libc::ENOSPC,
        STATUS_FILE_IS_A_DIRECTORY => libc::EISDIR,
        STATUS_NOT_A_DIRECTORY => libc::ENOTDIR,
        _ => return None,
    })
}

/// What the system says about an opened handle (step 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Seen {
    /// `FILE_ATTRIBUTE_TAG_INFO.FileAttributes`.
    pub attributes: u32,
    /// `FILE_ATTRIBUTE_TAG_INFO.ReparseTag` (0 when not a reparse point).
    pub reparse_tag: u32,
    /// `FILE_STANDARD_INFO.NumberOfLinks`.
    pub links: u32,
    /// `FILE_STANDARD_INFO.Directory`.
    pub directory: bool,
    /// `FILE_STANDARD_INFO.DeletePending`.
    pub delete_pending: bool,
    /// `FILE_STANDARD_INFO.EndOfFile`.
    pub size: u64,
    /// `FILE_ID_INFO.VolumeSerialNumber`.
    pub volume: u64,
}

/// Step 6: is what was opened what the jail may hand out? The same rules as
/// the Unix `fstat` check: no link of any kind, the wanted kind, the root's
/// volume, exactly one name for a file, within the size limit.
pub fn check_seen(seen: &Seen, step: Step, root_volume: u64, limits: Limits) -> Result<(), Refusal> {
    if seen.attributes & ATTR_REPARSE_POINT != 0 || seen.reparse_tag != 0 {
        return Err(Refusal::Symlink);
    }
    if seen.delete_pending {
        return Err(Refusal::NotFound);
    }
    let is_dir = seen.directory || seen.attributes & ATTR_DIRECTORY != 0;
    match step {
        Step::Enter | Step::LastDir if !is_dir => {
            return Err(if step == Step::Enter {
                Refusal::NotFound
            } else {
                Refusal::NotAFile
            })
        }
        Step::LastFile if is_dir || seen.attributes & ATTR_DEVICE != 0 => return Err(Refusal::NotAFile),
        _ => {}
    }
    if seen.volume != root_volume {
        return Err(Refusal::Outside);
    }
    if step == Step::LastFile {
        match seen.links {
            0 => return Err(Refusal::NotFound),
            1 => {}
            _ => return Err(Refusal::Linked),
        }
        if let Some(max) = limits.max_size.filter(|max| seen.size > *max) {
            return Err(Refusal::TooLarge { size: seen.size, max });
        }
    }
    Ok(())
}

/// A 128-bit file id (`FILE_ID_128`, little-endian bytes) as the `u64` the
/// writer compares. NTFS ids fit in the low half; on ReFS the halves are
/// folded together (two files differing only in a way that folds equal
/// would read as one: the writer then answers `conflict`, never more).
pub fn fold_file_id(id: [u8; 16]) -> u64 {
    let lo = u64::from_le_bytes(id[..8].try_into().unwrap_or([0; 8]));
    let hi = u64::from_le_bytes(id[8..].try_into().unwrap_or([0; 8]));
    lo ^ hi.rotate_left(32)
}

/// A `FILETIME` (100 ns since 1601) as milliseconds since 1970, 0 before.
pub fn filetime_ms(t: i64) -> u64 {
    const EPOCH_DIFF_100NS: i64 = 116_444_736_000_000_000;
    (t.saturating_sub(EPOCH_DIFF_100NS) / 10_000).max(0) as u64
}

/// A final path as the system reports it (`\\?\C:\a\b`) in the form the
/// runner names folders by (`C:\a\b`). None for anything that is not a
/// path on a local drive letter: a network share (`\\?\UNC\…`), a volume
/// GUID path, a device. A root on one of those is refused.
pub fn dos_path(final_path: &str) -> Option<String> {
    let rest = final_path.strip_prefix(r"\\?\").unwrap_or(final_path);
    let b = rest.as_bytes();
    let drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    if !drive || (b.len() > 2 && b[2] != b'\\') {
        return None;
    }
    if rest.len() == 2 {
        return Some(format!("{rest}\\"));
    }
    Some(rest.to_string())
}

/// Case-insensitive comparison of one component, as NTFS compares names by
/// default (its upcase table is Unicode simple upper-casing; this is the
/// same for every name the jail can be asked for).
fn same_component(a: &str, b: &str) -> bool {
    a == b
        || a.chars()
            .flat_map(char::to_uppercase)
            .eq(b.chars().flat_map(char::to_uppercase))
}

/// Step 7: `got` (an opened handle's final path, already through
/// [`dos_path`]) relative to the root's final path, `/`-separated; None
/// when it is not under the root. Both come from the system, so they are
/// in the same normal form; components are compared without case.
pub fn rel_under(root: &str, got: &str) -> Option<String> {
    let split = |s: &str| -> Vec<String> { s.split('\\').filter(|c| !c.is_empty()).map(str::to_string).collect() };
    let (r, g) = (split(root), split(got));
    if g.len() < r.len() || !r.iter().zip(&g).all(|(a, b)| same_component(a, b)) {
        return None;
    }
    Some(g[r.len()..].join("/"))
}

/// One record of a `FileDirectoryInformation` listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirRecord {
    pub name: String,
    pub attributes: u32,
    pub size: u64,
    /// `LastWriteTime` (`FILETIME`).
    pub modified: i64,
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn i64_at(b: &[u8], at: usize) -> Option<i64> {
    Some(i64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// The records `NtQueryDirectoryFile(FileDirectoryInformation)` wrote into
/// `buf` (the first `len` bytes). The layout is `FILE_DIRECTORY_INFORMATION`:
/// `NextEntryOffset` at 0, `LastWriteTime` at 24, `EndOfFile` at 40,
/// `FileAttributes` at 56, `FileNameLength` (bytes) at 60, the UTF-16 name
/// at 64. A malformed record ends the parse (never reads past `len`);
/// `.` and `..` are left out; a name that is not valid UTF-16 is kept
/// lossily (it can never be requested back, so it cannot be opened).
pub fn parse_dir_records(buf: &[u8]) -> Vec<DirRecord> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while let Some(rec) = buf.get(at..) {
        let (Some(next), Some(modified), Some(size), Some(attributes), Some(name_len)) = (
            u32_at(rec, 0),
            i64_at(rec, 24),
            i64_at(rec, 40),
            u32_at(rec, 56),
            u32_at(rec, 60),
        ) else {
            break;
        };
        let Some(raw) = rec.get(64..64 + name_len as usize) else {
            break;
        };
        let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let name = String::from_utf16_lossy(&units);
        if name != "." && name != ".." {
            out.push(DirRecord {
                name,
                attributes,
                size: size.max(0) as u64,
                modified,
            });
        }
        if next == 0 {
            break;
        }
        // Records are 8-byte aligned and move forward; anything else ends the parse.
        if next < 64 || !next.is_multiple_of(8) {
            break;
        }
        at = match at.checked_add(next as usize) {
            Some(n) => n,
            None => break,
        };
    }
    out
}

/// The deny list's Windows additions (§7), on top of
/// [`super::secret_reason`]: the user's registry hive, saved remote
/// desktop connections, the Credential Manager, DPAPI and vault folders,
/// and `AppData` (a profile's application data: tokens of every program
/// the person uses). Only applied on Windows, so the Unix list is
/// unchanged.
pub fn windows_secret_reason(rel: &str) -> Option<&'static str> {
    let parts: Vec<String> = rel.split('/').map(fold).filter(|p| !p.is_empty()).collect();
    let name = parts.last().map(String::as_str).unwrap_or("");
    if parts.iter().any(|p| p == "appdata") {
        return Some("application data");
    }
    for pair in parts.windows(2) {
        if pair[0] == "microsoft" && matches!(pair[1].as_str(), "credentials" | "protect" | "vault") {
            return Some("credentials");
        }
    }
    if name.starts_with("ntuser.dat") || name.starts_with("usrclass.dat") {
        return Some("user registry");
    }
    if name.ends_with(".rdp") {
        return Some("remote desktop profile");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_LIMIT: Limits = Limits { max_size: None };

    fn file(volume: u64) -> Seen {
        Seen {
            links: 1,
            size: 10,
            volume,
            ..Seen::default()
        }
    }

    fn dir(volume: u64) -> Seen {
        Seen {
            attributes: ATTR_DIRECTORY,
            directory: true,
            links: 1,
            volume,
            ..Seen::default()
        }
    }

    #[test]
    fn statuses_map_to_the_jails_refusals() {
        for s in [
            STATUS_REPARSE_POINT_ENCOUNTERED,
            STATUS_STOPPED_ON_SYMLINK,
            STATUS_IO_REPARSE_TAG_NOT_HANDLED,
        ] {
            for step in [Step::Enter, Step::LastFile, Step::LastDir] {
                assert_eq!(refusal_of_status(s, step), Some(Refusal::Symlink));
            }
        }
        assert_eq!(
            refusal_of_status(STATUS_OBJECT_NAME_NOT_FOUND, Step::LastFile),
            Some(Refusal::NotFound)
        );
        assert_eq!(
            refusal_of_status(STATUS_OBJECT_PATH_NOT_FOUND, Step::Enter),
            Some(Refusal::NotFound)
        );
        // A file on the way is "not there" (as ENOTDIR is on Unix); as the last name it is not a file.
        assert_eq!(
            refusal_of_status(STATUS_NOT_A_DIRECTORY, Step::Enter),
            Some(Refusal::NotFound)
        );
        assert_eq!(
            refusal_of_status(STATUS_NOT_A_DIRECTORY, Step::LastDir),
            Some(Refusal::NotAFile)
        );
        assert_eq!(
            refusal_of_status(STATUS_FILE_IS_A_DIRECTORY, Step::LastFile),
            Some(Refusal::NotAFile)
        );
        assert_eq!(
            refusal_of_status(STATUS_OBJECT_NAME_INVALID, Step::LastFile),
            Some(Refusal::Invalid)
        );
        assert_eq!(refusal_of_status(STATUS_ACCESS_DENIED, Step::LastFile), None);
        assert_eq!(refusal_of_status(STATUS_SHARING_VIOLATION, Step::Enter), None);
    }

    #[test]
    fn change_statuses_map_to_the_writers_errnos() {
        assert_eq!(errno_of_status(STATUS_OBJECT_NAME_COLLISION), Some(libc::EEXIST));
        assert_eq!(errno_of_status(STATUS_DIRECTORY_NOT_EMPTY), Some(libc::ENOTEMPTY));
        assert_eq!(errno_of_status(STATUS_OBJECT_NAME_NOT_FOUND), Some(libc::ENOENT));
        assert_eq!(errno_of_status(STATUS_REPARSE_POINT_ENCOUNTERED), Some(libc::ELOOP));
        assert_eq!(errno_of_status(STATUS_NOT_SAME_DEVICE), Some(libc::EXDEV));
        assert_eq!(errno_of_status(STATUS_DISK_FULL), Some(libc::ENOSPC));
        assert_eq!(errno_of_status(STATUS_ACCESS_DENIED), None);
        assert_eq!(errno_of_status(STATUS_SHARING_VIOLATION), None);
    }

    #[test]
    fn a_reparse_point_of_any_kind_is_a_link() {
        let mut s = file(7);
        s.attributes |= ATTR_REPARSE_POINT;
        assert_eq!(check_seen(&s, Step::LastFile, 7, NO_LIMIT), Err(Refusal::Symlink));
        // A junction (a folder that is a reparse point) on the way.
        let mut j = dir(7);
        j.attributes |= ATTR_REPARSE_POINT;
        j.reparse_tag = 0xA000_0003; // IO_REPARSE_TAG_MOUNT_POINT
        assert_eq!(check_seen(&j, Step::Enter, 7, NO_LIMIT), Err(Refusal::Symlink));
        // A tag without the attribute (never expected) is refused all the same.
        let mut t = file(7);
        t.reparse_tag = 0xA000_000C; // IO_REPARSE_TAG_SYMLINK
        assert_eq!(check_seen(&t, Step::LastFile, 7, NO_LIMIT), Err(Refusal::Symlink));
    }

    #[test]
    fn kind_volume_links_and_size_are_checked_on_the_handle() {
        assert_eq!(check_seen(&file(7), Step::LastFile, 7, NO_LIMIT), Ok(()));
        assert_eq!(check_seen(&dir(7), Step::LastDir, 7, NO_LIMIT), Ok(()));
        assert_eq!(check_seen(&dir(7), Step::Enter, 7, NO_LIMIT), Ok(()));
        assert_eq!(check_seen(&dir(7), Step::LastFile, 7, NO_LIMIT), Err(Refusal::NotAFile));
        assert_eq!(check_seen(&file(7), Step::LastDir, 7, NO_LIMIT), Err(Refusal::NotAFile));
        assert_eq!(check_seen(&file(7), Step::Enter, 7, NO_LIMIT), Err(Refusal::NotFound));
        // Another volume mounted in the tree is not the root.
        assert_eq!(check_seen(&file(8), Step::LastFile, 7, NO_LIMIT), Err(Refusal::Outside));
        assert_eq!(check_seen(&dir(8), Step::Enter, 7, NO_LIMIT), Err(Refusal::Outside));
        // A hard link, a file being deleted.
        let mut h = file(7);
        h.links = 2;
        assert_eq!(check_seen(&h, Step::LastFile, 7, NO_LIMIT), Err(Refusal::Linked));
        let mut d = file(7);
        d.delete_pending = true;
        assert_eq!(check_seen(&d, Step::LastFile, 7, NO_LIMIT), Err(Refusal::NotFound));
        let mut dev = file(7);
        dev.attributes |= ATTR_DEVICE;
        assert_eq!(check_seen(&dev, Step::LastFile, 7, NO_LIMIT), Err(Refusal::NotAFile));
        // A folder may have any link count (its `.` entries).
        let mut many = dir(7);
        many.links = 5;
        assert_eq!(check_seen(&many, Step::LastDir, 7, NO_LIMIT), Ok(()));
        let small = Limits { max_size: Some(9) };
        assert_eq!(
            check_seen(&file(7), Step::LastFile, 7, small),
            Err(Refusal::TooLarge { size: 10, max: 9 })
        );
        assert_eq!(
            check_seen(&file(7), Step::LastFile, 7, Limits { max_size: Some(10) }),
            Ok(())
        );
    }

    #[test]
    fn final_paths_become_drive_paths_and_network_ones_are_refused() {
        assert_eq!(dos_path(r"\\?\C:\Users\u\code").as_deref(), Some(r"C:\Users\u\code"));
        assert_eq!(dos_path(r"\\?\D:").as_deref(), Some(r"D:\"));
        assert_eq!(dos_path(r"\\?\D:\").as_deref(), Some(r"D:\"));
        assert_eq!(dos_path(r"C:\x").as_deref(), Some(r"C:\x"));
        for p in [
            r"\\?\UNC\server\share\code",
            r"\\server\share",
            r"\\?\Volume{0b3c2a7e-0000-0000-0000-100000000000}\code",
            r"\\.\PhysicalDrive0",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\x",
            r"C:code",
            "",
        ] {
            assert_eq!(dos_path(p), None, "{p}");
        }
    }

    #[test]
    fn the_stored_name_is_cut_from_the_final_path_without_case() {
        let root = r"C:\Users\u\code";
        assert_eq!(rel_under(root, r"C:\Users\u\code\a\b.txt").as_deref(), Some("a/b.txt"));
        assert_eq!(rel_under(root, r"c:\users\U\CODE\A\B.txt").as_deref(), Some("A/B.txt"));
        assert_eq!(rel_under(root, root).as_deref(), Some(""));
        // A sibling whose name starts with the root's is not under it.
        assert_eq!(rel_under(root, r"C:\Users\u\codeX\a.txt"), None);
        assert_eq!(rel_under(root, r"C:\Users\u\other\a.txt"), None);
        assert_eq!(rel_under(root, r"D:\Users\u\code\a.txt"), None);
        assert_eq!(rel_under(root, r"C:\Users\u"), None);
        // Non-ASCII names compare without case as NTFS does.
        assert_eq!(
            rel_under(r"C:\Ärger", r"C:\ärger\Ölfass.md").as_deref(),
            Some("Ölfass.md")
        );
        // A drive root as the root (refused elsewhere as too broad; the rule still holds).
        assert_eq!(rel_under(r"C:\", r"C:\a\b").as_deref(), Some("a/b"));
    }

    fn record(next: u32, name: &str, attributes: u32, size: i64, modified: i64) -> Vec<u8> {
        let units: Vec<u16> = name.encode_utf16().collect();
        let mut b = vec![0u8; 64];
        b[0..4].copy_from_slice(&next.to_le_bytes());
        b[24..32].copy_from_slice(&modified.to_le_bytes());
        b[40..48].copy_from_slice(&size.to_le_bytes());
        b[56..60].copy_from_slice(&attributes.to_le_bytes());
        b[60..64].copy_from_slice(&((units.len() * 2) as u32).to_le_bytes());
        for u in units {
            b.extend(u.to_le_bytes());
        }
        b
    }

    fn padded(mut r: Vec<u8>) -> Vec<u8> {
        while !r.len().is_multiple_of(8) {
            r.push(0);
        }
        r
    }

    #[test]
    fn listing_records_are_parsed_and_bounded() {
        // 2024-01-01T00:00:00Z as a FILETIME.
        let t = 133_485_408_000_000_000;
        let a = padded(record(0, ".", ATTR_DIRECTORY, 0, t));
        let b = padded(record(0, "notes.md", 0x20, 42, t));
        let c = padded(record(0, "link", ATTR_REPARSE_POINT, 0, t));
        let mut buf = Vec::new();
        for (i, r) in [&a, &b, &c].iter().enumerate() {
            let mut r = (*r).clone();
            let next = if i == 2 { 0 } else { r.len() as u32 };
            r[0..4].copy_from_slice(&next.to_le_bytes());
            buf.extend(r);
        }
        let got = parse_dir_records(&buf);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0].name, "notes.md");
        assert_eq!(got[0].size, 42);
        assert_eq!(filetime_ms(got[0].modified), 1_704_067_200_000);
        assert_eq!(got[1].attributes, ATTR_REPARSE_POINT);
        // A record claiming a name longer than the buffer, a next offset that does not move
        // forward, a truncated buffer: the parse ends, never reads past the end.
        let mut bad = record(0, "x", 0, 0, 0);
        bad[60..64].copy_from_slice(&1000u32.to_le_bytes());
        assert!(parse_dir_records(&bad).is_empty());
        let mut looped = padded(record(0, "y", 0, 0, 0));
        looped[0..4].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse_dir_records(&looped).len(), 1);
        let mut odd = padded(record(0, "z", 0, 0, 0));
        odd[0..4].copy_from_slice(&13u32.to_le_bytes());
        assert_eq!(parse_dir_records(&odd).len(), 1);
        assert!(parse_dir_records(&buf[..30]).is_empty());
        assert!(parse_dir_records(&[]).is_empty());
        assert_eq!(filetime_ms(0), 0);
    }

    #[test]
    fn file_ids_fold_to_the_low_half_on_ntfs() {
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&0x1234_5678u64.to_le_bytes());
        assert_eq!(fold_file_id(id), 0x1234_5678);
        let mut refs = id;
        refs[8] = 1;
        assert_ne!(fold_file_id(refs), fold_file_id(id));
    }

    #[test]
    fn windows_secret_names_are_refused_and_near_misses_are_not() {
        for (p, why) in [
            ("NTUSER.DAT", "user registry"),
            ("ntuser.dat.LOG1", "user registry"),
            ("UsrClass.dat", "user registry"),
            ("work/office.rdp", "remote desktop profile"),
            ("Office.RDP", "remote desktop profile"),
            ("AppData/Local/x.txt", "application data"),
            ("AppData", "application data"),
            ("a/APPDATA./b", "application data"),
            ("Microsoft/Credentials/abc", "credentials"),
            ("x/Microsoft/Protect/S-1-5-21-1/key", "credentials"),
            ("Microsoft/Vault", "credentials"),
        ] {
            assert_eq!(windows_secret_reason(p), Some(why), "{p}");
        }
        for p in [
            "ntuser.md",
            "rdp.md",
            "notes.rdp.txt",
            "app-data/x",
            "Microsoft/readme.md",
            "credentials-notes/Microsoft/x",
            "src/vault/mod.rs",
        ] {
            assert_eq!(windows_secret_reason(p), None, "{p}");
        }
    }
}
