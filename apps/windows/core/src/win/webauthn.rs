//! Passkeys through Windows Hello (`webauthn.dll`, Windows 10 1903+): the
//! [`Authenticator`] behind `passkey::approve_with_passkey`. The client data
//! is the app's (built by `passkey::request_from_options` with the server's
//! origin); Windows hashes it and asks for Windows Hello (user verification
//! required). Windows offers this PC's passkeys, a phone, or a security key.

use crate::pairing::ApiError;
use crate::passkey::{AssertRequest, Assertion, Authenticator};
use crate::win::{from_wide_ptr, wide};
use windows_sys::Win32::Networking::WindowsWebServices::{
    WebAuthNAuthenticatorGetAssertion, WebAuthNFreeAssertion, WebAuthNGetApiVersionNumber, WebAuthNGetErrorName,
    WEBAUTHN_ASSERTION, WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS, WEBAUTHN_CLIENT_DATA,
    WEBAUTHN_CLIENT_DATA_CURRENT_VERSION, WEBAUTHN_CREDENTIAL, WEBAUTHN_CREDENTIALS,
    WEBAUTHN_CREDENTIAL_CURRENT_VERSION, WEBAUTHN_CREDENTIAL_TYPE_PUBLIC_KEY, WEBAUTHN_HASH_ALGORITHM_SHA_256,
    WEBAUTHN_USER_VERIFICATION_REQUIREMENT_REQUIRED,
};

/// NTE_USER_CANCELLED: the person closed the Windows Hello sheet.
const NTE_USER_CANCELLED: i32 = 0x8009_0036_u32 as i32;

/// The options version used: 4 (Windows 10 2004) carries every field set here.
const OPTIONS_VERSION: u32 = 4;

pub struct WindowsHello {
    /// The window the Windows Hello sheet belongs to (the app's window).
    pub hwnd: *mut core::ffi::c_void,
}

// SAFETY: a window handle is a plain value; the call that uses it is blocking
// and made from one thread at a time.
unsafe impl Send for WindowsHello {}
unsafe impl Sync for WindowsHello {}

fn err(code: &str, message: String) -> ApiError {
    ApiError {
        status: 0,
        code: code.into(),
        message,
    }
}

/// # Safety
/// `p` must point at `n` readable bytes, or be null with `n` 0.
unsafe fn bytes(p: *const u8, n: u32) -> Vec<u8> {
    if p.is_null() || n == 0 {
        return Vec::new();
    }
    // SAFETY: per the caller.
    unsafe { std::slice::from_raw_parts(p, n as usize).to_vec() }
}

impl Authenticator for WindowsHello {
    fn assert(&self, req: &AssertRequest) -> Result<Assertion, ApiError> {
        // SAFETY: a version query with no arguments.
        if unsafe { WebAuthNGetApiVersionNumber() } < 1 {
            return Err(err("unsupported", "This version of Windows has no passkeys.".into()));
        }
        let rp = wide(&req.rp_id);
        let mut cd = req.client_data_json.clone().into_bytes();
        let client = WEBAUTHN_CLIENT_DATA {
            dwVersion: WEBAUTHN_CLIENT_DATA_CURRENT_VERSION,
            cbClientDataJSON: cd.len() as u32,
            pbClientDataJSON: cd.as_mut_ptr(),
            pwszHashAlgId: WEBAUTHN_HASH_ALGORITHM_SHA_256,
        };
        let mut ids = req.allow.clone();
        let mut creds: Vec<WEBAUTHN_CREDENTIAL> = ids
            .iter_mut()
            .map(|id| WEBAUTHN_CREDENTIAL {
                dwVersion: WEBAUTHN_CREDENTIAL_CURRENT_VERSION,
                cbId: id.len() as u32,
                pbId: id.as_mut_ptr(),
                pwszCredentialType: WEBAUTHN_CREDENTIAL_TYPE_PUBLIC_KEY,
            })
            .collect();
        // SAFETY: plain data; the fields of the version used are set below.
        let mut opts: WEBAUTHN_AUTHENTICATOR_GET_ASSERTION_OPTIONS = unsafe { std::mem::zeroed() };
        opts.dwVersion = OPTIONS_VERSION;
        opts.dwTimeoutMilliseconds = req.timeout_ms;
        opts.CredentialList = WEBAUTHN_CREDENTIALS {
            cCredentials: creds.len() as u32,
            pCredentials: if creds.is_empty() {
                std::ptr::null_mut()
            } else {
                creds.as_mut_ptr()
            },
        };
        opts.dwUserVerificationRequirement = WEBAUTHN_USER_VERIFICATION_REQUIREMENT_REQUIRED;
        let mut out: *mut WEBAUTHN_ASSERTION = std::ptr::null_mut();
        // SAFETY: every buffer above outlives the (blocking) call.
        let hr = unsafe { WebAuthNAuthenticatorGetAssertion(self.hwnd, rp.as_ptr(), &client, &opts, &mut out) };
        if hr == NTE_USER_CANCELLED {
            return Err(err("cancelled", "Cancelled.".into()));
        }
        if hr != 0 || out.is_null() {
            // SAFETY: returns a static string for any HRESULT.
            let name = unsafe { from_wide_ptr(WebAuthNGetErrorName(hr)) };
            return Err(err(
                "passkey_failed",
                format!("Windows Hello did not sign in ({name})."),
            ));
        }
        // SAFETY: `out` is the assertion Windows allocated; copied, then freed once.
        let a = unsafe {
            let a = &*out;
            let r = Assertion {
                credential_id: bytes(a.Credential.pbId, a.Credential.cbId),
                authenticator_data: bytes(a.pbAuthenticatorData, a.cbAuthenticatorData),
                signature: bytes(a.pbSignature, a.cbSignature),
                user_handle: Some(bytes(a.pbUserId, a.cbUserId)).filter(|u| !u.is_empty()),
            };
            WebAuthNFreeAssertion(out);
            r
        };
        drop(creds);
        if a.credential_id.is_empty() || a.signature.is_empty() {
            return Err(err(
                "passkey_failed",
                "Windows Hello answered without a signature.".into(),
            ));
        }
        Ok(a)
    }
}
