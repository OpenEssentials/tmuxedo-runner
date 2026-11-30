//! The jail's Windows engine (docs/design/windows.md §7): the same steps
//! and the same API as `unix.rs`, on handles.
//!
//! - ROOT: `CreateFileW(root, FILE_FLAG_BACKUP_SEMANTICS |
//!   FILE_FLAG_OPEN_REPARSE_POINT)`; a root that is itself a reparse point
//!   is `Symlink`, one on a network share is `Outside`. Its volume serial
//!   and file id are kept (`FILE_ID_INFO`).
//! - WALK: one `NtCreateFile` a component, `RootDirectory` = the folder
//!   already held, `ObjectName` = that one name, `OBJ_CASE_INSENSITIVE |
//!   OBJ_DONT_REPARSE`, `FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT`.
//!   `OBJ_DONT_REPARSE` fails the open at any reparse point;
//!   `FILE_OPEN_REPARSE_POINT` opens a reparse point itself instead of
//!   following it, and the attribute check refuses it. Each holds alone:
//!   [`Engine::Walk`] runs without `OBJ_DONT_REPARSE` (as a build that
//!   does not know the flag does), and the suite runs both.
//! - LAST: a look first (attributes only, nothing followed), then the open
//!   with `FILE_NON_DIRECTORY_FILE` (or directory), read access, sharing
//!   read, write and delete (the owner's files are never locked).
//! - CHECK: `FileAttributeTagInfo` (no reparse point), `FileStandardInfo`
//!   (kind, one name, size, not being deleted), `FileIdInfo` (the root's
//!   volume): `winrules::check_seen`.
//! - NAME: `GetFinalPathNameByHandleW` (normalised, long names: an 8.3
//!   short name or another case is reported as stored) must be under the
//!   root's final path; the deny list runs again on it.
//! - USE: only the handle.
//!
//! Changes (`Parent`) are relative opens and `NtSetInformationFile` on a
//! handle opened without following anything: rename never replaces unless
//! asked (`ReplaceIfExists` false), delete is by handle disposition.

use super::winrules::{self, Seen, Step};
use super::*;
use std::ffi::{CStr, CString, OsString};
use std::fs::{File, Metadata};
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    NtCreateFile, NtQueryDirectoryFile, NtSetInformationFile, FILE_CREATE, FILE_DIRECTORY_FILE,
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows_sys::Win32::Foundation::{
    RtlNtStatusToDosError, HANDLE, INVALID_HANDLE_VALUE, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FileAttributeTagInfo, FileIdInfo, FileStandardInfo, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_INFO, FILE_STANDARD_INFO, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

// Access rights (winnt.h), spelled out so the meaning is in one place.
const FILE_READ_DATA: u32 = 0x0001;
const FILE_LIST_DIRECTORY: u32 = 0x0001;
const FILE_READ_EA: u32 = 0x0008;
const FILE_TRAVERSE: u32 = 0x0020;
const FILE_READ_ATTRIBUTES: u32 = 0x0080;
const DELETE: u32 = 0x0001_0000;
const READ_CONTROL: u32 = 0x0002_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

/// A folder on the way: list it, open names inside it, read what it is.
const DIR_ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
/// A file to read (`FILE_GENERIC_READ`).
const FILE_ACCESS: u32 = FILE_READ_DATA | FILE_READ_ATTRIBUTES | FILE_READ_EA | READ_CONTROL | SYNCHRONIZE;
/// Only what it is (the look before an open, `kind_of`, `identity_of`).
const LOOK_ACCESS: u32 = FILE_READ_ATTRIBUTES | SYNCHRONIZE;

// NtSetInformationFile classes and flags (ntifs.h).
const FILE_RENAME_INFORMATION_CLASS: i32 = 10;
const FILE_DISPOSITION_INFORMATION_CLASS: i32 = 13;
const FILE_DISPOSITION_INFORMATION_EX_CLASS: i32 = 64;
const FILE_RENAME_INFORMATION_EX_CLASS: i32 = 65;
const FILE_RENAME_REPLACE_IF_EXISTS: u32 = 0x1;
const FILE_RENAME_POSIX_SEMANTICS: u32 = 0x2;
const FILE_DISPOSITION_DELETE: u32 = 0x1;
const FILE_DISPOSITION_POSIX_SEMANTICS: u32 = 0x2;
const FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE: u32 = 0x10;
const FILE_DIRECTORY_INFORMATION_CLASS: i32 = 1;

/// Set once the system refuses `OBJ_DONT_REPARSE` as a parameter (a build
/// older than the flag): every later open goes without it, and the
/// attribute check alone refuses reparse points (§7, "Open").
static NO_DONT_REPARSE: AtomicBool = AtomicBool::new(false);

/// `ERROR_NOT_SUPPORTED`, and what a lossy final path reports.
pub const UNSUPPORTED: i32 = 50;

fn dos(status: i32) -> i32 {
    // SAFETY: a pure conversion of a status code.
    unsafe { RtlNtStatusToDosError(status) as i32 }
}

fn last_error() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(UNSUPPORTED)
}

fn wide_name(name: &str) -> Vec<u16> {
    name.encode_utf16().collect()
}

/// `NtCreateFile` of one `name` (no separators: the jail validated it)
/// relative to `dir`, never following a reparse point at it. Returns the
/// raw `NTSTATUS` on failure.
fn nt_open(dir: &File, name: &[u16], access: u32, disposition: u32, options: u32, engine: Engine) -> Result<File, i32> {
    let len = u16::try_from(name.len() * 2).map_err(|_| winrules::STATUS_NAME_TOO_LONG)?;
    let us = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: if name.is_empty() {
            std::ptr::null_mut()
        } else {
            name.as_ptr() as *mut u16
        },
    };
    let dont_reparse = engine == Engine::Auto && !NO_DONT_REPARSE.load(Ordering::Relaxed);
    let attrs = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.as_raw_handle() as HANDLE,
        ObjectName: &us,
        Attributes: OBJ_CASE_INSENSITIVE | if dont_reparse { OBJ_DONT_REPARSE } else { 0 },
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut h: HANDLE = std::ptr::null_mut();
    // SAFETY: zeroed plain data the call fills.
    let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a live local (the name buffer outlives the call); the handle is checked.
    let status = unsafe {
        NtCreateFile(
            &mut h,
            access,
            &attrs,
            &mut io,
            std::ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            SHARE_ALL,
            disposition,
            options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status == winrules::STATUS_INVALID_PARAMETER && dont_reparse {
        // An older build that does not know the flag: remember, and decide by the attributes alone.
        NO_DONT_REPARSE.store(true, Ordering::Relaxed);
        return nt_open(dir, name, access, disposition, options, Engine::Walk);
    }
    if status < 0 {
        return Err(status);
    }
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return Err(winrules::STATUS_INVALID_PARAMETER);
    }
    // SAFETY: the system just returned this handle and nothing else owns it.
    Ok(unsafe { File::from_raw_handle(h as RawHandle) })
}

fn info<T>(f: &File, class: i32) -> Result<T, i32> {
    // SAFETY: plain data the call fills; the size passed is the buffer's.
    let mut v: T = unsafe { std::mem::zeroed() };
    // SAFETY: as above; a valid handle.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            f.as_raw_handle() as HANDLE,
            class,
            &mut v as *mut T as *mut core::ffi::c_void,
            std::mem::size_of::<T>() as u32,
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    Ok(v)
}

/// The volume serial and the (folded) file id of a handle.
fn file_id(f: &File) -> Result<(u64, u64), i32> {
    let id: FILE_ID_INFO = info(f, FileIdInfo)?;
    Ok((id.VolumeSerialNumber, winrules::fold_file_id(id.FileId.Identifier)))
}

/// Step 6's facts about an open handle.
fn seen(f: &File) -> Result<Seen, i32> {
    let tag: FILE_ATTRIBUTE_TAG_INFO = info(f, FileAttributeTagInfo)?;
    let std_info: FILE_STANDARD_INFO = info(f, FileStandardInfo)?;
    let (volume, _) = file_id(f)?;
    Ok(Seen {
        attributes: tag.FileAttributes,
        reparse_tag: tag.ReparseTag,
        links: std_info.NumberOfLinks,
        directory: std_info.Directory,
        delete_pending: std_info.DeletePending,
        size: std_info.EndOfFile.max(0) as u64,
        volume,
    })
}

/// The handle's final path (`GetFinalPathNameByHandleW`, normalised, DOS
/// volume name) as a drive path; a handle on a network share is `Outside`.
fn final_path(f: &File) -> Result<String, Refusal> {
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: the buffer's length is passed; a valid handle.
        let n = unsafe { GetFinalPathNameByHandleW(f.as_raw_handle() as HANDLE, buf.as_mut_ptr(), buf.len() as u32, 0) }
            as usize;
        if n == 0 {
            return Err(Refusal::Unreadable(last_error()));
        }
        if n >= buf.len() {
            if n > 32 * 1024 {
                return Err(Refusal::Unreadable(UNSUPPORTED));
            }
            buf.resize(n + 1, 0);
            continue;
        }
        let s = OsString::from_wide(&buf[..n]);
        let s = s.to_str().ok_or(Refusal::Unreadable(UNSUPPORTED))?;
        return winrules::dos_path(s).ok_or(Refusal::Outside);
    }
}

/// The handle of an absolute folder path, the last component not followed.
fn open_dir_path(path: &Path) -> Result<File, i32> {
    let mut w: Vec<u16> = path.as_os_str().encode_wide().collect();
    if w.contains(&0) {
        return Err(winrules::STATUS_OBJECT_NAME_INVALID);
    }
    w.push(0);
    // SAFETY: a NUL-terminated path; the handle is checked.
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            DIR_ACCESS,
            SHARE_ALL,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        return Err(last_error());
    }
    // SAFETY: the system just returned this handle and nothing else owns it.
    Ok(unsafe { File::from_raw_handle(h as RawHandle) })
}

fn meta_of(f: &File) -> Result<Metadata, Refusal> {
    f.metadata()
        .map_err(|e| Refusal::Unreadable(e.raw_os_error().unwrap_or(UNSUPPORTED)))
}

fn unreadable(status: i32) -> Refusal {
    Refusal::Unreadable(dos(status))
}

/// The atomic Linux resolution never applies here.
pub fn openat2_supported() -> bool {
    false
}

/// `(volume, file id)` of an open file: what the writer compares to know a
/// name still leads to the file it checked. `Metadata` on stable Rust has
/// neither on Windows, so the handle is asked.
pub fn identity(file: &File, _meta: &Metadata) -> (u64, u64) {
    file_id(file).unwrap_or((0, 0))
}

/// The entries of an open folder (a handle from [`Root::open_dir`] or
/// [`Root::open_self`]), at most `max`; the flag says more were there.
/// Names and facts come from the folder's own handle
/// (`NtQueryDirectoryFile`); nothing is opened and no link is followed: a
/// reparse point of any kind is listed as a link.
pub fn read_entries(dir: &File, max: usize) -> Result<(Vec<Listed>, bool), Refusal> {
    let (volume, _) = file_id(dir).map_err(Refusal::Unreadable)?;
    // u64 backing keeps the records 8-byte aligned, as the system writes them.
    let mut buf = vec![0u64; 8 * 1024];
    let mut out = Vec::new();
    let mut restart = true;
    loop {
        // SAFETY: zeroed plain data the call fills.
        let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        // SAFETY: a synchronous folder handle, a buffer of the size passed, no event or APC.
        let status = unsafe {
            NtQueryDirectoryFile(
                dir.as_raw_handle() as HANDLE,
                std::ptr::null_mut(),
                None,
                std::ptr::null(),
                &mut io,
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                (buf.len() * 8) as u32,
                FILE_DIRECTORY_INFORMATION_CLASS,
                false,
                std::ptr::null(),
                restart,
            )
        };
        restart = false;
        if status == winrules::STATUS_NO_MORE_FILES {
            break;
        }
        if status < 0 {
            return Err(unreadable(status));
        }
        let len = io.Information.min(buf.len() * 8);
        // SAFETY: the u64 buffer viewed as bytes, within its length.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, len) };
        for r in winrules::parse_dir_records(bytes) {
            if out.len() >= max {
                return Ok((out, true));
            }
            let kind = if r.attributes & winrules::ATTR_REPARSE_POINT != 0 {
                EntryKind::Link
            } else if r.attributes & winrules::ATTR_DIRECTORY != 0 {
                EntryKind::Dir
            } else if r.attributes & winrules::ATTR_DEVICE != 0 {
                EntryKind::Other
            } else {
                EntryKind::File
            };
            out.push(Listed {
                name: r.name.into(),
                kind,
                size: if kind == EntryKind::File { r.size } else { 0 },
                mtime_ms: winrules::filetime_ms(r.modified),
                dev: volume,
            });
        }
        if len == 0 {
            break;
        }
    }
    Ok((out, false))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Want {
    File,
    Dir,
}

/// A folder the jail opens files under, held as an open directory handle.
#[derive(Debug)]
pub struct Root {
    pub(super) dir: File,
    /// The final path the system reports for the handle (`C:\…`).
    pub(super) real: PathBuf,
    /// The path the root was opened by.
    pub(super) given: PathBuf,
    /// `real` as text, for the step 7 comparison.
    real_s: String,
    volume: u64,
    id: u64,
}

impl Root {
    /// Open a root by its absolute path. The last component is not
    /// followed: a root that is itself a link or a junction is `Symlink`.
    /// A root on a network share is `Outside` (§6).
    pub fn open(path: &Path) -> Result<Root, Refusal> {
        if !path.is_absolute() {
            return Err(Refusal::Invalid);
        }
        let text = path.to_str().ok_or(Refusal::Invalid)?;
        if winrules::dos_path(text).is_none() {
            return Err(Refusal::Outside);
        }
        let dir = open_dir_path(path).map_err(|_| Refusal::RootGone)?;
        let s = seen(&dir).map_err(|_| Refusal::RootGone)?;
        if s.attributes & winrules::ATTR_REPARSE_POINT != 0 || s.reparse_tag != 0 {
            return Err(Refusal::Symlink);
        }
        if !s.directory && s.attributes & winrules::ATTR_DIRECTORY == 0 {
            return Err(Refusal::RootGone);
        }
        let real_s = final_path(&dir)?;
        let (volume, id) = file_id(&dir).map_err(|_| Refusal::RootGone)?;
        Ok(Root {
            dir,
            real: PathBuf::from(&real_s),
            given: path.to_path_buf(),
            real_s,
            volume,
            id,
        })
    }

    /// Open a root whose path comes from the runner's own records (a chat's
    /// work folder, a pane's repository), where a link or junction AT the
    /// root is the person's own layout: the path is made real once, then
    /// opened as [`Root::open`] does. Never for a path a client supplied.
    pub fn open_trusted(path: &Path) -> Result<Root, Refusal> {
        let real = path.canonicalize().map_err(|_| Refusal::RootGone)?;
        let text = real.to_str().ok_or(Refusal::RootGone)?;
        let plain = winrules::dos_path(text).ok_or(Refusal::Outside)?;
        let mut root = Root::open(Path::new(&plain))?;
        root.given = path.to_path_buf();
        Ok(root)
    }

    /// The root's real path (what the system reports for its handle).
    pub fn real(&self) -> &Path {
        &self.real
    }

    /// Does the root's path still lead to the folder that was opened? False
    /// once it was moved, removed or replaced (`root_gone`).
    pub fn is_current(&self) -> bool {
        let Ok(f) = open_dir_path(&self.real) else {
            return false;
        };
        let plain = seen(&f).is_ok_and(|s| {
            s.attributes & winrules::ATTR_REPARSE_POINT == 0
                && (s.directory || s.attributes & winrules::ATTR_DIRECTORY != 0)
        });
        plain && file_id(&f).ok() == Some((self.volume, self.id))
    }

    /// Open the regular file at `rel` (relative, `/`-separated).
    pub fn open_file(&self, rel: &str, limits: Limits) -> Result<Opened, Refusal> {
        self.open_with(rel, Want::File, limits, Engine::Auto)
    }

    /// Open the folder at `rel` (relative, `/`-separated).
    pub fn open_dir(&self, rel: &str) -> Result<Opened, Refusal> {
        self.open_with(rel, Want::Dir, Limits::default(), Engine::Auto)
    }

    #[cfg(test)]
    pub(crate) fn open_file_with(&self, rel: &str, limits: Limits, engine: Engine) -> Result<Opened, Refusal> {
        self.open_with(rel, Want::File, limits, engine)
    }

    /// The root folder itself, as a readable handle (for a listing of `""`).
    /// Reopened from the held handle, never by the root's path.
    pub fn open_self(&self) -> Result<Opened, Refusal> {
        let file = self.reopen_root()?;
        let meta = meta_of(&file)?;
        Ok(Opened {
            file,
            meta,
            real: self.real.clone(),
            rel: String::new(),
        })
    }

    /// The volume the root is on (an entry on another one is a mount).
    pub fn dev(&self) -> u64 {
        self.volume
    }

    fn reopen_root(&self) -> Result<File, Refusal> {
        let file = nt_open(&self.dir, &[], DIR_ACCESS, FILE_OPEN, FILE_DIRECTORY_FILE, Engine::Auto)
            .map_err(|_| Refusal::RootGone)?;
        if file_id(&file).ok() != Some((self.volume, self.id)) {
            return Err(Refusal::RootGone);
        }
        Ok(file)
    }

    pub(super) fn open_with(&self, rel: &str, want: Want, limits: Limits, engine: Engine) -> Result<Opened, Refusal> {
        let parts = validate(rel)?;
        if let Some(why) = secret_reason(rel) {
            return Err(Refusal::Secret(why));
        }
        let (name, parents) = parts.split_last().ok_or(Refusal::Invalid)?;
        let held;
        let parent: &File = if parents.is_empty() {
            &self.dir
        } else {
            held = self.enter_all(parents, engine)?;
            &held
        };
        let (file, meta) = self.open_last(parent, name, want, limits, engine)?;
        let (real, rel) = self.stored(&file)?;
        if let Some(why) = secret_reason(&rel) {
            return Err(Refusal::Secret(why));
        }
        Ok(Opened { file, meta, real, rel })
    }

    /// Step 7: the handle's final path, which must be under the root's,
    /// and the stored name relative to it.
    fn stored(&self, f: &File) -> Result<(PathBuf, String), Refusal> {
        let got = final_path(f)?;
        let rel = winrules::rel_under(&self.real_s, &got).ok_or(Refusal::Outside)?;
        Ok((PathBuf::from(got), rel))
    }

    /// The handle of the folder `parents` leads to, entering no reparse point.
    fn enter_all(&self, parents: &[&str], engine: Engine) -> Result<File, Refusal> {
        let mut held: Option<File> = None;
        for p in parents {
            let dir = held.as_ref().unwrap_or(&self.dir);
            let next = nt_open(dir, &wide_name(p), DIR_ACCESS, FILE_OPEN, FILE_DIRECTORY_FILE, engine)
                .map_err(|s| winrules::refusal_of_status(s, Step::Enter).unwrap_or_else(|| unreadable(s)))?;
            let s = seen(&next).map_err(Refusal::Unreadable)?;
            winrules::check_seen(&s, Step::Enter, self.volume, Limits::default())?;
            held = Some(next);
        }
        held.ok_or(Refusal::Invalid)
    }

    /// Steps 4 to 6 for the last name: a look (nothing followed), the open
    /// for the wanted kind, the check on the handle.
    fn open_last(
        &self,
        parent: &File,
        name: &str,
        want: Want,
        limits: Limits,
        engine: Engine,
    ) -> Result<(File, Metadata), Refusal> {
        let step = match want {
            Want::File => Step::LastFile,
            Want::Dir => Step::LastDir,
        };
        let w = wide_name(name);
        // The look decides only WHY something is refused (a link is a link, whatever the
        // wanted kind); what is opened below is checked again on its own handle.
        let look = nt_open(parent, &w, LOOK_ACCESS, FILE_OPEN, 0, engine)
            .map_err(|s| winrules::refusal_of_status(s, step).unwrap_or_else(|| unreadable(s)))?;
        let s = seen(&look).map_err(Refusal::Unreadable)?;
        winrules::check_seen(&s, step, self.volume, Limits::default()).or_else(|r| match r {
            // Links and size are decided on the real handle.
            Refusal::Linked | Refusal::TooLarge { .. } => Ok(()),
            r => Err(r),
        })?;
        drop(look);
        let (access, options) = match want {
            Want::File => (FILE_ACCESS, FILE_NON_DIRECTORY_FILE),
            Want::Dir => (DIR_ACCESS, FILE_DIRECTORY_FILE),
        };
        let file = nt_open(parent, &w, access, FILE_OPEN, options, engine)
            .map_err(|s| winrules::refusal_of_status(s, step).unwrap_or_else(|| unreadable(s)))?;
        let s = seen(&file).map_err(Refusal::Unreadable)?;
        winrules::check_seen(&s, step, self.volume, limits)?;
        let meta = meta_of(&file)?;
        Ok((file, meta))
    }

    /// The parent folder of `rel` and its last name: the lexical rule and
    /// the deny list on the request, the parents entered without following
    /// anything, then the parent's stored path checked again.
    pub fn open_parent(&self, rel: &str) -> Result<Parent, Refusal> {
        let parts = validate(rel)?;
        if let Some(why) = secret_reason(rel) {
            return Err(Refusal::Secret(why));
        }
        let (name, parents) = parts.split_last().ok_or(Refusal::Invalid)?;
        let dir = if parents.is_empty() {
            self.reopen_root()?
        } else {
            self.enter_all(parents, Engine::Auto)?
        };
        let (_, stored) = self.stored(&dir)?;
        let srel = if stored.is_empty() {
            (*name).to_string()
        } else {
            format!("{stored}/{name}")
        };
        if let Some(why) = secret_reason(&srel) {
            return Err(Refusal::Secret(why));
        }
        Ok(Parent {
            dir,
            name: (*name).to_string(),
            rel: srel,
            cname: CString::new(*name).map_err(|_| Refusal::Invalid)?,
        })
    }

    /// Open the regular file (or folder) at the parent's name, with every
    /// check [`Root::open_file`] makes on the handle.
    pub fn open_in(&self, p: &Parent, dir: bool) -> Result<(File, Metadata), Refusal> {
        let want = if dir { Want::Dir } else { Want::File };
        self.open_last(&p.dir, &p.name, want, Limits::default(), Engine::Auto)
    }
}

/// What [`Parent::kind`] saw at the name, without following it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Missing,
    File,
    Dir,
    Link,
    Other,
}

/// The folder a request's last component lives in, held open, and that
/// name. `rel` is the stored (filesystem-reported) path of the target.
#[derive(Debug)]
pub struct Parent {
    pub dir: File,
    pub name: String,
    pub rel: String,
    cname: CString,
}

#[cfg(test)]
thread_local! {
    /// Tests: make the next swap or rename fail as a crash would (EIO).
    pub(crate) static FAIL_SWAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn injected_failure() -> bool {
    #[cfg(test)]
    {
        FAIL_SWAP.with(|f| f.replace(false))
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// A change's status as the errno the writer reads (`fs/write.rs`):
/// anything without a meaning of its own is "refused" (`EACCES`).
fn errno(status: i32) -> i32 {
    winrules::errno_of_status(status).unwrap_or(libc::EACCES)
}

fn name_of(name: &CStr) -> Result<Vec<u16>, i32> {
    name.to_str().map(wide_name).map_err(|_| libc::EINVAL)
}

/// `NtSetInformationFile` with a class and a byte buffer (8-byte aligned).
fn set_info(f: &File, class: i32, data: &[u64], len: usize) -> i32 {
    // SAFETY: zeroed plain data the call fills.
    let mut io: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: a valid handle and a buffer of at least `len` bytes.
    unsafe {
        NtSetInformationFile(
            f.as_raw_handle() as HANDLE,
            &mut io,
            data.as_ptr() as *const core::ffi::c_void,
            len as u32,
            class,
        )
    }
}

/// A `FILE_RENAME_INFORMATION` naming `to` in the folder `dir`.
fn rename_info(flags: u32, dir: &File, to: &[u16]) -> (Vec<u64>, usize) {
    let off = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
    let len = off + to.len() * 2;
    let mut buf = vec![0u64; len.div_ceil(8) + 1];
    // SAFETY: the buffer holds `len` bytes, 8-byte aligned; the fields are written at their offsets.
    unsafe {
        let base = buf.as_mut_ptr() as *mut u8;
        std::ptr::write_unaligned(base as *mut u32, flags);
        let root_at = std::mem::offset_of!(FILE_RENAME_INFORMATION, RootDirectory);
        std::ptr::write_unaligned(base.add(root_at) as *mut HANDLE, dir.as_raw_handle() as HANDLE);
        let len_at = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileNameLength);
        std::ptr::write_unaligned(base.add(len_at) as *mut u32, (to.len() * 2) as u32);
        std::ptr::copy_nonoverlapping(to.as_ptr() as *const u8, base.add(off), to.len() * 2);
    }
    (buf, len)
}

impl Parent {
    fn open_at(&self, name: &[u16], access: u32, disposition: u32, options: u32) -> Result<File, i32> {
        nt_open(&self.dir, name, access, disposition, options, Engine::Auto)
    }

    /// What is at the name now (never followed).
    pub fn kind(&self) -> Result<Kind, Refusal> {
        self.kind_of(&self.cname)
    }

    /// What is at `name` in this folder now (never followed).
    pub fn kind_of(&self, name: &CStr) -> Result<Kind, Refusal> {
        let w = name_of(name).map_err(|_| Refusal::Invalid)?;
        let f = match self.open_at(&w, LOOK_ACCESS, FILE_OPEN, 0) {
            Ok(f) => f,
            Err(s) => {
                return match winrules::refusal_of_status(s, Step::LastFile) {
                    Some(Refusal::NotFound) => Ok(Kind::Missing),
                    Some(Refusal::Symlink) => Ok(Kind::Link),
                    _ => Err(unreadable(s)),
                }
            }
        };
        let s = seen(&f).map_err(Refusal::Unreadable)?;
        Ok(
            if s.attributes & winrules::ATTR_REPARSE_POINT != 0 || s.reparse_tag != 0 {
                Kind::Link
            } else if s.directory || s.attributes & winrules::ATTR_DIRECTORY != 0 {
                Kind::Dir
            } else if s.attributes & winrules::ATTR_DEVICE != 0 {
                Kind::Other
            } else {
                Kind::File
            },
        )
    }

    /// `(volume, file id)` of whatever is at `name` in this folder, not followed.
    pub fn identity_of(&self, name: &CStr) -> Result<(u64, u64), i32> {
        let f = self
            .open_at(&name_of(name)?, LOOK_ACCESS, FILE_OPEN, 0)
            .map_err(errno)?;
        file_id(&f).map_err(|_| libc::EIO)
    }

    pub fn cname(&self) -> &CStr {
        &self.cname
    }

    /// A new temporary file in this folder (`.tmuxedo-<random>.tmp`,
    /// created exclusively, never through a link). `mode` has no meaning
    /// here: the file takes the folder's inherited DACL.
    pub fn temp(&self, _mode: u32) -> Result<(File, CString), i32> {
        for _ in 0..8 {
            let name = format!(".tmuxedo-{}.tmp", hex::encode(crate::util::random_bytes(8)));
            let access = GENERIC_WRITE | DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
            match self.open_at(&wide_name(&name), access, FILE_CREATE, FILE_NON_DIRECTORY_FILE) {
                Ok(f) => return Ok((f, CString::new(name).map_err(|_| libc::EINVAL)?)),
                Err(winrules::STATUS_OBJECT_NAME_COLLISION) => continue,
                Err(s) => return Err(errno(s)),
            }
        }
        Err(libc::EEXIST)
    }

    /// Remove `name` (a file, or with `dir` an empty folder): the name
    /// itself, never what a link points to (opened as a reparse point).
    pub fn unlink(&self, name: &CStr, dir: bool) -> Result<(), i32> {
        let options = if dir {
            FILE_DIRECTORY_FILE
        } else {
            FILE_NON_DIRECTORY_FILE
        };
        let f = self
            .open_at(
                &name_of(name)?,
                DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_OPEN,
                options,
            )
            .map_err(errno)?;
        let flags =
            FILE_DISPOSITION_DELETE | FILE_DISPOSITION_POSIX_SEMANTICS | FILE_DISPOSITION_IGNORE_READONLY_ATTRIBUTE;
        let s = set_info(&f, FILE_DISPOSITION_INFORMATION_EX_CLASS, &[u64::from(flags)], 4);
        let s = if matches!(
            s,
            winrules::STATUS_INVALID_PARAMETER | winrules::STATUS_INVALID_INFO_CLASS | winrules::STATUS_NOT_SUPPORTED
        ) {
            // Before the extended class (or on a filesystem without it): the classic one.
            set_info(&f, FILE_DISPOSITION_INFORMATION_CLASS, &[1], 1)
        } else {
            s
        };
        if s < 0 {
            return Err(errno(s));
        }
        Ok(())
    }

    /// Make the folder at the name (it inherits the parent's DACL).
    pub fn mkdir(&self) -> Result<(), i32> {
        self.open_at(&wide_name(&self.name), DIR_ACCESS, FILE_CREATE, FILE_DIRECTORY_FILE)
            .map(drop)
            .map_err(errno)
    }

    /// Rename `from` in this folder to `to`'s name in `to`'s folder, never
    /// replacing anything (`EEXIST` when something is there): the system's
    /// own no-replace rename, so there is no look-then-rename window.
    pub fn rename_noreplace(&self, from: &CStr, to: &Parent) -> Result<(), i32> {
        if injected_failure() {
            return Err(libc::EIO);
        }
        let f = self
            .open_at(
                &name_of(from)?,
                DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_OPEN,
                0,
            )
            .map_err(errno)?;
        let (buf, len) = rename_info(0, &to.dir, &wide_name(&to.name));
        let s = set_info(&f, FILE_RENAME_INFORMATION_CLASS, &buf, len);
        if s < 0 {
            return Err(errno(s));
        }
        Ok(())
    }

    /// Replace the name with `tmp` (the caller checked the target's
    /// identity just before). POSIX semantics first, so a target another
    /// program holds open (sharing delete) is still replaced.
    pub fn replace(&self, tmp: &CStr) -> Result<(), i32> {
        if injected_failure() {
            return Err(libc::EIO);
        }
        let f = self
            .open_at(
                &name_of(tmp)?,
                DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                FILE_OPEN,
                FILE_NON_DIRECTORY_FILE,
            )
            .map_err(errno)?;
        let target = wide_name(&self.name);
        let (buf, len) = rename_info(
            FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS,
            &self.dir,
            &target,
        );
        let mut s = set_info(&f, FILE_RENAME_INFORMATION_EX_CLASS, &buf, len);
        if matches!(
            s,
            winrules::STATUS_INVALID_PARAMETER | winrules::STATUS_INVALID_INFO_CLASS | winrules::STATUS_NOT_SUPPORTED
        ) {
            let (buf, len) = rename_info(1, &self.dir, &target);
            s = set_info(&f, FILE_RENAME_INFORMATION_CLASS, &buf, len);
        }
        if s < 0 {
            return Err(errno(s));
        }
        Ok(())
    }

    /// Open `name` in this folder for reading, not following a link.
    pub fn open_named(&self, name: &CStr) -> Result<File, i32> {
        self.open_at(&name_of(name)?, FILE_ACCESS, FILE_OPEN, 0).map_err(errno)
    }

    /// A no-op: NTFS journals a folder's names itself, and flushing a
    /// folder handle needs write access the jail does not take.
    pub fn sync(&self) -> Result<(), i32> {
        Ok(())
    }
}
