//! The machine key (docs/design/windows.md §11.2, mac-pairing.md §3.1).
//!
//! On a PC with a TPM the key is created in the **Microsoft Platform Crypto
//! Provider**: ECDSA P-256, export policy 0 (never exportable), no UI policy
//! (the runner reconnects unattended). Without a TPM (some VMs, CI) it is
//! created in the **Microsoft Software Key Storage Provider**, also
//! non-exportable, and the pairing claims `keyStorage: "software"`; the server
//! then shows "Key not hardware-bound" on the machine (D-WIN6).
//!
//! The providers are behind [`KeyProvider`]; `win::ncrypt` is the NCrypt
//! one. The fallback rule, the public-key blob, the JWK, the fingerprint and
//! the signature encoding are here and tested on any OS.

use crate::b64;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt;

/// The key's name in both providers (per user: no machine-key flag).
pub const KEY_NAME: &str = "tmuxedo-machine-key";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyStorage {
    /// A TPM (the Platform Crypto Provider).
    Hardware,
    /// The Software KSP: as safe as the user account.
    Software,
}

impl KeyStorage {
    /// The value of `keyStorage` in `POST /api/pair/start`.
    pub fn as_str(self) -> &'static str {
        match self {
            KeyStorage::Hardware => "hardware",
            KeyStorage::Software => "software",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    /// This provider cannot be used here (no TPM, TPM not ready, provider missing).
    Unavailable(String),
    /// No key by that name.
    NotFound,
    /// Anything else (a refused signature, a corrupt blob).
    Failed(String),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyError::Unavailable(s) => write!(f, "key storage unavailable: {s}"),
            KeyError::NotFound => f.write_str("no machine key"),
            KeyError::Failed(s) => write!(f, "machine key: {s}"),
        }
    }
}

impl std::error::Error for KeyError {}

/// A P-256 signing key whose private half never leaves its provider.
pub trait MachineKey: Send + Sync {
    /// The public point's coordinates.
    fn public_xy(&self) -> ([u8; 32], [u8; 32]);
    /// ECDSA P-256 over SHA-256 of `message`, DER encoded.
    fn sign(&self, message: &[u8]) -> Result<Vec<u8>, KeyError>;
    fn storage(&self) -> KeyStorage;
}

/// The public JWK the server stores: `{kty, crv, x, y}`.
pub fn public_jwk(key: &dyn MachineKey) -> Value {
    let (x, y) = key.public_xy();
    json!({ "kty": "EC", "crv": "P-256", "x": b64::url(&x), "y": b64::url(&y) })
}

/// base64url SHA-256 of the RFC 7638 thumbprint input; equal to the server's `keyFingerprint`.
pub fn fingerprint(key: &dyn MachineKey) -> String {
    let (x, y) = key.public_xy();
    let canonical = format!(
        "{{\"crv\":\"P-256\",\"kty\":\"EC\",\"x\":\"{}\",\"y\":\"{}\"}}",
        b64::url(&x),
        b64::url(&y)
    );
    b64::url(&Sha256::digest(canonical.as_bytes()))
}

/// "AbCd EfGh IjKl MnOp", what the approve screen shows.
pub fn short_fingerprint(fp: &str) -> String {
    let s: Vec<char> = fp.chars().take(16).collect();
    s.chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Sign `text` and encode for the server (base64url DER).
pub fn sign_b64url(key: &dyn MachineKey, text: &str) -> Result<String, KeyError> {
    Ok(b64::url(&key.sign(text.as_bytes())?))
}

/// One key storage provider.
pub trait KeyProvider: Send + Sync {
    fn storage(&self) -> KeyStorage;
    /// The named key, or `NotFound`.
    fn open(&self, name: &str) -> Result<Box<dyn MachineKey>, KeyError>;
    /// A new key, replacing one of the same name.
    fn create(&self, name: &str) -> Result<Box<dyn MachineKey>, KeyError>;
    /// Delete the named key; a missing key is not an error.
    fn delete(&self, name: &str) -> Result<(), KeyError>;
}

/// The TPM first, the Software KSP when the TPM is unavailable.
pub struct KeyStore {
    hardware: Box<dyn KeyProvider>,
    software: Box<dyn KeyProvider>,
    name: String,
}

impl KeyStore {
    pub fn new(hardware: Box<dyn KeyProvider>, software: Box<dyn KeyProvider>) -> Self {
        Self {
            hardware,
            software,
            name: KEY_NAME.into(),
        }
    }

    pub fn with_name(mut self, name: &str) -> Self {
        self.name = name.into();
        self
    }

    /// The paired key: the TPM's if there is one, else the software one.
    /// A TPM that is there but cannot be opened is an error, never a silent
    /// switch to a different key.
    pub fn load(&self) -> Result<Option<Box<dyn MachineKey>>, KeyError> {
        match self.hardware.open(&self.name) {
            Ok(k) => return Ok(Some(k)),
            Err(KeyError::NotFound) | Err(KeyError::Unavailable(_)) => {}
            Err(e) => return Err(e),
        }
        match self.software.open(&self.name) {
            Ok(k) => Ok(Some(k)),
            Err(KeyError::NotFound) | Err(KeyError::Unavailable(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// A NEW key for a new pairing (a pairing never reuses a key): any old
    /// key is deleted from both providers first. The TPM is used when it is
    /// available; only `Unavailable` falls back to software, so a TPM error
    /// that is not "no TPM" is shown, not hidden behind a weaker key.
    pub fn create(&self) -> Result<Box<dyn MachineKey>, KeyError> {
        self.delete();
        match self.hardware.create(&self.name) {
            Ok(k) => Ok(k),
            Err(KeyError::Unavailable(_)) => self.software.create(&self.name),
            Err(e) => Err(e),
        }
    }

    /// Unpair: the key is gone from both providers.
    pub fn delete(&self) {
        let _ = self.hardware.delete(&self.name);
        let _ = self.software.delete(&self.name);
    }
}

/// BCRYPT_ECDSA_PUBLIC_P256_MAGIC ("ECS1").
pub const ECDSA_PUBLIC_P256_MAGIC: u32 = 0x3153_4345;

/// The coordinates from a `BCRYPT_ECCPUBLIC_BLOB` (`NCryptExportKey`):
/// `{magic: u32 LE, cbKey: u32 LE}` then X and Y, `cbKey` bytes each.
pub fn parse_ecc_public_blob(blob: &[u8]) -> Result<([u8; 32], [u8; 32]), KeyError> {
    let bad = |m: &str| KeyError::Failed(format!("public key blob: {m}"));
    if blob.len() < 8 {
        return Err(bad("too short"));
    }
    let magic = u32::from_le_bytes(blob[0..4].try_into().unwrap());
    let len = u32::from_le_bytes(blob[4..8].try_into().unwrap()) as usize;
    if magic != ECDSA_PUBLIC_P256_MAGIC {
        return Err(bad("not an ECDSA P-256 public key"));
    }
    if len != 32 || blob.len() != 8 + 64 {
        return Err(bad("wrong length"));
    }
    let mut x = [0u8; 32];
    let mut y = [0u8; 32];
    x.copy_from_slice(&blob[8..40]);
    y.copy_from_slice(&blob[40..72]);
    Ok((x, y))
}

/// NCrypt signs as raw `r ‖ s` (64 bytes); the Mac sends DER, so the app
/// does too (the server accepts both).
pub fn raw_signature_to_der(raw: &[u8]) -> Result<Vec<u8>, KeyError> {
    if raw.len() != 64 {
        return Err(KeyError::Failed(format!("signature of {} bytes, not 64", raw.len())));
    }
    fn integer(v: &[u8]) -> Vec<u8> {
        let start = v.iter().position(|&b| b != 0).unwrap_or(v.len() - 1);
        let v = &v[start..];
        let mut out = vec![0x02];
        if v[0] & 0x80 != 0 {
            out.push(v.len() as u8 + 1);
            out.push(0);
        } else {
            out.push(v.len() as u8);
        }
        out.extend_from_slice(v);
        out
    }
    let r = integer(&raw[..32]);
    let s = integer(&raw[32..]);
    let mut der = vec![0x30, (r.len() + s.len()) as u8];
    der.extend(r);
    der.extend(s);
    Ok(der)
}

/// The other way: a DER `SEQUENCE { INTEGER r, INTEGER s }` back to raw
/// `r ‖ s`, 32 bytes each (the SSH signature blob wants the integers).
pub fn der_signature_to_raw(der: &[u8]) -> Result<[u8; 64], KeyError> {
    let bad = || KeyError::Failed("not a P-256 DER signature".into());
    let rest = der.strip_prefix(&[0x30]).ok_or_else(bad)?;
    let (&len, body) = rest.split_first().ok_or_else(bad)?;
    if len as usize != body.len() || len >= 0x80 {
        return Err(bad());
    }
    let mut out = [0u8; 64];
    let mut at = body;
    for half in 0..2 {
        let r = at.strip_prefix(&[0x02]).ok_or_else(bad)?;
        let (&n, r) = r.split_first().ok_or_else(bad)?;
        let n = n as usize;
        if n == 0 || n > r.len() || n > 33 {
            return Err(bad());
        }
        let v = &r[..n];
        let v = if n == 33 {
            v.strip_prefix(&[0]).ok_or_else(bad)?
        } else {
            v
        };
        out[half * 32 + 32 - v.len()..half * 32 + 32].copy_from_slice(v);
        at = &r[n..];
    }
    if !at.is_empty() {
        return Err(bad());
    }
    Ok(out)
}

/// Keys in memory, for tests and for the shell's demo mode.
pub mod memory {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// A provider holding `Box<dyn MachineKey>` factories by name.
    pub struct MemoryProvider<F: Fn() -> Box<dyn MachineKey> + Send + Sync> {
        pub storage: KeyStorage,
        /// `Some(why)`: behaves as a missing provider (no TPM).
        pub unavailable: Option<String>,
        pub make: F,
        pub keys: Arc<Mutex<HashMap<String, Arc<dyn MachineKey>>>>,
    }

    struct Shared(Arc<dyn MachineKey>);
    impl MachineKey for Shared {
        fn public_xy(&self) -> ([u8; 32], [u8; 32]) {
            self.0.public_xy()
        }
        fn sign(&self, m: &[u8]) -> Result<Vec<u8>, KeyError> {
            self.0.sign(m)
        }
        fn storage(&self) -> KeyStorage {
            self.0.storage()
        }
    }

    impl<F: Fn() -> Box<dyn MachineKey> + Send + Sync> KeyProvider for MemoryProvider<F> {
        fn storage(&self) -> KeyStorage {
            self.storage
        }
        fn open(&self, name: &str) -> Result<Box<dyn MachineKey>, KeyError> {
            if let Some(why) = &self.unavailable {
                return Err(KeyError::Unavailable(why.clone()));
            }
            let keys = self.keys.lock().unwrap();
            keys.get(name)
                .map(|k| Box::new(Shared(k.clone())) as Box<dyn MachineKey>)
                .ok_or(KeyError::NotFound)
        }
        fn create(&self, name: &str) -> Result<Box<dyn MachineKey>, KeyError> {
            if let Some(why) = &self.unavailable {
                return Err(KeyError::Unavailable(why.clone()));
            }
            let k: Arc<dyn MachineKey> = Arc::from((self.make)());
            self.keys.lock().unwrap().insert(name.into(), k.clone());
            Ok(Box::new(Shared(k)))
        }
        fn delete(&self, name: &str) -> Result<(), KeyError> {
            self.keys.lock().unwrap().remove(name);
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) mod test_key {
    use super::*;
    use p256::ecdsa::signature::{Signer, Verifier};
    use p256::ecdsa::{Signature, SigningKey, VerifyingKey};

    /// A software P-256 key standing in for NCrypt in tests.
    pub struct TestKey {
        pub sk: SigningKey,
        pub storage: KeyStorage,
    }

    impl TestKey {
        pub fn new(storage: KeyStorage) -> Self {
            // A distinct key per call, also across parallel tests: the seed is the hash of a
            // process-wide counter (a shared per-byte counter could repeat a seed under contention).
            use std::sync::atomic::{AtomicU64, Ordering};
            static N: AtomicU64 = AtomicU64::new(1);
            let seed = Sha256::digest(N.fetch_add(1, Ordering::Relaxed).to_le_bytes());
            Self {
                sk: SigningKey::from_slice(&seed).unwrap(),
                storage,
            }
        }
        pub fn verifying(&self) -> VerifyingKey {
            *self.sk.verifying_key()
        }
    }

    impl MachineKey for TestKey {
        fn public_xy(&self) -> ([u8; 32], [u8; 32]) {
            let p = self.sk.verifying_key().to_encoded_point(false);
            let b = p.as_bytes();
            (b[1..33].try_into().unwrap(), b[33..65].try_into().unwrap())
        }
        fn sign(&self, message: &[u8]) -> Result<Vec<u8>, KeyError> {
            // As NCrypt does: raw r‖s, then the app's DER encoding.
            let sig: Signature = self.sk.sign(message);
            raw_signature_to_der(&sig.to_bytes())
        }
        fn storage(&self) -> KeyStorage {
            self.storage
        }
    }

    pub fn verify_der(vk: &VerifyingKey, message: &[u8], der: &[u8]) -> bool {
        Signature::from_der(der)
            .map(|s| vk.verify(message, &s).is_ok())
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::memory::MemoryProvider;
    use super::test_key::{verify_der, TestKey};
    use super::*;
    use std::sync::Arc;

    fn provider(storage: KeyStorage, unavailable: Option<&str>) -> Box<dyn KeyProvider> {
        Box::new(MemoryProvider {
            storage,
            unavailable: unavailable.map(str::to_string),
            make: move || Box::new(TestKey::new(storage)) as Box<dyn MachineKey>,
            keys: Arc::default(),
        })
    }

    #[test]
    fn a_tpm_is_used_when_there_is_one() {
        let ks = KeyStore::new(
            provider(KeyStorage::Hardware, None),
            provider(KeyStorage::Software, None),
        );
        assert!(ks.load().unwrap().is_none());
        let k = ks.create().unwrap();
        assert_eq!(k.storage(), KeyStorage::Hardware);
        let again = ks.load().unwrap().unwrap();
        assert_eq!(again.storage(), KeyStorage::Hardware);
        assert_eq!(fingerprint(&*again), fingerprint(&*k));
        ks.delete();
        assert!(ks.load().unwrap().is_none());
    }

    #[test]
    fn no_tpm_falls_back_to_software_and_says_so() {
        let ks = KeyStore::new(
            provider(KeyStorage::Hardware, Some("no TPM")),
            provider(KeyStorage::Software, None),
        );
        let k = ks.create().unwrap();
        assert_eq!(k.storage(), KeyStorage::Software);
        assert_eq!(k.storage().as_str(), "software");
        assert_eq!(ks.load().unwrap().unwrap().storage(), KeyStorage::Software);
    }

    #[test]
    fn a_tpm_error_that_is_not_no_tpm_is_not_hidden() {
        struct Broken;
        impl KeyProvider for Broken {
            fn storage(&self) -> KeyStorage {
                KeyStorage::Hardware
            }
            fn open(&self, _: &str) -> Result<Box<dyn MachineKey>, KeyError> {
                Err(KeyError::Failed("TPM locked out".into()))
            }
            fn create(&self, _: &str) -> Result<Box<dyn MachineKey>, KeyError> {
                Err(KeyError::Failed("TPM locked out".into()))
            }
            fn delete(&self, _: &str) -> Result<(), KeyError> {
                Ok(())
            }
        }
        let ks = KeyStore::new(Box::new(Broken), provider(KeyStorage::Software, None));
        assert_eq!(ks.create().err(), Some(KeyError::Failed("TPM locked out".into())));
        assert!(ks.load().is_err());
    }

    #[test]
    fn a_new_pairing_replaces_the_old_key_everywhere() {
        let hw = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let make_hw = |unavailable: Option<&str>| -> Box<dyn KeyProvider> {
            Box::new(MemoryProvider {
                storage: KeyStorage::Hardware,
                unavailable: unavailable.map(str::to_string),
                make: || Box::new(TestKey::new(KeyStorage::Hardware)) as Box<dyn MachineKey>,
                keys: hw.clone(),
            })
        };
        let ks = KeyStore::new(make_hw(None), provider(KeyStorage::Software, None));
        let a = fingerprint(&*ks.create().unwrap());
        let b = fingerprint(&*ks.create().unwrap());
        assert_ne!(a, b);
        assert_eq!(hw.lock().unwrap().len(), 1);
    }

    #[test]
    fn jwk_and_fingerprint_follow_rfc7638() {
        let k = TestKey::new(KeyStorage::Hardware);
        let j = public_jwk(&k);
        assert_eq!(j["kty"], "EC");
        assert_eq!(j["crv"], "P-256");
        let (x, y) = (j["x"].as_str().unwrap(), j["y"].as_str().unwrap());
        assert_eq!(x.len(), 43);
        let canonical = format!("{{\"crv\":\"P-256\",\"kty\":\"EC\",\"x\":\"{x}\",\"y\":\"{y}\"}}");
        assert_eq!(fingerprint(&k), b64::url(&Sha256::digest(canonical)));
        assert_eq!(short_fingerprint("AbCdEfGhIjKlMnOpQrSt"), "AbCd EfGh IjKl MnOp");
    }

    #[test]
    fn ecc_public_blob() {
        let mut blob = Vec::new();
        blob.extend(ECDSA_PUBLIC_P256_MAGIC.to_le_bytes());
        blob.extend(32u32.to_le_bytes());
        blob.extend([1u8; 32]);
        blob.extend([2u8; 32]);
        assert_eq!(parse_ecc_public_blob(&blob).unwrap(), ([1u8; 32], [2u8; 32]));
        let mut wrong_magic = blob.clone();
        wrong_magic[0] ^= 1;
        assert!(parse_ecc_public_blob(&wrong_magic).is_err());
        assert!(parse_ecc_public_blob(&blob[..70]).is_err());
        assert!(parse_ecc_public_blob(&[]).is_err());
        let mut p384 = blob.clone();
        p384[4] = 48;
        assert!(parse_ecc_public_blob(&p384).is_err());
    }

    #[test]
    fn raw_signatures_become_der_that_verifies() {
        let k = TestKey::new(KeyStorage::Software);
        for msg in [&b"tmuxedo-runner-proof-v1\nnonce\nlookup"[..], b"", b"x"] {
            let der = k.sign(msg).unwrap();
            assert!(verify_der(&k.verifying(), msg, &der));
            assert!(!verify_der(&k.verifying(), b"other", &der));
        }
        // High bits and leading zeros.
        let mut raw = [0u8; 64];
        raw[0] = 0x80;
        raw[63] = 1;
        let der = raw_signature_to_der(&raw).unwrap();
        assert_eq!(&der[..5], &[0x30, 38, 0x02, 33, 0x00]);
        assert_eq!(&der[der.len() - 3..], &[0x02, 1, 1]);
        assert!(raw_signature_to_der(&raw[..63]).is_err());
        assert_eq!(der_signature_to_raw(&der).unwrap(), raw);
        let sig = k.sign(b"x").unwrap();
        assert_eq!(raw_signature_to_der(&der_signature_to_raw(&sig).unwrap()).unwrap(), sig);
        for bad in [&b""[..], &[0x30, 0], &[0x31, 2, 2, 0], &der[..der.len() - 1]] {
            assert!(der_signature_to_raw(bad).is_err(), "{bad:?}");
        }
    }
}
