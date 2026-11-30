//! Authenticode through `WinVerifyTrust` (windows.md §11.2, §13): the
//! signature of a file, and who signed it (the leaf's subject CN and O). The
//! decision is `integrity::may_launch`.

use crate::integrity::{classify, Signature, SignatureCheck, SignerIdentity, Verdict};
use crate::win::wide;
use std::path::Path;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Security::Cryptography::{
    szOID_ORGANIZATION_NAME, CertGetNameStringW, CERT_CONTEXT, CERT_NAME_ATTR_TYPE, CERT_NAME_SIMPLE_DISPLAY_TYPE,
};
use windows_sys::Win32::Security::WinTrust::{
    WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData, WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2,
    WINTRUST_DATA, WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT, WTD_REVOKE_WHOLECHAIN,
    WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};

#[derive(Debug, Default, Clone, Copy)]
pub struct WinTrust;

/// One name of a certificate.
///
/// # Safety
/// `cert` must be a valid certificate context.
unsafe fn cert_name(cert: *const CERT_CONTEXT, kind: u32, para: *const core::ffi::c_void) -> Option<String> {
    let mut buf = vec![0u16; 256];
    // SAFETY: the caller's certificate; a buffer of the length given.
    let n = unsafe { CertGetNameStringW(cert, kind, 0, para, buf.as_mut_ptr(), buf.len() as u32) };
    // n counts the terminating NUL; 1 means an empty name.
    (n > 1).then(|| String::from_utf16_lossy(&buf[..(n - 1) as usize]))
}

impl SignatureCheck for WinTrust {
    fn check(&self, file: &Path) -> Signature {
        let path = wide(&file.to_string_lossy());
        let mut fi = WINTRUST_FILE_INFO {
            cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: path.as_ptr(),
            hFile: std::ptr::null_mut(),
            pgKnownSubject: std::ptr::null_mut(),
        };
        // SAFETY: WINTRUST_DATA is plain data; every field the call reads is set below.
        let mut data: WINTRUST_DATA = unsafe { std::mem::zeroed() };
        data.cbStruct = std::mem::size_of::<WINTRUST_DATA>() as u32;
        data.dwUIChoice = WTD_UI_NONE;
        data.fdwRevocationChecks = WTD_REVOKE_WHOLECHAIN;
        data.dwUnionChoice = WTD_CHOICE_FILE;
        data.Anonymous.pFile = &mut fi;
        data.dwStateAction = WTD_STATEACTION_VERIFY;
        data.dwProvFlags = WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT;
        let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        // SAFETY: `data` and `fi` outlive both calls; INVALID_HANDLE_VALUE = no interactive UI.
        let hr = unsafe {
            WinVerifyTrust(
                INVALID_HANDLE_VALUE as _,
                &mut action,
                (&mut data as *mut WINTRUST_DATA).cast(),
            )
        };
        let out = match classify(hr) {
            Verdict::Unsigned => Signature::Unsigned,
            Verdict::Invalid(why) => Signature::Invalid(why),
            Verdict::Trusted | Verdict::TrustedUnchecked => {
                // SAFETY: the state data WinVerifyTrust just filled; pointers checked before use.
                match unsafe { signer(data.hWVTStateData) } {
                    Some(id) => Signature::Valid(id),
                    None => Signature::Invalid("its signer cannot be read".into()),
                }
            }
        };
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        // SAFETY: releases the state data of the verify above.
        unsafe {
            WinVerifyTrust(
                INVALID_HANDLE_VALUE as _,
                &mut action,
                (&mut data as *mut WINTRUST_DATA).cast(),
            )
        };
        out
    }
}

/// # Safety
/// `state` must be the `hWVTStateData` of a completed verify.
unsafe fn signer(state: windows_sys::Win32::Foundation::HANDLE) -> Option<SignerIdentity> {
    // SAFETY: per the caller; each pointer is checked for null before it is followed.
    unsafe {
        let prov = WTHelperProvDataFromStateData(state);
        if prov.is_null() {
            return None;
        }
        let sgnr = WTHelperGetProvSignerFromChain(prov, 0, 0, 0);
        if sgnr.is_null() || (*sgnr).csCertChain == 0 || (*sgnr).pasCertChain.is_null() {
            return None;
        }
        let leaf = (*(*sgnr).pasCertChain).pCert;
        if leaf.is_null() {
            return None;
        }
        let subject = cert_name(leaf, CERT_NAME_SIMPLE_DISPLAY_TYPE, std::ptr::null())?;
        let organization = cert_name(leaf, CERT_NAME_ATTR_TYPE, szOID_ORGANIZATION_NAME.cast());
        Some(SignerIdentity { subject, organization })
    }
}
