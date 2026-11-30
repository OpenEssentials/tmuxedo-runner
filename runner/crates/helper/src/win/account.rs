//! The account: create or repair it, keep its password as an LSA secret,
//! give and deny its rights, hide it from the sign-in screen, remove it.

use super::{check, from_wide, sid_string, wide, SidBuf};
use crate::account::*;
use std::io;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, NTSTATUS};
use windows_sys::Win32::NetworkManagement::NetManagement::{
    NERR_UserExists, NetLocalGroupDelMembers, NetUserAdd, NetUserDel, NetUserSetInfo, LOCALGROUP_MEMBERS_INFO_3,
    UF_DONT_EXPIRE_PASSWD, UF_NORMAL_ACCOUNT, UF_PASSWD_CANT_CHANGE, UF_SCRIPT, USER_INFO_1, USER_INFO_1003,
    USER_INFO_1008, USER_PRIV_USER,
};
use windows_sys::Win32::Security::Authentication::Identity::{
    LsaAddAccountRights, LsaClose, LsaFreeMemory, LsaNtStatusToWinError, LsaOpenPolicy, LsaRemoveAccountRights,
    LsaRetrievePrivateData, LsaStorePrivateData, LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_UNICODE_STRING,
};
use windows_sys::Win32::Security::{LookupAccountNameW, LookupAccountSidW, SID_NAME_USE};
use windows_sys::Win32::System::Registry::{RegDeleteKeyValueW, RegSetKeyValueW, HKEY_LOCAL_MACHINE, REG_DWORD};

/// `ERROR_MEMBER_NOT_IN_ALIAS`: not in the group, nothing to take out.
const NOT_A_MEMBER: u32 = 1377;
/// `POLICY_ALL_ACCESS` (`STANDARD_RIGHTS_REQUIRED` and every policy right).
const POLICY_ALL_ACCESS: u32 = 0x000F_0FFF;
/// `STATUS_OBJECT_NAME_NOT_FOUND`: no such secret.
const NO_SUCH_SECRET: NTSTATUS = 0xC000_0034_u32 as i32;

fn nt(status: NTSTATUS) -> io::Result<()> {
    if status >= 0 {
        return Ok(());
    }
    // SAFETY: plain conversion.
    Err(io::Error::from_raw_os_error(
        unsafe { LsaNtStatusToWinError(status) } as i32
    ))
}

/// An LSA string over a wide buffer (no NUL counted), alive as long as `w`.
fn lsa_string(w: &[u16]) -> LSA_UNICODE_STRING {
    let n = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    LSA_UNICODE_STRING {
        Length: (n * 2) as u16,
        MaximumLength: (w.len() * 2) as u16,
        Buffer: w.as_ptr() as *mut u16,
    }
}

/// The local security policy, opened for everything the helper does.
struct Policy(LSA_HANDLE);

impl Policy {
    fn open() -> io::Result<Policy> {
        // SAFETY: plain data; Length is the only field the call reads.
        let mut attrs: LSA_OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
        attrs.Length = std::mem::size_of::<LSA_OBJECT_ATTRIBUTES>() as u32;
        let mut h: LSA_HANDLE = 0;
        // SAFETY: the local machine; `h` is closed on drop.
        nt(unsafe { LsaOpenPolicy(null(), &attrs, POLICY_ALL_ACCESS, &mut h) })?;
        Ok(Policy(h))
    }
}

impl Drop for Policy {
    fn drop(&mut self) {
        // SAFETY: opened above.
        unsafe { LsaClose(self.0) };
    }
}

fn store_secret(value: Option<&str>) -> io::Result<()> {
    let p = Policy::open()?;
    let key = wide(SECRET);
    let k = lsa_string(&key);
    match value {
        Some(v) => {
            let mut w = wide(v);
            let d = lsa_string(&w);
            // SAFETY: both strings live for the call.
            let r = nt(unsafe { LsaStorePrivateData(p.0, &k, &d) });
            w.iter_mut().for_each(|c| *c = 0);
            r
        }
        // SAFETY: a null value deletes the secret.
        None => match unsafe { LsaStorePrivateData(p.0, &k, null()) } {
            NO_SUCH_SECRET => Ok(()),
            s => nt(s),
        },
    }
}

/// The account's password, if the helper made it.
pub fn password() -> io::Result<Option<zeroize::Zeroizing<String>>> {
    let p = Policy::open()?;
    let key = wide(SECRET);
    let k = lsa_string(&key);
    let mut out: *mut LSA_UNICODE_STRING = null_mut();
    // SAFETY: `out` is freed with LsaFreeMemory below.
    match unsafe { LsaRetrievePrivateData(p.0, &k, &mut out) } {
        NO_SUCH_SECRET => return Ok(None),
        s => nt(s)?,
    }
    // SAFETY: on success `out` is an LSA string the call allocated.
    let pw = unsafe {
        let s = &*out;
        let units = std::slice::from_raw_parts_mut(s.Buffer, s.Length as usize / 2);
        let text = String::from_utf16_lossy(units);
        units.iter_mut().for_each(|c| *c = 0);
        LsaFreeMemory(out.cast());
        text
    };
    Ok(Some(zeroize::Zeroizing::new(pw)))
}

/// The account's SID, if it exists.
pub fn sid() -> io::Result<Option<String>> {
    lookup_name(ACCOUNT)
}

fn lookup_name(name: &str) -> io::Result<Option<String>> {
    let w = wide(&format!(".\\{name}"));
    let mut sid = vec![0u64; 16];
    let mut sid_len = (sid.len() * 8) as u32;
    let mut dom = vec![0u16; 256];
    let mut dom_len = dom.len() as u32;
    let mut use_: SID_NAME_USE = 0;
    // SAFETY: buffers of the sizes given.
    let ok = unsafe {
        LookupAccountNameW(
            null(),
            w.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut sid_len,
            dom.as_mut_ptr(),
            &mut dom_len,
            &mut use_,
        )
    };
    if ok == 0 {
        let e = io::Error::last_os_error();
        // ERROR_NONE_MAPPED
        if e.raw_os_error() == Some(1332) {
            return Ok(None);
        }
        return Err(e);
    }
    // SAFETY: the call wrote a SID at the start of `sid`.
    unsafe { sid_string(sid.as_mut_ptr().cast()) }.map(Some)
}

/// The local name of a well-known group (Administrators is not called
/// that on every language).
fn group_name(sid: &str) -> io::Result<String> {
    let s = SidBuf::parse(sid)?;
    let mut name = vec![0u16; 256];
    let mut name_len = name.len() as u32;
    let mut dom = vec![0u16; 256];
    let mut dom_len = dom.len() as u32;
    let mut use_: SID_NAME_USE = 0;
    // SAFETY: buffers of the sizes given.
    if unsafe {
        LookupAccountSidW(
            null(),
            s.as_psid(),
            name.as_mut_ptr(),
            &mut name_len,
            dom.as_mut_ptr(),
            &mut dom_len,
            &mut use_,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: NUL-terminated by the call.
    Ok(unsafe { from_wide(name.as_ptr()) })
}

fn set_password(pw: &str) -> io::Result<()> {
    let name = wide(ACCOUNT);
    let mut w = wide(pw);
    let info = USER_INFO_1003 {
        usri1003_password: w.as_mut_ptr(),
    };
    // SAFETY: the struct and its string live for the call.
    let r = unsafe {
        NetUserSetInfo(
            null(),
            name.as_ptr(),
            1003,
            (&info as *const USER_INFO_1003).cast(),
            null_mut(),
        )
    };
    w.iter_mut().for_each(|c| *c = 0);
    check(r)
}

const FLAGS: u32 = UF_SCRIPT | UF_NORMAL_ACCOUNT | UF_DONT_EXPIRE_PASSWD | UF_PASSWD_CANT_CHANGE;

fn rights(p: &Policy, sid: &SidBuf, names: &[&str], add: bool) -> io::Result<()> {
    let bufs: Vec<Vec<u16>> = names.iter().map(|n| wide(n)).collect();
    let list: Vec<LSA_UNICODE_STRING> = bufs.iter().map(|b| lsa_string(b)).collect();
    // SAFETY: the strings live for the call.
    nt(unsafe {
        if add {
            LsaAddAccountRights(p.0, sid.as_psid(), list.as_ptr(), list.len() as u32)
        } else {
            LsaRemoveAccountRights(p.0, sid.as_psid(), false, list.as_ptr(), list.len() as u32)
        }
    })
}

/// Create the account, or bring an existing one back to what it must be.
/// Returns its SID.
pub fn setup() -> io::Result<String> {
    let name = wide(ACCOUNT);
    let comment = wide(COMMENT);
    match (sid()?, password()?) {
        (Some(_), Some(_)) => {}
        (Some(_), None) => {
            // An account the helper did not make (or lost the secret of):
            // a new password, kept this time.
            let pw = new_password()?;
            set_password(&pw)?;
            store_secret(Some(&pw))?;
        }
        (None, _) => {
            let pw = new_password()?;
            let mut pw_w = wide(&pw);
            let info = USER_INFO_1 {
                usri1_name: name.as_ptr() as *mut u16,
                usri1_password: pw_w.as_mut_ptr(),
                usri1_password_age: 0,
                usri1_priv: USER_PRIV_USER,
                usri1_home_dir: null_mut(),
                usri1_comment: comment.as_ptr() as *mut u16,
                usri1_flags: FLAGS,
                usri1_script_path: null_mut(),
            };
            // SAFETY: the struct and its strings live for the call.
            let r = unsafe { NetUserAdd(null(), 1, (&info as *const USER_INFO_1).cast(), null_mut()) };
            pw_w.iter_mut().for_each(|c| *c = 0);
            if r != NERR_UserExists {
                check(r)?;
            }
            store_secret(Some(&pw))?;
        }
    }
    let flags = USER_INFO_1008 { usri1008_flags: FLAGS };
    // SAFETY: the struct lives for the call.
    check(unsafe {
        NetUserSetInfo(
            null(),
            name.as_ptr(),
            1008,
            (&flags as *const USER_INFO_1008).cast(),
            null_mut(),
        )
    })?;
    // Not an administrator, whatever someone did to it.
    let admins = wide(&group_name(ADMINISTRATORS)?);
    let member = LOCALGROUP_MEMBERS_INFO_3 {
        lgrmi3_domainandname: name.as_ptr() as *mut u16,
    };
    // SAFETY: the struct lives for the call.
    let r = unsafe {
        NetLocalGroupDelMembers(
            null(),
            admins.as_ptr(),
            3,
            (&member as *const LOCALGROUP_MEMBERS_INFO_3).cast(),
            1,
        )
    };
    if r != NOT_A_MEMBER {
        check(r)?;
    }
    let sid_s = sid()?.ok_or_else(|| io::Error::other("the account vanished during setup"))?;
    let sid_b = SidBuf::parse(&sid_s)?;
    let p = Policy::open()?;
    rights(&p, &sid_b, GRANTED_RIGHTS, true)?;
    rights(&p, &sid_b, DENIED_RIGHTS, true)?;
    hide(true)?;
    Ok(sid_s)
}

fn hide(on: bool) -> io::Result<()> {
    let key = wide(HIDE_KEY);
    let value = wide(ACCOUNT);
    if on {
        let zero = 0u32;
        // SAFETY: a DWORD value; the key is created if missing.
        check(unsafe {
            RegSetKeyValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                REG_DWORD,
                (&zero as *const u32).cast(),
                4,
            )
        })
    } else {
        // SAFETY: NUL-terminated names.
        match unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr()) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            r => check(r),
        }
    }
}

/// Remove the account and everything the helper gave it. The caller ends
/// its processes first.
pub fn remove() -> io::Result<()> {
    if let Some(s) = sid()? {
        let sid_b = SidBuf::parse(&s)?;
        let p = Policy::open()?;
        // SAFETY: all rights of an account that is about to go.
        let _ = nt(unsafe { LsaRemoveAccountRights(p.0, sid_b.as_psid(), true, null(), 0) });
        let sw = wide(&s);
        // SAFETY: NUL-terminated SID string. A profile in use or never made
        // is not an error here.
        unsafe { windows_sys::Win32::UI::Shell::DeleteProfileW(sw.as_ptr(), null(), null()) };
        let name = wide(ACCOUNT);
        // SAFETY: NUL-terminated name.
        check(unsafe { NetUserDel(null(), name.as_ptr()) })?;
    }
    store_secret(None)?;
    hide(false)
}

#[cfg(test)]
mod tests {
    #[test]
    fn lsa_strings_do_not_count_the_nul() {
        let w = super::wide("abc");
        let s = super::lsa_string(&w);
        assert_eq!((s.Length, s.MaximumLength), (6, 8));
    }
}
