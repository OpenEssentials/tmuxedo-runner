//! The jail: the one path resolver for everything that opens a file a
//! client or an agent named (docs/design/file-browser.md §3.4). `chat.file`
//! and `files.share` use it today; the file browser's `fs.*` methods will.
//!
//! A request is a ROOT (a directory the runner holds open) and a relative
//! path. Resolution never follows a link and never hands the kernel a path
//! it could resolve differently from what was checked:
//!
//! 1. LEXICAL. The path is refused, never normalised: `..`, `.`, empty
//!    components, a leading `/`, `\`, `:`, control characters, a trailing
//!    dot or space, a reserved Windows device name, more than 4096 bytes,
//!    64 components or 255 bytes a component ([`validate`]).
//! 2. SECRETS, on the request: the folded path against the deny list
//!    ([`secret_reason`]).
//! 3. WALK from the root's handle (Windows: one `NtCreateFile` a
//!    component relative to the parent's handle, `OBJ_DONT_REPARSE` and
//!    `FILE_OPEN_REPARSE_POINT`, `windows.rs`). Linux 5.6+: one `openat2` with
//!    `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS |
//!    RESOLVE_NO_XDEV` (the kernel resolves and checks atomically).
//!    Everywhere else (older kernels, macOS): one `openat` a component with
//!    `O_NOFOLLOW | O_DIRECTORY`, so each step enters a real directory
//!    inside the one already held, or fails.
//! 4. OPEN the last component from its parent's handle with `O_NOFOLLOW |
//!    O_NONBLOCK` (a FIFO or a device cannot hang the runner).
//! 5. CHECK WHAT WAS OPENED, by `fstat` on the handle: a regular file (or a
//!    directory, for [`Root::open_dir`]) on the root's device, with exactly
//!    one name (a hard link is refused: the name says nothing about what
//!    the content is), within the caller's size limit.
//! 6. SECRETS again, on the name the system reports for the handle (a
//!    case-insensitive or normalising volume stores `.ENV` for `.env`), and
//!    that name must be under the root's real path.
//! 7. The caller uses only the handle. Nothing is reopened by path.
//!
//! There is no check-then-open: every step is relative to a handle already
//! held and no step follows a link. Swapping a directory for a link after
//! it was entered changes nothing (the handle is still the directory);
//! swapping it before fails the step.

mod broad;
mod secret;
pub(crate) mod winrules;
#[cfg(unix)]
mod write;
#[cfg(all(test, unix))]
pub(crate) use write::FAIL_SWAP;
#[cfg(unix)]
pub use write::{Kind, Parent};
#[cfg(all(test, unix))]
mod tests;
#[cfg(test)]
mod tests_pure;
#[cfg(all(test, windows))]
mod tests_windows;

pub use broad::{too_broad, Guard};
pub use secret::{fold, secret_reason};

use std::fs::{File, Metadata};
use std::path::{Component, Path, PathBuf};

/// A request path is at most this long (bytes).
pub const MAX_PATH_BYTES: usize = tmuxedo_protocol::fs::MAX_PATH_BYTES;
/// A request path has at most this many components.
pub const MAX_COMPONENTS: usize = tmuxedo_protocol::fs::MAX_COMPONENTS;
/// One component is at most this long (bytes).
pub const MAX_COMPONENT_BYTES: usize = tmuxedo_protocol::fs::MAX_COMPONENT_BYTES;

/// Why the jail did not open something. A refusal never says whether the
/// target exists outside the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The request is not a path the jail accepts (step 1).
    Invalid,
    /// The target is not under the root (another device, a moved folder, an
    /// absolute path under no root).
    Outside,
    /// A component is a link. Links are never followed.
    Symlink,
    /// The deny list: the file may hold secrets (the reason is for people).
    Secret(&'static str),
    /// A regular file with more than one name (a hard link).
    Linked,
    NotFound,
    /// Not a regular file (or, for a folder request, not a folder): a
    /// folder, a FIFO, a socket, a device.
    NotAFile,
    /// Larger than the caller's limit.
    TooLarge {
        size: u64,
        max: u64,
    },
    /// The root itself is missing or is not a folder.
    RootGone,
    /// The system refused the open (permissions and the like): the errno.
    Unreadable(i32),
}

impl Refusal {
    /// The error code of the file browser's contract (design §3.4, §4).
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::Invalid => "invalid_path",
            Refusal::Outside => "outside_root",
            Refusal::Symlink => "symlink_refused",
            Refusal::Secret(_) => "file_refused",
            Refusal::Linked => "linked_file",
            Refusal::NotFound => "not_found",
            Refusal::NotAFile => "not_a_file",
            Refusal::TooLarge { .. } => "file_too_large",
            Refusal::RootGone => "root_gone",
            Refusal::Unreadable(_) => "file_unreadable",
        }
    }
}

/// What a caller allows beyond the jail's own rules.
#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    /// Refuse a file larger than this (bytes). None: any size.
    pub max_size: Option<u64>,
}

/// An open file or folder inside a root. Read, hash and stat on `file`;
/// never reopen `real`.
#[derive(Debug)]
pub struct Opened {
    pub file: File,
    /// The handle's own `fstat`.
    pub meta: Metadata,
    /// The path the system reports for the handle (for display and logs).
    pub real: PathBuf,
    /// `real` relative to the root, `/`-separated: the stored name.
    pub rel: String,
}

/// Which resolution to use. `Auto` is the only one callers want; tests run
/// the walk on its own so both are held to the same suite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Engine {
    Auto,
    Walk,
}

// The engine: handles and system calls (steps 3 to 7).
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(all(test, windows))]
pub(crate) use windows::FAIL_SWAP;
#[cfg(windows)]
pub use windows::*;

/// Step 1: the components of a request path, or `Invalid`. Nothing is
/// normalised away: a path that needs cleaning is refused. The rule itself
/// is the protocol's ([`tmuxedo_protocol::fs::path_components`]), so the
/// codecs and the jail cannot disagree about what a path is.
pub fn validate(rel: &str) -> Result<Vec<&str>, Refusal> {
    tmuxedo_protocol::fs::path_components(rel).ok_or(Refusal::Invalid)
}

/// What a listed entry is, by `fstatat(AT_SYMLINK_NOFOLLOW)`: a link is a
/// link, whatever it points to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
    Link,
    Other,
}

/// One entry of a folder, as the folder's own handle reports it.
#[derive(Debug, Clone)]
pub struct Listed {
    pub name: std::ffi::OsString,
    pub kind: EntryKind,
    pub size: u64,
    pub mtime_ms: u64,
    pub dev: u64,
}

/// For callers that are handed an ABSOLUTE path (`files.share`, a chat's
/// tool events): which root it is under and the path relative to it, by
/// comparing names only. A root matches by the path it was opened by or by
/// its real path. `..` is refused, not resolved; the jail then walks the
/// relative path, so a link anywhere under the root is still refused.
pub fn locate(roots: &[Root], path: &str) -> Result<(usize, String), Refusal> {
    if path.is_empty() || path.len() > MAX_PATH_BYTES || path.chars().any(char::is_control) {
        return Err(Refusal::Invalid);
    }
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(Refusal::Invalid);
    }
    for (i, root) in roots.iter().enumerate() {
        for base in [&root.given, &root.real] {
            let Ok(rest) = p.strip_prefix(base) else {
                continue;
            };
            let mut parts = Vec::new();
            for c in rest.components() {
                match c {
                    Component::Normal(x) => parts.push(x.to_str().ok_or(Refusal::Invalid)?),
                    _ => return Err(Refusal::Invalid),
                }
            }
            if parts.is_empty() {
                return Err(Refusal::NotAFile);
            }
            return Ok((i, parts.join("/")));
        }
    }
    Err(Refusal::Outside)
}

/// Open the regular file at an absolute `path` under one of `roots`
/// ([`locate`], then [`Root::open_file`]). Returns the root's index too.
pub fn open_absolute(roots: &[Root], path: &str, limits: Limits) -> Result<(usize, Opened), Refusal> {
    let (i, rel) = locate(roots, path)?;
    Ok((i, roots[i].open_file(&rel, limits)?))
}
