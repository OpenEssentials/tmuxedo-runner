//! SSH keys this PC holds for the runner's ssh-agent (windows.md §20.4; the
//! Mac's `SshKeys`, docs/design/secrets-and-env.md §6a.1).
//!
//! The runner asks the app over the signer:
//!
//!   → `{"op":"ssh_create","keyId":"…"}`  ← `{"publicKey":"ecdsa-sha2-nistp256 AAAA…","hardware":"tpm"}`
//!   → `{"op":"ssh_sign","keyId":"…","data":"<base64>"}`  ← `{"sig":"<base64 SSH signature blob>"}`
//!
//! Each key is an ECDSA P-256 key made by the same providers as the machine
//! key ([`crate::key::KeyStore`]: the TPM, else the Software KSP, never
//! exportable), named `tmuxedo-ssh-<keyId>`, so the private half never leaves
//! this PC and neither the runner nor an agent can read it. `hardware` is
//! `tpm` or `windows_software`; the runner maps it to what web stores.

use crate::b64;
use crate::key::{der_signature_to_raw, KeyError, KeyStorage, KeyStore, MachineKey};
use serde_json::{json, Value};

/// The provider key name for one SSH key.
pub fn key_name(id: &str) -> String {
    format!("tmuxedo-ssh-{id}")
}

/// A key id as web makes them (the runner checks the same).
pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The most data one signature covers (an SSH session's signing input is a few hundred bytes).
pub const MAX_DATA: usize = 64 * 1024;

/// SSH wire `string`: a big-endian length, then the bytes.
fn string(out: &mut Vec<u8>, b: &[u8]) {
    out.extend((b.len() as u32).to_be_bytes());
    out.extend_from_slice(b);
}

/// SSH wire `mpint` of an unsigned big-endian value.
fn mpint(out: &mut Vec<u8>, v: &[u8]) {
    let start = v.iter().position(|&b| b != 0).unwrap_or(v.len());
    let mut b = v[start..].to_vec();
    if b.first().is_some_and(|f| f & 0x80 != 0) {
        b.insert(0, 0);
    }
    string(out, &b);
}

/// `ecdsa-sha2-nistp256 <base64 blob>` for the key's public point.
pub fn public_line(key: &dyn MachineKey) -> String {
    let (x, y) = key.public_xy();
    let mut point = vec![4u8];
    point.extend(x);
    point.extend(y);
    let mut blob = Vec::new();
    string(&mut blob, b"ecdsa-sha2-nistp256");
    string(&mut blob, b"nistp256");
    string(&mut blob, &point);
    format!("ecdsa-sha2-nistp256 {}", b64::std(&blob))
}

/// The SSH signature blob: `string "ecdsa-sha2-nistp256"`, `string (mpint r, mpint s)`.
pub fn signature_blob(der: &[u8]) -> Result<Vec<u8>, KeyError> {
    let raw = der_signature_to_raw(der)?;
    let mut inner = Vec::new();
    mpint(&mut inner, &raw[..32]);
    mpint(&mut inner, &raw[32..]);
    let mut out = Vec::new();
    string(&mut out, b"ecdsa-sha2-nistp256");
    string(&mut out, &inner);
    Ok(out)
}

/// The app's SSH keys: a key store per key id.
pub struct SshKeys {
    store: Box<dyn Fn(&str) -> KeyStore + Send + Sync>,
}

impl SshKeys {
    /// `store(name)`: the TPM-first store for that key name (`win::ncrypt::key_store_named`).
    pub fn new(store: impl Fn(&str) -> KeyStore + Send + Sync + 'static) -> Self {
        Self { store: Box::new(store) }
    }

    fn store_for(&self, id: &str) -> Result<KeyStore, String> {
        if !valid_id(id) {
            return Err("bad key id".into());
        }
        Ok((self.store)(&key_name(id)))
    }

    /// The key for `id`, made now if there is none (web asks once per key).
    pub fn create(&self, id: &str) -> Result<(String, KeyStorage), String> {
        let ks = self.store_for(id)?;
        let key = match ks.load().map_err(|e| e.to_string())? {
            Some(k) => k,
            None => ks.create().map_err(|e| e.to_string())?,
        };
        Ok((public_line(&*key), key.storage()))
    }

    /// An SSH signature by `id` over `data`.
    pub fn sign(&self, id: &str, data: &[u8]) -> Result<Vec<u8>, String> {
        let ks = self.store_for(id)?;
        let key = ks.load().map_err(|e| e.to_string())?.ok_or("no such key on this PC")?;
        signature_blob(&key.sign(data).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    }

    /// Forget every key (the kill switch and unpairing leave them: web
    /// revokes a key, and the runner never asks for a revoked one).
    pub fn delete(&self, id: &str) {
        if let Ok(ks) = self.store_for(id) {
            ks.delete();
        }
    }

    /// The signer's `ssh_create` / `ssh_sign` answers.
    pub fn answer(&self, req: &Value) -> String {
        let (Some(op), Some(id)) = (req["op"].as_str(), req["keyId"].as_str()) else {
            return json!({"error": "bad request"}).to_string();
        };
        let r = match op {
            "ssh_create" => self.create(id).map(|(line, st)| {
                json!({"publicKey": line, "hardware": if st == KeyStorage::Hardware { "tpm" } else { "windows_software" }})
            }),
            "ssh_sign" => {
                let Some(data) = req["data"]
                    .as_str()
                    .and_then(b64::from_std)
                    .filter(|d| d.len() <= MAX_DATA)
                else {
                    return json!({"error": "bad request"}).to_string();
                };
                self.sign(id, &data).map(|sig| json!({"sig": b64::std(&sig)}))
            }
            _ => return json!({"error": "bad request"}).to_string(),
        };
        match r {
            Ok(v) => v.to_string(),
            Err(e) => json!({ "error": e }).to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::memory::MemoryProvider;
    use crate::key::test_key::TestKey;
    use crate::key::KeyProvider;
    use p256::ecdsa::signature::Verifier;
    use p256::ecdsa::{Signature, VerifyingKey};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    type Keys = Arc<Mutex<HashMap<String, Arc<dyn MachineKey>>>>;

    fn keys(tpm: bool) -> (SshKeys, Keys) {
        let hw: Keys = Arc::default();
        let sw: Keys = Arc::default();
        let (h, s) = (hw.clone(), sw.clone());
        let ssh = SshKeys::new(move |name: &str| {
            let p = |storage, keys: &Keys, unavailable: Option<&str>| -> Box<dyn KeyProvider> {
                Box::new(MemoryProvider {
                    storage,
                    unavailable: unavailable.map(str::to_string),
                    make: move || Box::new(TestKey::new(storage)) as Box<dyn MachineKey>,
                    keys: keys.clone(),
                })
            };
            KeyStore::new(
                p(KeyStorage::Hardware, &h, (!tpm).then_some("no TPM")),
                p(KeyStorage::Software, &s, None),
            )
            .with_name(name)
        });
        (ssh, if tpm { hw } else { sw })
    }

    /// Read SSH `string`s off the front of `b`.
    fn strings(mut b: &[u8]) -> Vec<Vec<u8>> {
        let mut out = vec![];
        while b.len() >= 4 {
            let n = u32::from_be_bytes(b[..4].try_into().unwrap()) as usize;
            out.push(b[4..4 + n].to_vec());
            b = &b[4 + n..];
        }
        assert!(b.is_empty());
        out
    }

    #[test]
    fn create_once_then_sign_what_ssh_verifies() {
        let (ssh, store) = keys(true);
        let a: Value = serde_json::from_str(&ssh.answer(&json!({"op": "ssh_create", "keyId": "k_1"}))).unwrap();
        assert_eq!(a["hardware"], "tpm");
        let line = a["publicKey"].as_str().unwrap();
        // A second create keeps the key.
        let b: Value = serde_json::from_str(&ssh.answer(&json!({"op": "ssh_create", "keyId": "k_1"}))).unwrap();
        assert_eq!(b["publicKey"], a["publicKey"]);
        assert_eq!(
            store.lock().unwrap().keys().cloned().collect::<Vec<_>>(),
            ["tmuxedo-ssh-k_1"]
        );

        let blob = b64::from_std(line.strip_prefix("ecdsa-sha2-nistp256 ").unwrap()).unwrap();
        let parts = strings(&blob);
        assert_eq!(parts[0], b"ecdsa-sha2-nistp256");
        assert_eq!(parts[1], b"nistp256");
        let vk = VerifyingKey::from_sec1_bytes(&parts[2]).unwrap();

        let data = b"session id and userauth request";
        let s: Value =
            serde_json::from_str(&ssh.answer(&json!({"op": "ssh_sign", "keyId": "k_1", "data": b64::std(data)})))
                .unwrap();
        let sig = strings(&b64::from_std(s["sig"].as_str().unwrap()).unwrap());
        assert_eq!(sig[0], b"ecdsa-sha2-nistp256");
        let ints = strings(&sig[1]);
        let fix = |v: &[u8]| {
            let v = v.strip_prefix(&[0]).unwrap_or(v);
            let mut o = [0u8; 32];
            o[32 - v.len()..].copy_from_slice(v);
            o
        };
        let mut raw = [0u8; 64];
        raw[..32].copy_from_slice(&fix(&ints[0]));
        raw[32..].copy_from_slice(&fix(&ints[1]));
        let sig = Signature::from_slice(&raw).unwrap();
        assert!(vk.verify(data, &sig).is_ok());
        assert!(vk.verify(b"other", &sig).is_err());
    }

    #[test]
    fn no_tpm_says_software() {
        let (ssh, _) = keys(false);
        let a: Value = serde_json::from_str(&ssh.answer(&json!({"op": "ssh_create", "keyId": "k"}))).unwrap();
        assert_eq!(a["hardware"], "windows_software");
    }

    #[test]
    fn bad_requests_and_unknown_keys() {
        let (ssh, store) = keys(true);
        for req in [
            json!({"op": "ssh_create"}),
            json!({"op": "ssh_create", "keyId": "../x"}),
            json!({"op": "ssh_create", "keyId": "x".repeat(65)}),
            json!({"op": "ssh_sign", "keyId": "k"}),
            json!({"op": "ssh_sign", "keyId": "k", "data": "%%"}),
            json!({"op": "ssh_sign", "keyId": "k", "data": b64::std(&vec![0; MAX_DATA + 1])}),
            json!({"op": "ssh_delete", "keyId": "k"}),
        ] {
            assert!(ssh.answer(&req).contains("error"), "{req}");
        }
        assert!(store.lock().unwrap().is_empty(), "nothing was made");
        assert_eq!(
            ssh.answer(&json!({"op": "ssh_sign", "keyId": "nope", "data": "AA=="})),
            r#"{"error":"no such key on this PC"}"#
        );
        ssh.answer(&json!({"op": "ssh_create", "keyId": "k"}));
        ssh.delete("k");
        assert!(store.lock().unwrap().is_empty());
    }
}
