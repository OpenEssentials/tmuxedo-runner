//! Setup profiles: per-machine status (docs/design/setup-profiles.md §7.2
//! "Drift", §11 Setup tab; plan setup-profiles, item status).
//!
//! - **Script logs:** each run's output, masked by the secret masker, goes to
//!   the gateway as `profile_log` frames (≤ 16 KiB each, the last with
//!   `end`) as soon as the run ends; web keeps the last 20 runs per script.
//!   A run that ends while the gateway is away is only in
//!   `<state>/profile/logs/<id>.log`.
//! - **Drift:** at the first slow tick after a pass, and every 10 minutes,
//!   the runner compares the machine with the profile it applied: each
//!   plugin's enablement, and each successful script's `check` (5 s; a
//!   non-zero exit is drift). Drift on a **locked** entry is put back at once
//!   (a pass that repairs it). Anything else is reported as
//!   `profile_status {state: "drift", drift: [...]}` with the last pass's
//!   steps, until an admin repairs it or the machine matches again. A hand
//!   edit of a managed file ([`crate::managed::hand_edited`]) is put back by a
//!   pass and reported once, until the next drift check.
//! - **`profile.apply {repair?}`** (web-only, through `machine.call`): a pass
//!   now, failed scripts retrying; `repair: true` also puts every drifted
//!   entry back (plugins set, scripts run again).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tmuxedo_protocol::profiles::{log_frames, Drift, Profile, State};

use crate::api::{err, respond, ApiResult, ReplyTo};
use crate::log;
use crate::profile::{dir, run_script, script_input, Applied, ScriptJob};

/// How often the machine is compared with its profile.
pub const DRIFT_EVERY: Duration = Duration::from_secs(10 * 60);
/// A script's `check` gets this long.
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

pub const METHODS: &[&str] = &[tmuxedo_protocol::profiles::METHOD_APPLY];

/// Plugins that are on this machine and no longer as the profile set them.
/// `state(id)`: None when the plugin is not here, else whether it is on.
pub fn plugin_drift(p: &Profile, state: impl Fn(&str) -> Option<bool>) -> Vec<Drift> {
    p.plugins
        .iter()
        .filter_map(|(id, &on)| {
            let now = state(id)?;
            (now != on).then(|| {
                Drift::new(
                    format!("plugins.{id}"),
                    if on {
                        "turned off on this machine"
                    } else {
                        "turned on on this machine"
                    },
                )
            })
        })
        .collect()
}

/// The scripts whose `check` runs: those with one whose last run for the
/// current input succeeded (a script that failed is a failed step, not drift).
pub fn checks_due<'a>(p: &'a Profile, applied: &Applied) -> Vec<&'a tmuxedo_protocol::profiles::Script> {
    p.scripts
        .iter()
        .filter(|s| s.check.as_deref().is_some_and(|c| !c.trim().is_empty()))
        .filter(|s| {
            let input = script_input(s, &p.secrets);
            applied.scripts.get(&s.id).and_then(|r| r.ok_input.as_deref()) == Some(input.as_str())
        })
        .collect()
}

/// A check's result as a drift item (None: it passed).
pub fn check_drift(id: &str, o: &crate::profile::ScriptOutcome) -> Option<Drift> {
    if o.ok() {
        return None;
    }
    let why = o.error.clone().unwrap_or_else(|| "failed".into());
    Some(Drift::new(format!("scripts.{id}"), format!("check {why}")))
}

/// A run id for `profile_log`: unique on this machine, `[A-Za-z0-9_-]`.
pub fn run_id(o: &crate::profile::ScriptOutcome) -> String {
    format!("{}-{}", o.started_at, o.input.get(..8).unwrap_or("0"))
}

impl crate::daemon::Daemon {
    /// A script ended: its masked log to the gateway (crate::profile calls it).
    pub(crate) async fn profile_send_log(&mut self, hash: &str, o: &crate::profile::ScriptOutcome, masked: &str) {
        if !self.gateway_ready() {
            return;
        }
        let ended = o.started_at + o.ms;
        for f in log_frames(hash, &o.id, &run_id(o), masked, o.exit, o.started_at, ended) {
            self.send_msg(tokio_tungstenite::tungstenite::Message::Text(f.to_string().into()))
                .await;
        }
    }

    /// From the slow tick: start a drift check when one is due.
    pub(crate) async fn profile_drift_tick(&mut self) {
        let due = self.profile.drift_checked.is_none_or(|t| t.elapsed() >= DRIFT_EVERY);
        if !due || self.profile.drift_running || self.profile.running.is_some() || !self.profile.started {
            return;
        }
        let Some(p) = self.profile.held.clone() else { return };
        if self.profile.applied.hash != p.hash {
            return;
        }
        // A hand-edited managed file: a pass puts it back and notes it; the check after it reports it.
        if !crate::managed::hand_edited(&self.opts.state_dir, &self.profile.applied.managed).is_empty() {
            self.profile_pass(false, false).await;
            return;
        }
        self.profile.drift_checked = Some(Instant::now());
        let plugins = plugin_drift(&p, |id| self.plugins.loaded(id).map(|_| self.plugins.enabled(id)));
        let env = self.profile_check_env(&p.hash);
        let jobs: Vec<ScriptJob> = checks_due(&p, &self.profile.applied)
            .into_iter()
            .map(|s| ScriptJob {
                id: s.id.clone(),
                input: String::new(),
                shell: s.shell.clone(),
                body: s.check.clone().unwrap_or_default(),
                timeout: CHECK_TIMEOUT,
                cwd: dir(&self.opts.state_dir).join("work").join(&s.id),
                env: env.clone(),
                // A check never gets the script's secrets: they are fetched for its run alone.
                secrets: None,
                secret_env: Default::default(),
            })
            .collect();
        if jobs.is_empty() {
            self.profile_drift_found(p.hash.clone(), plugins).await;
            return;
        }
        self.profile.drift_running = true;
        let tx = self.internal_tx.clone();
        let hash = p.hash.clone();
        tokio::spawn(async move {
            let mut found = plugins;
            for job in jobs {
                let id = job.id.clone();
                let o = run_script(job).await;
                found.extend(check_drift(&id, &o));
            }
            let _ = tx.send(crate::daemon::Internal::ProfileDrift { hash, found });
        });
    }

    /// A drift check ended (crate::daemon::Internal::ProfileDrift).
    pub(crate) async fn profile_drift_done(&mut self, hash: String, found: Vec<Drift>) {
        self.profile.drift_running = false;
        self.profile_drift_found(hash, found).await;
    }

    async fn profile_drift_found(&mut self, hash: String, mut found: Vec<Drift>) {
        // A pass started or the profile changed meanwhile: its own check follows it.
        let current = self.profile.held.as_ref().is_some_and(|p| p.hash == hash);
        if !current || self.profile.running.is_some() {
            self.profile.drift_checked = None;
            return;
        }
        let locked: Vec<String> = {
            let p = self.profile.held.as_ref().unwrap();
            found
                .iter()
                .filter(|d| p.is_locked(&d.entry))
                .map(|d| d.entry.clone())
                .collect()
        };
        // Put back at most once per drift interval: a repair that does not hold is reported instead.
        let may_repair = self.profile.locked_repaired.is_none_or(|t| t.elapsed() >= DRIFT_EVERY);
        if !locked.is_empty() && may_repair {
            self.profile.locked_repaired = Some(Instant::now());
            log!(
                "profile: locked entries drifted, putting them back: {}",
                locked.join(", ")
            );
            self.profile.repair.extend(locked);
            self.profile_pass(false, false).await;
            return;
        }
        found.extend(
            std::mem::take(&mut self.profile.edited)
                .into_iter()
                .map(|cli| Drift::new(format!("managed.{cli}"), "edited on this machine; put back")),
        );
        if found == self.profile.drift {
            return;
        }
        self.profile.drift = found;
        let Some((h, state, steps)) = self.profile.last_pass.clone().filter(|(h, ..)| *h == hash) else {
            return;
        };
        if self.profile.drift.is_empty() {
            log!("profile: {} matches its profile again", &h[..12]);
            // Back to the pass's own state, without clearing anything.
            let f = tmuxedo_protocol::profiles::status_frame(&h, state, &steps, crate::util::now_ms());
            self.profile_send_status(f).await;
        } else {
            let names: Vec<&str> = self.profile.drift.iter().map(|d| d.entry.as_str()).collect();
            log!("profile: {} drift: {}", &h[..12], names.join(", "));
            self.profile_status(&h, State::Drift, &steps).await;
        }
    }

    async fn profile_send_status(&mut self, f: Value) {
        self.profile.last_status = Some(f.clone());
        if self.gateway_ready() {
            self.send_msg(tokio_tungstenite::tungstenite::Message::Text(f.to_string().into()))
                .await;
        }
    }

    /// A check's environment: the runner's own and the profile's env (like a script's).
    fn profile_check_env(&self, hash: &str) -> BTreeMap<String, String> {
        let mut env: BTreeMap<String, String> = std::env::vars()
            .filter(|(k, _)| !k.starts_with("TMUXEDO_TOKEN"))
            .collect();
        env.extend(self.launch.effective_shell().env);
        env.insert("TMUXEDO_PROFILE_HASH".into(), hash.into());
        env.insert("HOME".into(), self.opts.home.clone());
        env
    }

    /// `profile.apply {repair?}`.
    pub(crate) async fn profile_request(&mut self, p: &Value, reply: ReplyTo) {
        let r = self.profile_apply(p).await;
        respond(reply, r, self);
    }

    async fn profile_apply(&mut self, p: &Value) -> ApiResult {
        let repair = match &p["repair"] {
            Value::Null => false,
            Value::Bool(b) => *b,
            _ => return Err(err("invalid_params", "repair is true or false")),
        };
        let Some(hash) = self.profile.held.as_ref().map(|h| h.hash.clone()) else {
            return Err(err("no_profile", "this machine holds no setup profile yet"));
        };
        let repaired: Vec<String> = if repair {
            self.profile.drift.iter().map(|d| d.entry.clone()).collect()
        } else {
            vec![]
        };
        self.profile.repair.extend(repaired.iter().cloned());
        let queued = self.profile.running.is_some();
        self.profile_pass(false, true).await;
        Ok(json!({ "hash": hash, "repair": repaired, "queued": queued }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmuxedo_protocol::profiles::parse_profile;

    const H: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn profile(doc: Value) -> Profile {
        parse_profile(&json!({"v": 1, "hash": H, "version": 1, "doc": doc})).unwrap()
    }

    fn outcome(exit: Option<i32>, error: Option<&str>) -> crate::profile::ScriptOutcome {
        crate::profile::ScriptOutcome {
            id: "tools".into(),
            input: "abcdef0123".into(),
            exit,
            ms: 3,
            error: error.map(Into::into),
            log: vec![],
            skipped: false,
            started_at: 1_764_000_000_000,
        }
    }

    #[test]
    fn plugin_drift_reports_only_plugins_here_and_changed_proof_setup_profiles_status() {
        let p = profile(
            json!({"v": 1, "plugins": {"claude": {"enabled": true}, "codex": {"enabled": false}, "cursor": {"enabled": true}}}),
        );
        let here = |id: &str| match id {
            "claude" => Some(false),
            "codex" => Some(true),
            _ => None,
        };
        let d = plugin_drift(&p, here);
        assert_eq!(
            d,
            vec![
                Drift::new("plugins.claude", "turned off on this machine"),
                Drift::new("plugins.codex", "turned on on this machine"),
            ]
        );
        assert!(plugin_drift(&p, |_| Some(true))
            .iter()
            .all(|d| d.entry != "plugins.claude"));
    }

    #[test]
    fn checks_run_only_for_scripts_that_last_succeeded() {
        let p = profile(json!({"v": 1, "scripts": [
            {"id": "a", "name": "A", "run": "on_change", "shell": "sh", "body": "true", "check": "test -f x", "timeoutSec": 10},
            {"id": "b", "name": "B", "run": "on_change", "shell": "sh", "body": "true", "check": "true", "timeoutSec": 10},
            {"id": "c", "name": "C", "run": "on_change", "shell": "sh", "body": "true", "timeoutSec": 10}
        ]}));
        let mut applied = Applied::default();
        for s in &p.scripts {
            let input = script_input(s, &p.secrets);
            let rec = applied.scripts.entry(s.id.clone()).or_default();
            rec.tried_input = Some(input.clone());
            if s.id != "b" {
                rec.ok_input = Some(input);
            }
        }
        let ids: Vec<&str> = checks_due(&p, &applied).iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["a"], "b failed (not drift), c has no check");
    }

    #[test]
    fn a_failed_check_is_drift() {
        assert_eq!(check_drift("tools", &outcome(Some(0), None)), None);
        assert_eq!(
            check_drift("tools", &outcome(Some(1), Some("exited with 1"))),
            Some(Drift::new("scripts.tools", "check exited with 1"))
        );
        assert_eq!(run_id(&outcome(None, None)), "1764000000000-abcdef01");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_check_runs_in_the_scripts_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker"), b"").unwrap();
        let job = |body: &str| ScriptJob {
            id: "tools".into(),
            input: String::new(),
            shell: "sh".into(),
            body: body.into(),
            timeout: CHECK_TIMEOUT,
            cwd: dir.path().to_path_buf(),
            env: std::env::vars().collect(),
            secrets: None,
            secret_env: Default::default(),
        };
        assert_eq!(check_drift("tools", &run_script(job("test -f marker")).await), None);
        assert!(check_drift("tools", &run_script(job("test -f missing")).await).is_some());
    }
}
