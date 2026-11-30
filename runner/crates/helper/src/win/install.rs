//! Installing the service (the installer runs this elevated): the owner's
//! SID recorded where only administrators can change it, the service as
//! LocalSystem, started on demand, which the owner may start and stop.

use super::{check, wide};
use crate::account::{CONFIG_KEY, OWNER_VALUE};
use crate::proto::{service_command, service_sddl, SERVICE};
use std::io;
use std::ptr::{null, null_mut};
use tmuxedo_holder::platform::pipe::Sid;
use tmuxedo_holder::platform::SecurityDescriptor;
use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
use windows_sys::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_LOCAL_MACHINE, REG_SZ, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, SetServiceObjectSecurity,
    SC_HANDLE, SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS, SERVICE_DEMAND_START, SERVICE_ERROR_NORMAL,
    SERVICE_WIN32_OWN_PROCESS,
};

/// `ERROR_SERVICE_EXISTS`, `ERROR_SERVICE_DOES_NOT_EXIST`.
const SERVICE_EXISTS: i32 = 1073;
const NO_SERVICE: i32 = 1060;

struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        // SAFETY: opened by the SCM calls below.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn sc(h: SC_HANDLE) -> io::Result<Sc> {
    if h.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(Sc(h))
    }
}

/// A string value under HKLM (`REG_SZ`, or `REG_EXPAND_SZ` expanded).
pub fn reg_string(subkey: &str, value: &str) -> io::Result<Option<String>> {
    let (k, v) = (wide(subkey), wide(value));
    let mut buf = vec![0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: a buffer of `len` bytes.
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if r == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(r)?;
    // SAFETY: NUL-terminated by the call.
    Ok(Some(unsafe { super::from_wide(buf.as_ptr()) }))
}

/// The owner recorded at install.
pub fn owner() -> io::Result<Sid> {
    let s = reg_string(CONFIG_KEY, OWNER_VALUE)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no owner recorded; reinstall tmuxedo"))?;
    Sid::parse(&s).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn install(owner: &str) -> Result<(), String> {
    let owner = Sid::parse(owner).map_err(|e| e.to_string())?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let (k, v, data) = (wide(CONFIG_KEY), wide(OWNER_VALUE), wide(owner.as_str()));
    // SAFETY: a NUL-terminated string value of its byte length.
    check(unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            k.as_ptr(),
            v.as_ptr(),
            REG_SZ,
            data.as_ptr().cast(),
            (data.len() * 2) as u32,
        )
    })
    .map_err(|e| format!("recording the owner: {e}"))?;
    // SAFETY: plain call.
    let scm = sc(unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_ALL_ACCESS) })
        .map_err(|e| format!("service manager: {e}"))?;
    let (name, display) = (wide(SERVICE), wide("tmuxedo helper"));
    let cmd = wide(&service_command(&exe.to_string_lossy()));
    // SAFETY: NUL-terminated strings; null account = LocalSystem.
    let svc = match sc(unsafe {
        CreateServiceW(
            scm.0,
            name.as_ptr(),
            display.as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_DEMAND_START,
            SERVICE_ERROR_NORMAL,
            cmd.as_ptr(),
            null(),
            null_mut(),
            null(),
            null(),
            null(),
        )
    }) {
        Ok(s) => s,
        Err(e) if e.raw_os_error() == Some(SERVICE_EXISTS) => {
            // SAFETY: as above.
            sc(unsafe { OpenServiceW(scm.0, name.as_ptr(), SERVICE_ALL_ACCESS) }).map_err(|e| e.to_string())?
        }
        Err(e) => return Err(format!("creating the service: {e}")),
    };
    let sd = SecurityDescriptor::from_sddl(&service_sddl(owner.as_str())).map_err(|e| e.to_string())?;
    let sa = sd.attributes();
    // SAFETY: a descriptor alive for the call.
    if unsafe { SetServiceObjectSecurity(svc.0, DACL_SECURITY_INFORMATION, sa.lpSecurityDescriptor) } == 0 {
        return Err(format!("service permissions: {}", io::Error::last_os_error()));
    }
    Ok(())
}

pub fn remove() -> Result<(), String> {
    // SAFETY: plain calls.
    let scm = sc(unsafe { OpenSCManagerW(null(), null(), SC_MANAGER_ALL_ACCESS) }).map_err(|e| e.to_string())?;
    let name = wide(SERVICE);
    match sc(unsafe { OpenServiceW(scm.0, name.as_ptr(), SERVICE_ALL_ACCESS) }) {
        Ok(svc) => {
            // SAFETY: an open service handle.
            if unsafe { DeleteService(svc.0) } == 0 {
                return Err(io::Error::last_os_error().to_string());
            }
        }
        Err(e) if e.raw_os_error() == Some(NO_SERVICE) => {}
        Err(e) => return Err(e.to_string()),
    }
    let (k, v) = (wide(CONFIG_KEY), wide(OWNER_VALUE));
    // SAFETY: NUL-terminated names.
    match unsafe { RegDeleteKeyValueW(HKEY_LOCAL_MACHINE, k.as_ptr(), v.as_ptr()) } {
        ERROR_FILE_NOT_FOUND => Ok(()),
        r => check(r).map_err(|e| e.to_string()),
    }
}
