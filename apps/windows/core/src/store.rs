//! The runner credential on this PC (windows.md §11.2, mac-pairing.md §3.1).
//!
//! One generic credential in Windows Credential Manager, local persistence
//! (`CRED_PERSIST_LOCAL_MACHINE`: never roams with the profile), holding the
//! token and what the pairing said. The token is handed to the runner child
//! in its environment and never written to a file. A copy of the credential
//! is useless on another PC: the TPM key it is bound to is not there.

use crate::pairing::PairedMachine;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// The credential's target name.
pub const TARGET: &str = "tmuxedo/runner";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Credential {
    pub runner_token: String,
    pub machine: PairedMachine,
}

impl Credential {
    pub fn to_blob(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a credential serialises")
    }

    /// A blob this app wrote; anything else is "not paired".
    pub fn from_blob(b: &[u8]) -> Option<Self> {
        let c: Self = serde_json::from_slice(b).ok()?;
        crate::signing::token_lookup(&c.runner_token)?;
        Some(c)
    }
}

pub trait TokenStore: Send + Sync {
    fn load(&self) -> Result<Option<Credential>, String>;
    fn save(&self, c: &Credential) -> Result<(), String>;
    /// A missing credential is not an error.
    fn delete(&self) -> Result<(), String>;
}

/// For tests and the shell's demo mode.
#[derive(Default)]
pub struct MemoryStore(pub Mutex<Option<Vec<u8>>>);

impl TokenStore for MemoryStore {
    fn load(&self) -> Result<Option<Credential>, String> {
        Ok(self.0.lock().unwrap().as_deref().and_then(Credential::from_blob))
    }
    fn save(&self, c: &Credential) -> Result<(), String> {
        *self.0.lock().unwrap() = Some(c.to_blob());
        Ok(())
    }
    fn delete(&self) -> Result<(), String> {
        *self.0.lock().unwrap() = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cred() -> Credential {
        Credential {
            runner_token: "tmr.LkUp.secret".into(),
            machine: PairedMachine {
                machine_id: "m1".into(),
                name: "DESK-PC".into(),
                server: "https://tmuxedo.dev".into(),
                method: "phone".into(),
                paired_at_ms: 1,
                key_storage: "hardware".into(),
                key_fingerprint: "fp".into(),
            },
        }
    }

    #[test]
    fn round_trips_and_refuses_junk() {
        let s = MemoryStore::default();
        assert_eq!(s.load().unwrap(), None);
        s.save(&cred()).unwrap();
        assert_eq!(s.load().unwrap(), Some(cred()));
        s.delete().unwrap();
        s.delete().unwrap();
        assert_eq!(s.load().unwrap(), None);
        assert_eq!(Credential::from_blob(b"junk"), None);
        let mut bad = cred();
        bad.runner_token = "not-a-token".into();
        assert_eq!(Credential::from_blob(&bad.to_blob()), None);
    }
}
