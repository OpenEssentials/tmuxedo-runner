//! The app's own settings (windows.md §11.4: Settings has four tabs:
//! Isolation, Guardrails, Updates, About). Kept as one JSON file in the
//! app's folder (`%LOCALAPPDATA%\tmuxedo\windows-app.json`); the token and the
//! key are never here (Credential Manager, the TPM).

use crate::launch::{valid_user_id, RunnerOptions};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The confirm question's timeouts the Guardrails tab offers (as the Mac).
pub const CONFIRM_TIMEOUTS: [u64; 4] = [15, 30, 60, 120];

/// The most folders granted to the separate user.
pub const MAX_GRANTS: usize = 64;

/// Where terminals run (windows.md §8; the Mac's `IsolationMode`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Isolation {
    /// As the owner: what they can open, their terminals can.
    #[default]
    FullAccess,
    /// As the hidden standard account the helper made; only granted folders.
    SeparateUser,
}

/// A folder as the grant list keeps it: an absolute drive path (`C:\…`),
/// one line, no NUL; the helper checks the rest when it grants.
pub fn grant_path_ok(p: &str) -> bool {
    let b = p.as_bytes();
    (4..=1024).contains(&p.len())
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && b[2] == b'\\'
        && !p.contains(['\0', '\r', '\n', '/'])
        && !p.split('\\').any(|c| c == ".." || c == ".")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppSettings {
    /// Remote viewers may watch, not type (the runner's `--observe-only`).
    pub observe_only: bool,
    /// Ask on this PC before remote control (the runner's confirm exchange).
    pub confirm_on_pc: bool,
    /// Seconds the question stays open; one of [`CONFIRM_TIMEOUTS`].
    pub confirm_timeout: u64,
    /// Toasts for needs-you sessions and this PC's pairing.
    pub notifications: bool,
    /// The account this PC serves, learned at the first connection after
    /// pairing (never set from the UI); cleared on unpair.
    pub allow_user: Option<String>,
    /// Where terminals run; changed only by the Isolation tab's commands.
    pub isolation: Isolation,
    /// Folders granted to the separate user (as the helper's `grant` was told).
    pub grants: Vec<String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            observe_only: false,
            confirm_on_pc: false,
            confirm_timeout: 30,
            notifications: true,
            allow_user: None,
            isolation: Isolation::FullAccess,
            grants: vec![],
        }
    }
}

/// What a change from the Settings window means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Unchanged,
    /// Saved; the app needs nothing else.
    Saved,
    /// Saved; the runner restarts to take it (its flags changed).
    RestartRunner,
}

impl AppSettings {
    /// Junk or an unreadable file reads as the defaults; bad values are fixed.
    pub fn from_json(bytes: &[u8]) -> Self {
        let mut s: Self = serde_json::from_slice(bytes).unwrap_or_default();
        s.normalise();
        s
    }

    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec_pretty(self).unwrap_or_default()
    }

    fn normalise(&mut self) {
        if !CONFIRM_TIMEOUTS.contains(&self.confirm_timeout) {
            self.confirm_timeout = 30;
        }
        if self.allow_user.as_deref().is_some_and(|u| !valid_user_id(u)) {
            self.allow_user = None;
        }
        let mut seen: Vec<String> = vec![];
        self.grants.retain(|g| {
            let fresh = grant_path_ok(g) && !seen.iter().any(|s| s.eq_ignore_ascii_case(g));
            seen.push(g.clone());
            fresh
        });
        self.grants.truncate(MAX_GRANTS);
    }

    /// A folder granted now (the helper said yes). False when it was already there.
    pub fn add_grant(&mut self, path: &str) -> Result<bool, String> {
        if !grant_path_ok(path) {
            return Err(format!("{path} is not a folder tmuxedo can grant"));
        }
        if self.grants.iter().any(|g| g.eq_ignore_ascii_case(path)) {
            return Ok(false);
        }
        if self.grants.len() >= MAX_GRANTS {
            return Err(format!("at most {MAX_GRANTS} folders can be granted"));
        }
        self.grants.push(path.into());
        Ok(true)
    }

    /// A folder revoked now. False when it was not granted.
    pub fn remove_grant(&mut self, path: &str) -> bool {
        let before = self.grants.len();
        self.grants.retain(|g| !g.eq_ignore_ascii_case(path));
        before != self.grants.len()
    }

    /// What `startRunner` asks the helper to pass as the runner's flags
    /// (separate-user mode: the app does not start that runner itself).
    pub fn helper_guardrails(&self) -> Value {
        let o = self.runner_options();
        let mut g = serde_json::Map::new();
        if o.observe_only {
            g.insert("observeOnly".into(), Value::Bool(true));
        }
        if let Some(u) = o.allow_user {
            g.insert("allowUser".into(), Value::String(u));
        }
        if let Some(t) = o.confirm_timeout {
            g.insert("confirmTimeout".into(), Value::from(t));
        }
        Value::Object(g)
    }

    pub fn runner_options(&self) -> RunnerOptions {
        RunnerOptions {
            work_dir: None,
            observe_only: self.observe_only,
            allow_user: self.allow_user.clone(),
            confirm_timeout: self.confirm_on_pc.then_some(self.confirm_timeout),
            // Set by the full-access supervisor, which owns the holder task.
            holder_task: false,
        }
    }

    /// A change from the UI: only the switches it may set, with their types;
    /// anything else is refused whole.
    pub fn apply(&mut self, patch: &Value) -> Result<Applied, String> {
        let obj = patch.as_object().ok_or("not a settings change")?;
        let mut next = self.clone();
        for (k, v) in obj {
            match k.as_str() {
                "observeOnly" => next.observe_only = v.as_bool().ok_or("observeOnly must be true or false")?,
                "confirmOnPc" => next.confirm_on_pc = v.as_bool().ok_or("confirmOnPc must be true or false")?,
                "notifications" => next.notifications = v.as_bool().ok_or("notifications must be true or false")?,
                "confirmTimeout" => {
                    let t = v.as_u64().filter(|t| CONFIRM_TIMEOUTS.contains(t));
                    next.confirm_timeout = t.ok_or("confirmTimeout must be 15, 30, 60 or 120")?;
                }
                other => return Err(format!("{other} cannot be changed here")),
            }
        }
        if next == *self {
            return Ok(Applied::Unchanged);
        }
        let restart = next.runner_options() != self.runner_options();
        *self = next;
        Ok(if restart {
            Applied::RestartRunner
        } else {
            Applied::Saved
        })
    }

    /// The first connection after pairing names the account; it is pinned
    /// from then on. Returns true when it was learned now (restart to pin it).
    pub fn learn_account(&mut self, user: &str) -> bool {
        if self.allow_user.is_some() || !valid_user_id(user) {
            return false;
        }
        self.allow_user = Some(user.into());
        true
    }

    /// Unpair / the kill switch: the pinned account goes with the pairing.
    pub fn forget_pairing(&mut self) {
        self.allow_user = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn junk_reads_as_defaults_and_bad_values_are_fixed() {
        assert_eq!(AppSettings::from_json(b"nonsense"), AppSettings::default());
        let s = AppSettings::from_json(br#"{"confirmTimeout":7,"allowUser":"a b","observeOnly":true,"x":1}"#);
        assert_eq!(s.confirm_timeout, 30);
        assert_eq!(s.allow_user, None);
        assert!(s.observe_only);
        let back = AppSettings::from_json(&s.to_json());
        assert_eq!(back, s);
    }

    #[test]
    fn apply_takes_only_the_switches() {
        let mut s = AppSettings::default();
        assert_eq!(s.apply(&json!({"notifications": false})), Ok(Applied::Saved));
        assert_eq!(s.apply(&json!({"notifications": false})), Ok(Applied::Unchanged));
        assert_eq!(s.apply(&json!({"observeOnly": true})), Ok(Applied::RestartRunner));
        // The timeout matters to the runner only while confirm is on.
        assert_eq!(s.apply(&json!({"confirmTimeout": 60})), Ok(Applied::Saved));
        assert_eq!(s.apply(&json!({"confirmOnPc": true})), Ok(Applied::RestartRunner));
        assert_eq!(s.runner_options().confirm_timeout, Some(60));
        let before = s.clone();
        assert!(s.apply(&json!({"allowUser": "someone"})).is_err());
        assert!(s.apply(&json!({"confirmTimeout": 61})).is_err());
        assert!(s.apply(&json!({"observeOnly": "yes", "notifications": true})).is_err());
        assert!(s.apply(&json!([])).is_err());
        assert_eq!(s, before, "a refused change changes nothing");
    }

    #[test]
    fn isolation_and_grants_are_not_switches() {
        let mut s = AppSettings::default();
        assert_eq!(s.isolation, Isolation::FullAccess);
        assert!(s.apply(&json!({"isolation": "separateUser"})).is_err());
        assert!(s.apply(&json!({"grants": ["C:\\x"]})).is_err());
        assert_eq!(s, AppSettings::default());
        s.isolation = Isolation::SeparateUser;
        let back = AppSettings::from_json(&s.to_json());
        assert_eq!(back.isolation, Isolation::SeparateUser);
        assert!(String::from_utf8(s.to_json())
            .unwrap()
            .contains(r#""isolation": "separateUser""#));
    }

    #[test]
    fn grants_are_kept_clean() {
        let mut s = AppSettings::default();
        assert_eq!(s.add_grant(r"C:\Users\a\src\app"), Ok(true));
        assert_eq!(
            s.add_grant(r"c:\users\A\SRC\app"),
            Ok(false),
            "Windows names have no case"
        );
        for bad in [
            r"src\app",
            r"\\server\share\x",
            "C:",
            r"C:\a\..\b",
            "C:/x",
            "C:\\x\ny",
            "",
        ] {
            assert!(s.add_grant(bad).is_err(), "{bad:?}");
        }
        assert!(s.remove_grant(r"C:\USERS\a\src\app"));
        assert!(!s.remove_grant(r"C:\nope"));
        let junk = br#"{"grants":["C:\\ok","nope","C:\\OK","C:\\..\\x"],"isolation":"weird"}"#;
        let s = AppSettings::from_json(junk);
        assert_eq!(s, AppSettings::default(), "an unknown isolation reads as the defaults");
        let s = AppSettings::from_json(br#"{"grants":["C:\\ok","nope","C:\\OK"]}"#);
        assert_eq!(s.grants, [r"C:\ok"]);
    }

    #[test]
    fn guardrails_for_the_helper() {
        let mut s = AppSettings::default();
        assert_eq!(s.helper_guardrails(), json!({}));
        s.observe_only = true;
        s.confirm_on_pc = true;
        s.allow_user = Some("u1".into());
        assert_eq!(
            s.helper_guardrails(),
            json!({"observeOnly": true, "allowUser": "u1", "confirmTimeout": 30})
        );
    }

    #[test]
    fn the_account_is_learned_once() {
        let mut s = AppSettings::default();
        assert!(!s.learn_account("bad id"));
        assert!(s.learn_account("u1"));
        assert!(!s.learn_account("u2"));
        assert_eq!(s.runner_options().allow_user.as_deref(), Some("u1"));
        s.forget_pairing();
        assert_eq!(s.allow_user, None);
    }
}
