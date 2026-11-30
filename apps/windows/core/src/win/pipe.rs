//! The signer pipe (windows.md §11.2, §19.9): a connected duplex pipe pair.
//! The app keeps the server end and serves [`crate::wire`] on it; the runner
//! inherits the client end (opened overlapped, so the runner's 5 s timeouts
//! apply) as `TMUXEDO_SIGNER_HANDLE`, and makes it non-inheritable at once.
//! See `launch::signer_pipe_name` for why it is a named pipe.
//!
//! Separate-user mode ([`AccountSigner`], windows.md §8.1, §20.4): the helper
//! starts the runner as the account, so nothing is inherited; the app serves a
//! named pipe the account may open (not create instances of), the runner
//! connects by name for each request (`TMUXEDO_SIGNER_SOCKET`) and checks the
//! server runs as the owner, and the app answers only the runner the helper
//! started (`helper::signer_client_allowed`).

use crate::confirm::ConfirmBroker;
use crate::key::MachineKey;
use crate::launch::{owner_only_sddl, signer_pipe_name};
use crate::sshkeys::SshKeys;
use crate::win::{current_user_sid, wide};
use crate::wire::{self, Outcome, Services};
use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use windows_sys::Win32::Foundation::{
    LocalFree, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::Storage::FileSystem::{FlushFileBuffers, ReadFile, WriteFile};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};

/// SDDL_REVISION_1.
const SDDL_REVISION_1: u32 = 1;

pub struct SignerPipe {
    /// The app's end (synchronous).
    pub server: OwnedHandle,
    /// The runner's end: inheritable, for the launch's handle list only.
    pub child: OwnedHandle,
}

impl SignerPipe {
    /// The value to put in `TMUXEDO_SIGNER_HANDLE`.
    pub fn child_value(&self) -> usize {
        self.child.as_raw_handle() as usize
    }
}

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.0) };
    }
}

fn descriptor(sddl: &str) -> io::Result<Descriptor> {
    let w = wide(sddl);
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: NUL-terminated SDDL; the descriptor is freed by `Descriptor`.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(w.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut())
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(Descriptor(sd))
}

/// 16 bytes from the system RNG.
pub fn random16() -> io::Result<[u8; 16]> {
    let mut b = [0u8; 16];
    // SAFETY: a 16-byte buffer, the system RNG.
    let st = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            b.as_mut_ptr(),
            16,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if st != 0 {
        return Err(io::Error::other(format!("BCryptGenRandom: 0x{:08X}", st as u32)));
    }
    Ok(b)
}

/// A new connected pair.
pub fn signer_pipe() -> io::Result<SignerPipe> {
    let name = wide(&signer_pipe_name(std::process::id(), &random16()?));
    let sd = descriptor(&owner_only_sddl(&current_user_sid()?).map_err(io::Error::other)?)?;
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    // SAFETY: NUL-terminated name; `sa` outlives the call.
    let server = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            &sa,
        )
    };
    if server == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh handle we own.
    let server = unsafe { OwnedHandle::from_raw_handle(server) };
    sa.bInheritHandle = 1;
    // SAFETY: as above; identification-level QoS so the server could never impersonate the opener.
    let child = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            &sa,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            std::ptr::null_mut(),
        )
    };
    if child == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a fresh handle we own.
    let child = unsafe { OwnedHandle::from_raw_handle(child) };
    // SAFETY: our own server handle; the client already connected, which reads as ERROR_PIPE_CONNECTED.
    if unsafe { ConnectNamedPipe(server.as_raw_handle(), std::ptr::null_mut()) } == 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
            return Err(e);
        }
    }
    Ok(SignerPipe { server, child })
}

/// Serve the signer on a thread until the runner closes its end; `confirm`
/// answers the runner's confirm ops when confirm on this PC is on, `ssh` the
/// ssh-agent's.
pub fn serve(
    server: OwnedHandle,
    key: Arc<dyn MachineKey>,
    own_lookup: String,
    confirm: Option<Arc<ConfirmBroker>>,
    ssh: Option<Arc<SshKeys>>,
    mut on_answer: impl FnMut(Outcome) + Send + 'static,
) -> io::Result<std::thread::JoinHandle<()>> {
    let f = File::from(server);
    let w = f.try_clone()?;
    std::thread::Builder::new()
        .name("tmuxedo-signer".into())
        .spawn(move || {
            let svc = Services {
                confirm: confirm.as_deref(),
                ssh: ssh.as_deref(),
            };
            let _ = wire::serve(BufReader::new(f), w, &*key, &own_lookup, svc, &mut on_answer);
        })
}

/// Reads and writes on a pipe handle someone else owns (the server instance
/// stays open between clients).
struct PipeRef(windows_sys::Win32::Foundation::HANDLE);

impl Read for PipeRef {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut n = 0u32;
        // SAFETY: a synchronous pipe handle that outlives this call; the buffer's length is passed.
        if unsafe {
            ReadFile(
                self.0,
                buf.as_mut_ptr(),
                buf.len().min(u32::MAX as usize) as u32,
                &mut n,
                std::ptr::null_mut(),
            )
        } == 0
        {
            let e = io::Error::last_os_error();
            // ERROR_BROKEN_PIPE: the client closed its end.
            return if e.raw_os_error() == Some(109) { Ok(0) } else { Err(e) };
        }
        Ok(n as usize)
    }
}

impl Write for PipeRef {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut n = 0u32;
        // SAFETY: as in `read`.
        if unsafe {
            WriteFile(
                self.0,
                buf.as_ptr(),
                buf.len().min(u32::MAX as usize) as u32,
                &mut n,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The signer the separate user's runner reaches by name. Dropping it stops it.
pub struct AccountSigner {
    pub name: String,
    stop: Arc<AtomicBool>,
    /// The runner's supervisor pid (`startRunner`'s answer); 0 until known.
    runner_pid: Arc<AtomicU32>,
}

impl AccountSigner {
    /// The runner the helper started now (each `startRunner` returns a new one).
    pub fn set_runner_pid(&self, pid: Option<u32>) {
        self.runner_pid.store(pid.unwrap_or(0), Ordering::SeqCst);
    }
}

impl Drop for AccountSigner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the thread blocked in ConnectNamedPipe: connect once and leave.
        let w = wide(&self.name);
        // SAFETY: NUL-terminated name; identification level; the handle is closed at once.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            // SAFETY: the handle we just opened.
            drop(unsafe { OwnedHandle::from_raw_handle(h) });
        }
    }
}

/// Serve the signer for the account's runner on a named pipe until dropped.
pub fn account_signer(
    account_sid: &str,
    key: Arc<dyn MachineKey>,
    own_lookup: String,
    confirm: Option<Arc<ConfirmBroker>>,
    ssh: Option<Arc<SshKeys>>,
    mut on_answer: impl FnMut(Outcome) + Send + 'static,
) -> io::Result<AccountSigner> {
    let name = signer_pipe_name(std::process::id(), &random16()?);
    let sddl = crate::helper::account_signer_sddl(&current_user_sid()?, account_sid).map_err(io::Error::other)?;
    let sd = descriptor(&sddl)?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let w = wide(&name);
    // SAFETY: NUL-terminated name; `sa` outlives the call. One instance, synchronous.
    let h = unsafe {
        CreateNamedPipeW(
            w.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            4096,
            4096,
            0,
            &sa,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    drop(sd);
    // SAFETY: a fresh handle we own.
    let server = unsafe { OwnedHandle::from_raw_handle(h) };
    let stop = Arc::new(AtomicBool::new(false));
    let runner_pid = Arc::new(AtomicU32::new(0));
    let (st, rp) = (stop.clone(), runner_pid.clone());
    std::thread::Builder::new()
        .name("tmuxedo-account-signer".into())
        .spawn(move || {
            let h = server.as_raw_handle();
            let svc = Services {
                confirm: confirm.as_deref(),
                ssh: ssh.as_deref(),
            };
            while !st.load(Ordering::SeqCst) {
                // SAFETY: our own synchronous server handle.
                if unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) } == 0 {
                    let e = io::Error::last_os_error();
                    if e.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32) {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        continue;
                    }
                }
                if !st.load(Ordering::SeqCst) {
                    let mut pid = 0u32;
                    // SAFETY: our own connected server handle.
                    let known = unsafe { GetNamedPipeClientProcessId(h, &mut pid) } != 0;
                    let runner = Some(rp.load(Ordering::SeqCst)).filter(|p| *p != 0);
                    if known && crate::helper::signer_client_allowed(pid, crate::win::process::parent_pid(pid), runner)
                    {
                        let _ = wire::serve(
                            BufReader::new(PipeRef(h)),
                            PipeRef(h),
                            &*key,
                            &own_lookup,
                            svc,
                            &mut on_answer,
                        );
                    }
                }
                // SAFETY: our own handle; the client's data is flushed first.
                unsafe {
                    FlushFileBuffers(h);
                    DisconnectNamedPipe(h);
                }
            }
        })?;
    Ok(AccountSigner { name, stop, runner_pid })
}
