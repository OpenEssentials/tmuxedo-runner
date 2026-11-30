//! The runner credential in Windows Credential Manager (store.rs): a generic
//! credential, `CRED_PERSIST_LOCAL_MACHINE` (kept on this PC for this user,
//! never roamed with the profile).

use crate::store::{Credential, TokenStore, TARGET};
use crate::win::wide;
use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{
    CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
};

/// The largest blob a generic credential takes (CRED_MAX_CREDENTIAL_BLOB_SIZE).
const MAX_BLOB: usize = 5 * 512;

pub struct CredentialManager {
    target: String,
}

impl Default for CredentialManager {
    fn default() -> Self {
        Self { target: TARGET.into() }
    }
}

impl CredentialManager {
    /// Another target name (a test profile never touches the real credential).
    pub fn with_target(target: &str) -> Self {
        Self { target: target.into() }
    }
}

fn last() -> String {
    std::io::Error::last_os_error().to_string()
}

impl TokenStore for CredentialManager {
    fn load(&self) -> Result<Option<Credential>, String> {
        let t = wide(&self.target);
        let mut p: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: NUL-terminated target; the credential is freed with CredFree below.
        if unsafe { CredReadW(t.as_ptr(), CRED_TYPE_GENERIC, 0, &mut p) } == 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
                return Ok(None);
            }
            return Err(format!("Credential Manager: {e}"));
        }
        // SAFETY: CredReadW succeeded, so `p` is a valid credential with a blob of the stated size.
        let blob = unsafe {
            let c = &*p;
            let b = if c.CredentialBlob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
            };
            CredFree(p.cast());
            b
        };
        Ok(Credential::from_blob(&blob))
    }

    fn save(&self, c: &Credential) -> Result<(), String> {
        let mut blob = c.to_blob();
        if blob.len() > MAX_BLOB {
            return Err("the credential is too large for Credential Manager".into());
        }
        let mut t = wide(&self.target);
        let mut user = wide(&c.machine.machine_id);
        let cred = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: t.as_mut_ptr(),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: user.as_mut_ptr(),
            ..Default::default()
        };
        // SAFETY: every pointer in `cred` outlives the call.
        if unsafe { CredWriteW(&cred, 0) } == 0 {
            return Err(format!("Credential Manager: {}", last()));
        }
        Ok(())
    }

    fn delete(&self) -> Result<(), String> {
        let t = wide(&self.target);
        // SAFETY: NUL-terminated target.
        if unsafe { CredDeleteW(t.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
                return Err(format!("Credential Manager: {e}"));
            }
        }
        Ok(())
    }
}
