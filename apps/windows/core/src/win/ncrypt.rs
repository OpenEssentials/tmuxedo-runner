//! The machine key through CNG's key storage (windows.md §11.2):
//!
//! - [`NcryptProvider::tpm`]: the Microsoft Platform Crypto Provider (the TPM);
//! - [`NcryptProvider::software`]: the Microsoft Software Key Storage Provider.
//!
//! Keys are per user (no `NCRYPT_MACHINE_KEY_FLAG`), ECDSA P-256, export
//! policy 0 (not exportable, not even once), usage "signing" only, no UI
//! policy, and every call is `NCRYPT_SILENT_FLAG`: the runner reconnects
//! unattended, so a key that wanted a prompt would be a broken key.

use crate::key::{parse_ecc_public_blob, raw_signature_to_der, KeyError, KeyProvider, KeyStorage, MachineKey};
use crate::win::wide;
use sha2::{Digest, Sha256};
use windows_sys::core::{HRESULT, PCWSTR};
use windows_sys::Win32::Foundation::{
    NTE_BAD_KEYSET, NTE_DEVICE_NOT_READY, NTE_NOT_FOUND, NTE_NOT_SUPPORTED, TPM_E_PCP_DEVICE_NOT_READY,
};
use windows_sys::Win32::Security::Cryptography::{
    NCryptCreatePersistedKey, NCryptDeleteKey, NCryptExportKey, NCryptFinalizeKey, NCryptFreeObject, NCryptOpenKey,
    NCryptOpenStorageProvider, NCryptSetProperty, NCryptSignHash, BCRYPT_ECCPUBLIC_BLOB, BCRYPT_ECDSA_P256_ALGORITHM,
    MS_KEY_STORAGE_PROVIDER, MS_PLATFORM_CRYPTO_PROVIDER, NCRYPT_ALLOW_SIGNING_FLAG, NCRYPT_EXPORT_POLICY_PROPERTY,
    NCRYPT_KEY_HANDLE, NCRYPT_KEY_USAGE_PROPERTY, NCRYPT_OVERWRITE_KEY_FLAG, NCRYPT_PROV_HANDLE, NCRYPT_SILENT_FLAG,
};

fn hr(code: HRESULT) -> String {
    format!("0x{:08X}", code as u32)
}

/// An error code read as "this provider is not usable here".
fn unavailable(code: HRESULT) -> bool {
    matches!(code, NTE_NOT_SUPPORTED | NTE_DEVICE_NOT_READY | TPM_E_PCP_DEVICE_NOT_READY)
        // The provider itself is not registered (no TPM driver): NTE_PROV_DLL_NOT_FOUND, NTE_BAD_PROVIDER.
        || code as u32 == 0x8009_001E
        || code as u32 == 0x8009_0013
        // TBS_E_SERVICE_NOT_RUNNING, TBS_E_TPM_NOT_FOUND.
        || code as u32 == 0x8028_4008
        || code as u32 == 0x8028_400F
}

fn err(what: &str, code: HRESULT) -> KeyError {
    if unavailable(code) {
        KeyError::Unavailable(format!("{what}: {}", hr(code)))
    } else {
        KeyError::Failed(format!("{what}: {}", hr(code)))
    }
}

/// An NCrypt handle freed on drop.
struct Handle(usize);

impl Drop for Handle {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: a handle NCrypt gave us, freed once.
            unsafe { NCryptFreeObject(self.0) };
        }
    }
}

pub struct NcryptProvider {
    name: PCWSTR,
    storage: KeyStorage,
}

// SAFETY: `name` points at a static wide string.
unsafe impl Send for NcryptProvider {}
unsafe impl Sync for NcryptProvider {}

impl NcryptProvider {
    pub fn tpm() -> Self {
        Self {
            name: MS_PLATFORM_CRYPTO_PROVIDER,
            storage: KeyStorage::Hardware,
        }
    }

    pub fn software() -> Self {
        Self {
            name: MS_KEY_STORAGE_PROVIDER,
            storage: KeyStorage::Software,
        }
    }

    fn open_provider(&self) -> Result<Handle, KeyError> {
        let mut h: NCRYPT_PROV_HANDLE = 0;
        // SAFETY: out-pointer to a local; the provider name is static.
        let r = unsafe { NCryptOpenStorageProvider(&mut h, self.name, 0) };
        if r != 0 {
            // Opening the provider failing at all means "not here" (no TPM, no driver).
            return Err(KeyError::Unavailable(format!("key storage provider: {}", hr(r))));
        }
        Ok(Handle(h))
    }

    fn key(&self, prov: Handle, key: Handle) -> Result<Box<dyn MachineKey>, KeyError> {
        let xy = export_public(&key)?;
        Ok(Box::new(NcryptKey {
            _prov: prov,
            key,
            xy,
            storage: self.storage,
        }))
    }
}

fn set_u32(h: &Handle, prop: PCWSTR, v: u32) -> Result<(), KeyError> {
    let b = v.to_le_bytes();
    // SAFETY: a 4-byte DWORD property on our own key handle.
    let r = unsafe { NCryptSetProperty(h.0, prop, b.as_ptr(), 4, NCRYPT_SILENT_FLAG) };
    if r != 0 {
        return Err(err("set key property", r));
    }
    Ok(())
}

fn export_public(key: &Handle) -> Result<([u8; 32], [u8; 32]), KeyError> {
    let mut buf = [0u8; 128];
    let mut len = 0u32;
    // SAFETY: the buffer is larger than a P-256 public blob (72 bytes).
    let r = unsafe {
        NCryptExportKey(
            key.0,
            0,
            BCRYPT_ECCPUBLIC_BLOB,
            std::ptr::null(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut len,
            NCRYPT_SILENT_FLAG,
        )
    };
    if r != 0 {
        return Err(err("export the public key", r));
    }
    parse_ecc_public_blob(&buf[..len as usize])
}

impl KeyProvider for NcryptProvider {
    fn storage(&self) -> KeyStorage {
        self.storage
    }

    fn open(&self, name: &str) -> Result<Box<dyn MachineKey>, KeyError> {
        let prov = self.open_provider()?;
        let mut k: NCRYPT_KEY_HANDLE = 0;
        let n = wide(name);
        // SAFETY: NUL-terminated name, out-pointer to a local.
        let r = unsafe { NCryptOpenKey(prov.0, &mut k, n.as_ptr(), 0, NCRYPT_SILENT_FLAG) };
        if r == NTE_BAD_KEYSET || r == NTE_NOT_FOUND {
            return Err(KeyError::NotFound);
        }
        if r != 0 {
            return Err(err("open the key", r));
        }
        self.key(prov, Handle(k))
    }

    fn create(&self, name: &str) -> Result<Box<dyn MachineKey>, KeyError> {
        let prov = self.open_provider()?;
        let mut k: NCRYPT_KEY_HANDLE = 0;
        let n = wide(name);
        // SAFETY: NUL-terminated algorithm and name, out-pointer to a local.
        let r = unsafe {
            NCryptCreatePersistedKey(
                prov.0,
                &mut k,
                BCRYPT_ECDSA_P256_ALGORITHM,
                n.as_ptr(),
                0,
                NCRYPT_OVERWRITE_KEY_FLAG,
            )
        };
        if r != 0 {
            return Err(err("create the key", r));
        }
        let key = Handle(k);
        // Not exportable (0 = no NCRYPT_ALLOW_EXPORT_FLAG, no plaintext export), signing only.
        set_u32(&key, NCRYPT_EXPORT_POLICY_PROPERTY, 0)?;
        set_u32(&key, NCRYPT_KEY_USAGE_PROPERTY, NCRYPT_ALLOW_SIGNING_FLAG)?;
        // SAFETY: our own new key handle.
        let r = unsafe { NCryptFinalizeKey(key.0, NCRYPT_SILENT_FLAG) };
        if r != 0 {
            return Err(err("finalise the key", r));
        }
        self.key(prov, key)
    }

    fn delete(&self, name: &str) -> Result<(), KeyError> {
        let prov = match self.open_provider() {
            Ok(p) => p,
            Err(KeyError::Unavailable(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        let mut k: NCRYPT_KEY_HANDLE = 0;
        let n = wide(name);
        // SAFETY: as in `open`.
        let r = unsafe { NCryptOpenKey(prov.0, &mut k, n.as_ptr(), 0, NCRYPT_SILENT_FLAG) };
        if r == NTE_BAD_KEYSET || r == NTE_NOT_FOUND {
            return Ok(());
        }
        if r != 0 {
            return Err(err("open the key", r));
        }
        // SAFETY: NCryptDeleteKey frees the handle itself, on success and on failure.
        let r = unsafe { NCryptDeleteKey(k, NCRYPT_SILENT_FLAG) };
        if r != 0 {
            return Err(err("delete the key", r));
        }
        Ok(())
    }
}

struct NcryptKey {
    _prov: Handle,
    key: Handle,
    xy: ([u8; 32], [u8; 32]),
    storage: KeyStorage,
}

// SAFETY: NCrypt key handles may be used from any thread; signing is serialised by the caller's lock.
unsafe impl Send for NcryptKey {}
unsafe impl Sync for NcryptKey {}

impl MachineKey for NcryptKey {
    fn public_xy(&self) -> ([u8; 32], [u8; 32]) {
        self.xy
    }

    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, KeyError> {
        let hash = Sha256::digest(message);
        let mut sig = [0u8; 64];
        let mut len = 0u32;
        // SAFETY: a 32-byte hash, a 64-byte output (P-256 r‖s); no padding info for ECDSA.
        let r = unsafe {
            NCryptSignHash(
                self.key.0,
                std::ptr::null(),
                hash.as_ptr(),
                hash.len() as u32,
                sig.as_mut_ptr(),
                sig.len() as u32,
                &mut len,
                NCRYPT_SILENT_FLAG,
            )
        };
        if r != 0 {
            return Err(err("sign", r));
        }
        raw_signature_to_der(&sig[..len as usize])
    }

    fn storage(&self) -> KeyStorage {
        self.storage
    }
}

/// The app's key store: the TPM first, the Software KSP without one.
pub fn key_store() -> crate::key::KeyStore {
    crate::key::KeyStore::new(Box::new(NcryptProvider::tpm()), Box::new(NcryptProvider::software()))
}

/// The same store for another key name (the ssh-agent's keys, `sshkeys`).
pub fn key_store_named(name: &str) -> crate::key::KeyStore {
    key_store().with_name(name)
}
