//! Grants on Windows: run as the owner (never through the service). The
//! folder is opened by its final path; a link anywhere on the way, a folder
//! the owner does not own, or one [`crate::grant::lexical_refusal`]
//! refuses is not granted. Also the profile check of [`crate::acl`].

use super::{check, sid_string, wide, SidBuf};
use crate::acl::Ace;
use crate::grant::{lexical_refusal, Refusal, MODIFY};
use std::io;
use std::path::Path;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, EXPLICIT_ACCESS_W, GRANT_ACCESS, REVOKE_ACCESS,
    SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    AclSizeInformation, GetAce, GetAclInformation, ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION,
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SUB_CONTAINERS_AND_OBJECTS_INHERIT,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileAttributesW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
};

/// A security descriptor the system allocated, freed on drop.
struct Sd(PSECURITY_DESCRIPTOR);

impl Drop for Sd {
    fn drop(&mut self) {
        // SAFETY: allocated by GetNamedSecurityInfoW.
        unsafe { LocalFree(self.0) };
    }
}

fn read_sd(path: &str, what: u32) -> io::Result<(Sd, PSID, *mut ACL)> {
    let w = wide(path);
    let (mut owner, mut dacl, mut sd): (PSID, *mut ACL, PSECURITY_DESCRIPTOR) = (null_mut(), null_mut(), null_mut());
    // SAFETY: out-pointers into `sd`, which is freed on drop.
    check(unsafe {
        GetNamedSecurityInfoW(
            w.as_ptr(),
            SE_FILE_OBJECT,
            what,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut sd,
        )
    })?;
    Ok((Sd(sd), owner, dacl))
}

/// The folder's final path, plainly written (no `\\?\`).
fn final_path(dir: &Path) -> io::Result<String> {
    let c = std::fs::canonicalize(dir)?;
    let s = c.to_string_lossy();
    Ok(s.strip_prefix(r"\\?\")
        .filter(|r| !r.starts_with("UNC\\"))
        .unwrap_or(&s)
        .to_string())
}

fn same(a: &str, b: &str) -> bool {
    a.trim_end_matches('\\').eq_ignore_ascii_case(b.trim_end_matches('\\'))
}

/// Why `dir` may not be granted, or its final path.
pub fn refusal(dir: &Path) -> io::Result<Result<String, Refusal>> {
    let given = std::path::absolute(dir)?;
    let fin = final_path(&given)?;
    let given_s = given.to_string_lossy();
    // A link or junction anywhere on the way makes the final path differ.
    if !same(&fin, given_s.strip_prefix(r"\\?\").unwrap_or(&given_s)) {
        return Ok(Err(Refusal::ReparsePoint));
    }
    let w = wide(&fin);
    // SAFETY: NUL-terminated path.
    let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        return Err(io::Error::last_os_error());
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Ok(Err(Refusal::ReparsePoint));
    }
    if attrs & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Ok(Err(Refusal::NotAFolder));
    }
    let profile = tmuxedo_holder::platform::windows_dirs()?.profile;
    if let Some(r) = lexical_refusal(&fin, &profile) {
        return Ok(Err(r));
    }
    let (_sd, owner, _) = read_sd(&fin, OWNER_SECURITY_INFORMATION)?;
    // SAFETY: points into `_sd`.
    let owner = unsafe { sid_string(owner)? };
    if owner != tmuxedo_holder::platform::current_user_sid()?.as_str() {
        return Ok(Err(Refusal::NotOwned));
    }
    Ok(Ok(fin))
}

fn set_entry(path: &str, account_sid: &str, mode: i32) -> io::Result<()> {
    let sid = SidBuf::parse(account_sid)?;
    let (_sd, _, dacl) = read_sd(path, DACL_SECURITY_INFORMATION)?;
    // SAFETY: plain data.
    let mut trustee: TRUSTEE_W = unsafe { std::mem::zeroed() };
    trustee.TrusteeForm = TRUSTEE_IS_SID;
    trustee.TrusteeType = TRUSTEE_IS_USER;
    trustee.ptstrName = sid.as_psid().cast();
    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: MODIFY,
        grfAccessMode: mode,
        grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        Trustee: trustee,
    };
    let mut new_acl: *mut ACL = null_mut();
    // SAFETY: the entry and the old DACL live for the call.
    check(unsafe { SetEntriesInAclW(1, &ea, dacl, &mut new_acl) })?;
    let w = wide(path);
    // SAFETY: the new DACL is freed below. Inheritable entries reach the
    // folder's contents.
    let r = check(unsafe {
        SetNamedSecurityInfoW(
            w.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            new_acl,
            null_mut(),
        )
    });
    // SAFETY: allocated by SetEntriesInAclW.
    unsafe { LocalFree(new_acl.cast()) };
    r
}

/// Grant `dir` to the account (`account_sid`). Returns the final path.
pub fn grant(dir: &Path, account_sid: &str) -> Result<String, String> {
    let fin = match refusal(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        Ok(f) => f,
        Err(r) => return Err(format!("{}: {r}", dir.display())),
    };
    set_entry(&fin, account_sid, GRANT_ACCESS).map_err(|e| format!("{fin}: {e}"))?;
    Ok(fin)
}

/// Take the account's entry off `dir` (whatever the folder is now).
pub fn revoke(dir: &Path, account_sid: &str) -> Result<(), String> {
    let fin = final_path(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    set_entry(&fin, account_sid, REVOKE_ACCESS).map_err(|e| format!("{fin}: {e}"))
}

/// The entries of `path`'s DACL.
pub fn aces(path: &str) -> io::Result<Vec<Ace>> {
    let (_sd, _, dacl) = read_sd(path, DACL_SECURITY_INFORMATION)?;
    if dacl.is_null() {
        // A null DACL lets everyone in.
        return Ok(vec![Ace {
            allow: true,
            sid: "S-1-1-0".into(),
            mask: 0x1000_0000,
            flags: 0,
        }]);
    }
    // SAFETY: plain data the call fills.
    let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: the DACL is alive while `_sd` is.
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut out = vec![];
    for i in 0..info.AceCount {
        let mut p: *mut core::ffi::c_void = null_mut();
        // SAFETY: an index below the count.
        if unsafe { GetAce(dacl, i, &mut p) } == 0 {
            continue;
        }
        // SAFETY: every ACE starts with a header.
        let h = unsafe { &*(p as *const ACE_HEADER) };
        // Allowed (0) and denied (1) share the layout of ACCESS_ALLOWED_ACE.
        if h.AceType > 1 {
            continue;
        }
        // SAFETY: an allowed or denied ACE; its SID starts at SidStart.
        let (mask, sid) = unsafe {
            let a = &*(p as *const ACCESS_ALLOWED_ACE);
            (a.Mask, sid_string((&a.SidStart as *const u32) as PSID))
        };
        out.push(Ace {
            allow: h.AceType == 0,
            sid: sid?,
            mask,
            flags: h.AceFlags,
        });
    }
    Ok(out)
}
