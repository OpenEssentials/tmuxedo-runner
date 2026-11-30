//! Windows Hello before Allow (windows.md §8.3, §20.4) and the folder picker
//! for granting a folder to the separate user. The decisions are in the core
//! (`consent`); these are the WinRT and COM calls.

use std::ffi::c_void;
use tmuxedo_windows_core::consent::{self, Availability, Verification};
use windows::core::{HSTRING, PCWSTR};
use windows::Security::Credentials::UI::{UserConsentVerificationResult, UserConsentVerifier};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::System::WinRT::IUserConsentVerifierInterop;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};
use windows_future::IAsyncOperation;

fn availability() -> Result<Availability, String> {
    UserConsentVerifier::CheckAvailabilityAsync()
        .and_then(|op| op.join())
        .map(|a| Availability::from_raw(a.0))
        .map_err(|e| e.message().to_string())
}

fn request(hwnd: *mut c_void, message: &str) -> Result<Verification, String> {
    let interop = windows::core::factory::<UserConsentVerifier, IUserConsentVerifierInterop>()
        .map_err(|e| e.message().to_string())?;
    // SAFETY: the app's own window handle (or null); the HSTRING outlives the call.
    let op: IAsyncOperation<UserConsentVerificationResult> =
        unsafe { interop.RequestVerificationForWindowAsync(HWND(hwnd), &HSTRING::from(message)) }
            .map_err(|e| e.message().to_string())?;
    op.join()
        .map(|r| Verification::from_raw(r.0))
        .map_err(|e| e.message().to_string())
}

/// Ask Windows Hello, over the app's window; Ok only when the person verified.
pub fn hello(hwnd: *mut c_void, pc: &str) -> Result<(), String> {
    let message = consent::prompt(pc);
    consent::decide(availability(), || request(hwnd, &message))
}

/// The system folder picker; the chosen folder's path, or None (cancelled).
pub fn pick_folder(hwnd: *mut c_void) -> Option<String> {
    // SAFETY: COM on this thread for the dialog's lifetime; every pointer comes from COM and is freed here.
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let r = (|| -> windows::core::Result<Option<String>> {
            let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dlg.SetOptions(dlg.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
            let title = HSTRING::from("Choose a project folder the terminals may read and write");
            dlg.SetTitle(PCWSTR(title.as_ptr()))?;
            let ok = HSTRING::from("Grant");
            dlg.SetOkButtonLabel(PCWSTR(ok.as_ptr()))?;
            if dlg.Show(Some(HWND(hwnd))).is_err() {
                return Ok(None);
            }
            let p = dlg.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            Ok(s)
        })();
        if init.is_ok() {
            CoUninitialize();
        }
        r.ok().flatten()
    }
}
