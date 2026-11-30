//! The model and Windows version the pairing reports (formatted by
//! `crate::facts`), read from the registry: no WMI, no admin rights.

use crate::win::wide;
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};

fn string(key: &str, value: &str) -> Option<String> {
    let (k, v) = (wide(key), wide(value));
    let mut buf = vec![0u16; 256];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: NUL-terminated names; a buffer of `len` bytes.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return None;
    }
    let n = (len as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..n]);
    Some(s.trim_end_matches('\0').trim().to_string()).filter(|s| !s.is_empty())
}

fn dword(key: &str, value: &str) -> Option<u32> {
    let (k, v) = (wide(key), wide(value));
    let mut d = 0u32;
    let mut len = 4u32;
    // SAFETY: NUL-terminated names; a 4-byte buffer.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut d as *mut u32).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(d)
}

const CURRENT: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
const BIOS: &str = r"HARDWARE\DESCRIPTION\System\BIOS";

/// "Windows 11 Pro 24H2 (26100.2314)".
pub fn os_version() -> Option<String> {
    crate::facts::os_version(
        string(CURRENT, "ProductName").as_deref(),
        string(CURRENT, "DisplayVersion").as_deref(),
        string(CURRENT, "CurrentBuildNumber").and_then(|b| b.parse().ok()),
        dword(CURRENT, "UBR"),
    )
}

/// "LENOVO 21CB".
pub fn model() -> Option<String> {
    crate::facts::model(
        string(BIOS, "SystemManufacturer").as_deref(),
        string(BIOS, "SystemProductName").as_deref(),
    )
}
