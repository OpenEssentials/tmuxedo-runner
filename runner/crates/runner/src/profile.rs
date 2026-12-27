//! Setup profiles: the reconcile loop (docs/design/setup-profiles.md §7.2).
//!
//! Web pushes the machine's effective profile (`profile` frame, crate
//! `tmuxedo_protocol::profiles`) after `welcome` and whenever an input
//! changes. The runner keeps the last one it was sent in
//! `<state>/profile/held.json`, so it applies offline too, and what it last
//! applied in `<state>/profile/applied.json` (0600, no secret values).
//!
//! A pass runs at runner start (with the held profile), on every `profile`
//! frame, and brings the machine to the profile in order: plugins, env,
//! managed settings (crate::managed), scripts. Every step compares before it writes, so the same hash twice is a
//! no-op apart from `every_start` scripts at runner start. A failing script
//! makes the pass `partial` and does not stop the ones after it. Scripts run
//! one at a time in document order, off the daemon's loop, each in its own
//! process group with its timeout.
//!
//! Secret references (§8, secret-refs): web turns the profile's env refs and
//! script secrets into bindings in the machine's secrets policy. An env ref
//! reaches new panes and agents at spawn time under its env name (never
//! `shell-init.sh`). A script's secrets are fetched for that script alone
//! (purpose `{kind: "script", scriptId, profileHash}`), never cached or
//! written anywhere, and go only into that script's process env; its output
//! is masked before it is kept.
//!
//! Telemetry (§10): the `telemetry` block configures the OTLP relay
//! (crate::usage::relay_daemon), one step `telemetry` after managed settings.
//! Script output is kept, masked, in `<state>/profile/logs/<id>.log` and sent
//! as `profile_log` frames; drift checks and `profile.apply` live in
//! crate::profile_status.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tmuxedo_protocol::profiles::{parse_profile, EnvEntry, Profile, Script, ScriptRun, State, Step, StepResult};

use crate::launch_config::ProfileEnv;
use crate::log;

/// Script output kept per run (the rest is cut, and the cut is said).
pub const MAX_LOG: usize = 64 * 1024;
/// How long a script's output may keep coming after it exited (a process it
/// left running in the background still holds the pipe).
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// How long a script waits for its secrets (web answers in 20 s or the request times out).
const SECRET_WAIT: Duration = Duration::from_secs(30);

pub(crate) fn no_secret(name: &str) -> String {
    format!("no secret named {name} reaches this machine (Settings → Secrets)")
}

/// Who an env secret ref is for (`to`, §8.1).
#[derive(Debug, Clone, Copy)]
pub enum RefTarget<'a> {
    Pane,
    Agent(&'a str),
}

/// The profile's `models.default` for a plugin: a name that may go on a command line.
fn default_model<'a>(p: &'a Profile, plugin: &str) -> Option<&'a str> {
    let m = p.doc.get("models")?.get("default")?.get(plugin)?.as_str()?.trim();
    crate::chat::valid_model(m).then_some(m)
}

/// The profile's env secret refs for `t`: (env name, secret name, locked).
pub fn secret_refs(p: &Profile, t: RefTarget) -> Vec<(String, String, bool)> {
    p.env
        .iter()
        .filter_map(|(name, e)| match e {
            EnvEntry::Secret { secret, to } => {
                let hit = to.iter().any(|x| match t {
                    RefTarget::Pane => x == "pane",
                    RefTarget::Agent(id) => x == "agent" || x.strip_prefix("agent:") == Some(id),
                });
                hit.then(|| (name.clone(), secret.clone(), p.is_locked(&format!("env.{name}"))))
            }
            EnvEntry::Value { .. } => None,
        })
        .collect()
}

pub fn dir(state_dir: &Path) -> PathBuf {
    state_dir.join("profile")
}

/// What the runner last did for one script.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScriptRecord {
    /// The input hash of the last run that exited 0.
    #[serde(default, rename = "okInput", skip_serializing_if = "Option::is_none")]
    pub ok_input: Option<String>,
    /// The input hash of the last run, however it ended.
    #[serde(default, rename = "triedInput", skip_serializing_if = "Option::is_none")]
    pub tried_input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(default)]
    pub at: u64,
}

/// `<state>/profile/applied.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Applied {
    #[serde(default)]
    pub hash: String,
    #[serde(default)]
    pub version: u64,
    /// Each plugin's state as the profile last set it.
    #[serde(default)]
    pub plugins: BTreeMap<String, bool>,
    #[serde(default)]
    pub scripts: BTreeMap<String, ScriptRecord>,
    /// The hash of each managed file as the runner wrote it (crate::managed).
    #[serde(default)]
    pub managed: BTreeMap<String, String>,
}

pub fn load_applied(state_dir: &Path) -> Applied {
    std::fs::read(dir(state_dir).join("applied.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_applied(state_dir: &Path, a: &Applied) {
    if let Ok(b) = serde_json::to_vec_pretty(a) {
        if let Err(e) = crate::config::write_private(&dir(state_dir).join("applied.json"), &b) {
            log!("profile: applied.json: {e}");
        }
    }
}

/// The last `profile` frame's fields (`t` aside), as web sent them.
pub fn load_held(state_dir: &Path) -> Option<(Profile, Value)> {
    let b = std::fs::read(dir(state_dir).join("held.json")).ok()?;
    let v: Value = serde_json::from_slice(&b).ok()?;
    Some((parse_profile(&v)?, v))
}

pub fn save_held(state_dir: &Path, fields: &Value) {
    if let Ok(b) = serde_json::to_vec(fields) {
        if let Err(e) = crate::config::write_private(&dir(state_dir).join("held.json"), &b) {
            log!("profile: held.json: {e}");
        }
    }
}

/// `sha256(body ‖ shell ‖ the versions of the secrets it names)` (§7.2): an
/// `on_change` script runs again when this differs from its last success.
pub fn script_input(s: &Script, secrets: &BTreeMap<String, u64>) -> String {
    let mut h = Sha256::new();
    h.update(s.body.as_bytes());
    h.update([0]);
    h.update(s.shell.as_bytes());
    for n in &s.secrets {
        h.update([0]);
        h.update(n.as_bytes());
        h.update(b"=");
        h.update(secrets.get(n).copied().unwrap_or(0).to_string().as_bytes());
    }
    hex::encode(h.finalize())
}

/// Does this script run in this pass? `start`: the first pass since the
/// runner started. `force`: asked to apply again (a failed script retries).
/// A run that failed is not retried for the same input until the runner
/// restarts, the input changes or an apply is forced: a push of the same
/// hash must not run anything again.
pub fn script_due(run: ScriptRun, rec: Option<&ScriptRecord>, input: &str, start: bool, force: bool) -> bool {
    let ok_same = rec.and_then(|r| r.ok_input.as_deref()) == Some(input);
    let tried_same = rec.and_then(|r| r.tried_input.as_deref()) == Some(input);
    let retry = !tried_same || start || force;
    match run {
        ScriptRun::Once => rec.and_then(|r| r.ok_input.as_ref()).is_none() && retry,
        ScriptRun::OnChange => !ok_same && retry,
        ScriptRun::EveryStart => start || (!ok_same && retry),
    }
}

/// The env layer a profile makes, and one step per entry: `changed` when it
/// differs from `before`. A secret reference is not in the layer (values
/// never reach shell-init.sh): `ok` when web has a secret of that name for
/// the machine, `skipped` when not.
pub fn env_layer(p: &Profile, before: &ProfileEnv) -> (ProfileEnv, Vec<Step>) {
    let mut out = ProfileEnv::default();
    let mut steps = vec![];
    for (name, e) in &p.env {
        let key = format!("env.{name}");
        match e {
            EnvEntry::Value { value } => {
                let locked = p.is_locked(&key);
                let was = if locked {
                    before.over.get(name)
                } else {
                    before.under.get(name)
                };
                let r = if was == Some(value) {
                    StepResult::Ok
                } else {
                    StepResult::Changed
                };
                if locked {
                    out.over.insert(name.clone(), value.clone());
                } else {
                    out.under.insert(name.clone(), value.clone());
                }
                steps.push(Step::new(key, r));
            }
            EnvEntry::Secret { secret, .. } => steps.push(if p.secrets.get(secret).copied().unwrap_or(0) > 0 {
                Step::new(key, StepResult::Ok)
            } else {
                Step::new(key, StepResult::Skipped).because(no_secret(secret))
            }),
        }
    }
    // A name the profile no longer sets was removed: say so.
    for name in before.under.keys().chain(before.over.keys()) {
        if !out.under.contains_key(name) && !out.over.contains_key(name) && !p.env.contains_key(name) {
            steps.push(Step::new(format!("env.{name}"), StepResult::Changed));
        }
    }
    (out, steps)
}

/// What a plugin step should do: Some(on) = set it, None = leave it.
/// Set when the profile's value changed since it last applied (or it never
/// did), or the entry is locked; an unlocked plugin the user toggled here
/// keeps the user's choice until the profile changes (drift is reported by
/// the status item, not repaired).
pub fn plugin_wanted(id: &str, on: bool, p: &Profile, applied: &Applied, current: bool) -> Option<bool> {
    let locked = p.is_locked(&format!("plugins.{id}"));
    let changed = applied.plugins.get(id) != Some(&on);
    (current != on && (changed || locked)).then_some(on)
}

/// A script's secret values: they go into its process env and nowhere else,
/// and are zeroized when dropped. Debug never shows them.
#[derive(Default)]
pub struct SecretEnv(pub crate::secrets::delivery::Values);

impl std::fmt::Debug for SecretEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(self.0.iter().map(|(n, _)| format!("{n}=••••")))
            .finish()
    }
}

/// The answer to a script's `secret_req`, awaited off the daemon's loop.
pub type SecretAnswer = tokio::sync::oneshot::Receiver<Result<crate::secrets::delivery::Values, crate::api::ApiErr>>;

/// One script to run, with everything it needs off the daemon's loop.
#[derive(Debug)]
pub struct ScriptJob {
    pub id: String,
    pub input: String,
    pub shell: String,
    pub body: String,
    pub timeout: Duration,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    /// Its secrets, still on their way from web (None: it names none).
    pub secrets: Option<SecretAnswer>,
    /// Its secrets, once they arrived.
    pub secret_env: SecretEnv,
}

/// How a script run ended. `log`: its stdout and stderr, cut at [`MAX_LOG`],
/// not yet masked (the daemon masks it).
#[derive(Debug, Clone)]
pub struct ScriptOutcome {
    pub id: String,
    pub input: String,
    pub exit: Option<i32>,
    pub ms: u64,
    pub error: Option<String>,
    pub log: Vec<u8>,
    /// It did not run: its secrets are unavailable now (offline, or the
    /// policy that allows them has not arrived). Not recorded as a run: it
    /// is due again at the next pass.
    pub skipped: bool,
    /// When it started (ms since the epoch), for the run's `profile_log`.
    pub started_at: u64,
}

impl ScriptOutcome {
    pub fn ok(&self) -> bool {
        self.error.is_none() && self.exit == Some(0)
    }

    fn not_run(job: &ScriptJob, skipped: bool, why: String) -> ScriptOutcome {
        ScriptOutcome {
            id: job.id.clone(),
            input: job.input.clone(),
            exit: None,
            ms: 0,
            error: Some(why),
            log: vec![],
            skipped,
            started_at: crate::util::now_ms(),
        }
    }
}

/// Wait for a script's secrets, then run it. Secrets that cannot be had now
/// (offline, not allowed yet) skip it; any other refusal fails it.
pub async fn run_with_secrets(mut job: ScriptJob) -> ScriptOutcome {
    if let Some(rx) = job.secrets.take() {
        match tokio::time::timeout(SECRET_WAIT, rx).await {
            Ok(Ok(Ok(vals))) => job.secret_env = SecretEnv(vals),
            Ok(Ok(Err(e))) => {
                let skip = matches!(e.code.as_str(), "offline" | "not_allowed" | "timeout");
                let why = if e.code == "offline" {
                    "secret unavailable offline".to_string()
                } else {
                    format!("its secrets: {}", e.message)
                };
                return ScriptOutcome::not_run(&job, skip, why);
            }
            _ => return ScriptOutcome::not_run(&job, true, "its secrets did not arrive in time".into()),
        }
    }
    run_script(job).await
}

fn find_shell(name: &str) -> PathBuf {
    if let Some(p) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&p) {
            let c = d.join(name);
            if c.is_file() {
                return c;
            }
        }
    }
    for d in ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
        let c = Path::new(d).join(name);
        if c.is_file() {
            return c;
        }
    }
    PathBuf::from(name)
}

/// Run one script: its body written to a 0600 file in its own work folder
/// (never argv, which other users can read), its shell given that file, a
/// fresh process group killed whole at the timeout.
#[cfg(unix)]
pub async fn run_script(mut job: ScriptJob) -> ScriptOutcome {
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt;
    let t0 = Instant::now();
    let mut out = ScriptOutcome {
        id: job.id.clone(),
        input: job.input.clone(),
        exit: None,
        ms: 0,
        error: None,
        log: vec![],
        skipped: false,
        started_at: crate::util::now_ms(),
    };
    // Its own name: a drift `check` may run in the same folder as a script.
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let file = job.cwd.join(format!(".tmuxedo-setup-script-{n}"));
    if let Err(e) = std::fs::create_dir_all(&job.cwd)
        .map_err(|e| e.to_string())
        .and_then(|_| crate::config::write_private(&file, job.body.as_bytes()))
    {
        out.error = Some(format!("could not write the script: {e}"));
        return out;
    }
    let mut cmd = tokio::process::Command::new(find_shell(&job.shell));
    cmd.arg(&file)
        .current_dir(&job.cwd)
        .env_clear()
        .envs(&job.env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    // Its secrets: this process's env only (never argv, the body file or a log).
    {
        use std::os::unix::ffi::OsStrExt;
        for (n, v) in &job.secret_env.0 {
            cmd.env(n, std::ffi::OsStr::from_bytes(v));
        }
    }
    let spawned = cmd.spawn();
    // The values are not needed after the spawn: drop (and zeroize) our copy now.
    drop(cmd);
    drop(std::mem::take(&mut job.secret_env));
    let mut child = match spawned {
        Ok(c) => c,
        Err(e) => {
            out.error = Some(format!("could not start {}: {e}", job.shell));
            return out;
        }
    };
    let pid = child.id();
    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut drains = vec![];
    let readers: Vec<Box<dyn tokio::io::AsyncRead + Unpin + Send>> = [
        child
            .stdout
            .take()
            .map(|r| Box::new(r) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
        child
            .stderr
            .take()
            .map(|r| Box::new(r) as Box<dyn tokio::io::AsyncRead + Unpin + Send>),
    ]
    .into_iter()
    .flatten()
    .collect();
    for mut r in readers {
        let (buf, cut) = (buf.clone(), cut.clone());
        drains.push(tokio::spawn(async move {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = r.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let mut b = buf.lock().unwrap();
                let room = MAX_LOG.saturating_sub(b.len());
                b.extend_from_slice(&chunk[..n.min(room)]);
                if n > room {
                    cut.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }));
    }
    match tokio::time::timeout(job.timeout, child.wait()).await {
        Ok(Ok(st)) => out.exit = st.code(),
        Ok(Err(e)) => out.error = Some(format!("waiting for the script: {e}")),
        Err(_) => {
            if let Some(pid) = pid {
                // SAFETY: killpg on the group this child leads (process_group(0)).
                unsafe { libc::killpg(pid as libc::pid_t, libc::SIGKILL) };
            }
            let _ = child.wait().await;
            out.error = Some(format!("timed out after {} s", job.timeout.as_secs()));
        }
    }
    for d in drains {
        let abort = d.abort_handle();
        if tokio::time::timeout(DRAIN_GRACE, d).await.is_err() {
            abort.abort();
        }
    }
    out.log = std::mem::take(&mut *buf.lock().unwrap());
    if cut.load(std::sync::atomic::Ordering::Relaxed) {
        out.log.extend_from_slice(b"\n[tmuxedo: output cut at 64 KiB]\n");
    }
    let _ = std::fs::remove_file(&file);
    out.ms = t0.elapsed().as_millis() as u64;
    if out.error.is_none() && out.exit != Some(0) {
        out.error = Some(match out.exit {
            Some(c) => format!("exited with {c}"),
            None => "ended by a signal".into(),
        });
    }
    out
}

#[cfg(not(unix))]
pub async fn run_script(job: ScriptJob) -> ScriptOutcome {
    ScriptOutcome {
        id: job.id,
        input: job.input,
        exit: None,
        ms: 0,
        error: Some("setup scripts do not run on Windows yet".into()),
        log: vec![],
        skipped: false,
        started_at: crate::util::now_ms(),
    }
}

/// The reconcile state the daemon holds.
#[derive(Debug, Default)]
pub struct ProfileRt {
    pub held: Option<Profile>,
    pub applied: Applied,
    /// The start pass has run (later passes are not `start`).
    pub started: bool,
    /// A pass is waiting for its scripts.
    pub running: Option<Pass>,
    /// Another pass was asked for while one ran: (start, force).
    pub again: Option<(bool, bool)>,
    /// The last status frame, for a gateway that connects later.
    pub last_status: Option<Value>,
    /// A script was skipped for its secrets: pass again when the secrets
    /// policy changes (Some(start): whether that was the start pass).
    pub secret_retry: Option<bool>,
    /// The last finished pass: its hash, state and steps (a drift report reuses them).
    pub last_pass: Option<(String, State, Vec<Step>)>,
    /// What the last drift check found (crate::profile_status).
    pub drift: Vec<tmuxedo_protocol::profiles::Drift>,
    /// When the last drift check started; None: check at the next slow tick.
    pub drift_checked: Option<Instant>,
    /// A drift check is running off the loop.
    pub drift_running: bool,
    /// When drifted locked entries were last put back (once per drift interval).
    pub locked_repaired: Option<Instant>,
    /// CLIs whose hand-edited managed file a pass put back, not yet reported.
    pub edited: std::collections::BTreeSet<&'static str>,
    /// Entries the next pass puts back to the profile even when unlocked (repair).
    pub repair: std::collections::BTreeSet<String>,
}

/// A pass in flight: the steps so far and the scripts still to report.
#[derive(Debug)]
pub struct Pass {
    pub hash: String,
    pub version: u64,
    pub steps: Vec<Step>,
    pub left: usize,
    /// The runner's start pass (`every_start` scripts ran).
    pub start: bool,
}

impl crate::daemon::Daemon {
    /// At start: the held profile, applied as a start pass (offline too).
    pub(crate) async fn profile_boot(&mut self) {
        self.profile.applied = load_applied(&self.opts.state_dir);
        crate::managed::ensure_placeholders(&self.opts.state_dir, |cli| {
            crate::managed::enforced(&self.opts.state_dir, cli)
        });
        if let Some((p, _)) = load_held(&self.opts.state_dir) {
            log!("profile: holding {} (version {})", &p.hash[..12], p.version);
            self.profile.held = Some(p);
            self.profile_pass(true, false).await;
        }
        self.profile.started = true;
    }

    /// A `profile` frame from web.
    pub(crate) async fn on_profile_frame(&mut self, fields: serde_json::Map<String, Value>) {
        let raw = Value::Object(fields);
        let Some(p) = parse_profile(&raw) else {
            log!("profile: refused a frame this runner cannot read");
            return;
        };
        if let Some(h) = &self.profile.held {
            if p.version < h.version {
                log!("profile: ignored version {} (holding {})", p.version, h.version);
                return;
            }
        }
        save_held(&self.opts.state_dir, &raw);
        self.profile.held = Some(p);
        self.profile_pass(false, false).await;
    }

    /// The model a new chat of `plugin` starts on when its starter names none
    /// (design §11). An agent with no model flag keeps its CLI's own.
    pub(crate) fn profile_model(&self, plugin: &str, c: &crate::plugin::manifest::ChatSection) -> Option<String> {
        if c.model_flag.is_empty() {
            return None;
        }
        default_model(self.profile.held.as_ref()?, plugin).map(str::to_owned)
    }

    /// The gateway (re)connected: say where the machine stands.
    pub(crate) async fn profile_welcomed(&mut self) {
        if let Some(s) = self.profile.last_status.clone() {
            self.send_msg(tokio_tungstenite::tungstenite::Message::Text(s.to_string().into()))
                .await;
        }
    }

    pub(crate) async fn profile_status(&mut self, hash: &str, state: State, steps: &[Step]) {
        if state != State::Applying && state != State::Drift {
            self.profile.last_pass = Some((hash.to_string(), state, steps.to_vec()));
            // A pass just ended: look for drift at the next slow tick, not in 10 minutes.
            self.profile.drift_checked = None;
            self.profile.drift.clear();
        }
        let drift = if state == State::Drift {
            self.profile.drift.clone()
        } else {
            vec![]
        };
        let mut f = tmuxedo_protocol::profiles::status_frame_drift(hash, state, steps, &drift, crate::util::now_ms());
        if let Some(t) = self.telemetry_status() {
            f["telemetry"] = t;
        }
        self.profile.last_status = Some(f.clone());
        if self.gateway_ready() {
            self.send_msg(tokio_tungstenite::tungstenite::Message::Text(f.to_string().into()))
                .await;
        }
    }

    /// One reconcile pass over the held profile.
    pub(crate) async fn profile_pass(&mut self, start: bool, force: bool) {
        if self.profile.running.is_some() {
            let (s, f) = self.profile.again.unwrap_or((false, false));
            self.profile.again = Some((s || start, f || force));
            return;
        }
        let Some(p) = self.profile.held.clone() else { return };
        self.profile.secret_retry = None;
        self.profile_status(&p.hash, State::Applying, &[]).await;
        let mut steps = vec![];

        // 1. Plugins.
        for (id, &on) in &p.plugins {
            let key = format!("plugins.{id}");
            let t0 = Instant::now();
            if self.plugins.loaded(id).is_none() {
                steps.push(Step::new(key, StepResult::Skipped).because(format!("no plugin {id} on this machine")));
                continue;
            }
            let current = self.plugins.enabled(id);
            let repair = self.profile.repair.remove(&key) && current != on;
            let wanted = if repair {
                Some(on)
            } else {
                plugin_wanted(id, on, &p, &self.profile.applied, current)
            };
            let mut step = match wanted {
                None => Step::new(key, StepResult::Ok),
                Some(on) => match self.plugin_set_enabled(id, on).await {
                    Ok(()) => Step::new(key, StepResult::Changed),
                    Err(e) => Step::new(key, StepResult::Failed).because(e),
                },
            };
            step.ms = t0.elapsed().as_millis() as u64;
            steps.push(step);
        }
        self.profile.applied.plugins = p.plugins.clone();

        // 2. Env: a layer under web's shell env (locked entries over it).
        let (layer, env_steps) = env_layer(&p, &self.launch.profile_env);
        steps.extend(env_steps);
        if layer != self.launch.profile_env {
            self.profile_set_env(layer);
        }

        // 2b. Managed settings per CLI (crate::managed): the locked entries,
        // enforced where the system path links to the runner's copy.
        let (managed_steps, edited) = crate::managed::apply(
            &self.opts.state_dir,
            &p,
            |cli| crate::managed::enforced(&self.opts.state_dir, cli),
            &mut self.profile.applied.managed,
        );
        steps.extend(managed_steps);
        self.profile.edited.extend(edited.iter().map(|c| c.id()));

        // 2c. Telemetry: the OTLP relay's collector and headers.
        if let Some(step) = self.telemetry_step(&p) {
            steps.push(step);
        }

        // 3. Scripts, in document order, off the loop.
        let mut jobs = vec![];
        let env = self.profile_script_env(&p.hash);
        for s in &p.scripts {
            let key = format!("scripts.{}", s.id);
            if let Some(n) = s.secrets.iter().find(|n| p.secrets.get(*n).copied().unwrap_or(0) == 0) {
                steps.push(Step::new(key, StepResult::Skipped).because(no_secret(n)));
                continue;
            }
            let input = script_input(s, &p.secrets);
            let repair = self.profile.repair.remove(&key);
            if !repair && !script_due(s.run, self.profile.applied.scripts.get(&s.id), &input, start, force) {
                let rec = self.profile.applied.scripts.get(&s.id);
                let failed = rec.is_some_and(|r| r.ok_input.as_deref() != Some(&input) && s.run != ScriptRun::Once);
                steps.push(if failed {
                    Step::new(key, StepResult::Failed).because("failed on its last run; it runs again when it changes, at the next start, or when applied again")
                } else {
                    Step::new(key, StepResult::Ok)
                });
                continue;
            }
            // Its secrets, for it alone: asked now, awaited by the job.
            let secrets = (!s.secrets.is_empty()).then(|| {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let purpose = crate::secrets::delivery::Purpose {
                    kind: "script".into(),
                    script_id: Some(s.id.clone()),
                    profile_hash: Some(p.hash.clone()),
                    ..Default::default()
                };
                self.secret_want(
                    s.secrets.clone(),
                    purpose,
                    Box::new(move |_, r| {
                        let _ = tx.send(r);
                    }),
                );
                rx
            });
            jobs.push(ScriptJob {
                id: s.id.clone(),
                input,
                shell: s.shell.clone(),
                body: s.body.clone(),
                timeout: Duration::from_secs(s.timeout_sec),
                cwd: dir(&self.opts.state_dir).join("work").join(&s.id),
                env: env.clone(),
                secrets,
                secret_env: SecretEnv::default(),
            });
        }
        // A repair asked for an entry this profile no longer has: nothing to put back.
        self.profile.repair.clear();
        // Records of scripts the profile no longer has are forgotten (a re-added `once` runs again).
        let ids: std::collections::BTreeSet<&str> = p.scripts.iter().map(|s| s.id.as_str()).collect();
        self.profile.applied.scripts.retain(|id, _| ids.contains(id.as_str()));
        self.profile.applied.hash = p.hash.clone();
        self.profile.applied.version = p.version;
        save_applied(&self.opts.state_dir, &self.profile.applied);

        if jobs.is_empty() {
            let state = State::of(&steps);
            log!("profile: {} {:?} ({} steps)", &p.hash[..12], state, steps.len());
            self.profile_status(&p.hash, state, &steps).await;
            return;
        }
        self.profile.running = Some(Pass {
            hash: p.hash.clone(),
            version: p.version,
            steps,
            left: jobs.len(),
            start,
        });
        let tx = self.internal_tx.clone();
        let hash = p.hash.clone();
        tokio::spawn(async move {
            for job in jobs {
                log!("profile: running script {}", job.id);
                let outcome = run_with_secrets(job).await;
                if tx
                    .send(crate::daemon::Internal::ProfileScript {
                        hash: hash.clone(),
                        outcome,
                    })
                    .is_err()
                {
                    return;
                }
            }
        });
    }

    /// A script finished (crate::daemon::Internal::ProfileScript).
    pub(crate) async fn profile_script_done(&mut self, hash: String, o: ScriptOutcome) {
        if o.skipped {
            // Not a run: nothing recorded, so it is due again once its secrets can be had.
            log!("profile: script {} skipped: {}", o.id, o.error.as_deref().unwrap_or(""));
            let start = self.profile.running.as_ref().is_some_and(|r| r.start);
            self.profile.secret_retry = Some(self.profile.secret_retry.unwrap_or(false) || start);
            if let Some(pass) = self.profile.running.as_mut().filter(|r| r.hash == hash) {
                pass.steps.push(
                    Step::new(format!("scripts.{}", o.id), StepResult::Skipped)
                        .because(o.error.clone().unwrap_or_default()),
                );
                pass.left -= 1;
                if pass.left == 0 {
                    self.profile_pass_finished().await;
                }
            }
            return;
        }
        let masked = self.secrets.set().mask_str(&String::from_utf8_lossy(&o.log));
        let logs = dir(&self.opts.state_dir).join("logs");
        if let Err(e) = crate::config::write_private(&logs.join(format!("{}.log", o.id)), masked.as_bytes()) {
            log!("profile: script log: {e}");
        }
        self.profile_send_log(&hash, &o, &masked).await;
        let rec = self.profile.applied.scripts.entry(o.id.clone()).or_default();
        rec.tried_input = Some(o.input.clone());
        rec.exit = o.exit;
        rec.at = crate::util::now_ms();
        if o.ok() {
            rec.ok_input = Some(o.input.clone());
        }
        save_applied(&self.opts.state_dir, &self.profile.applied);
        log!("profile: script {} {}", o.id, o.error.as_deref().unwrap_or("ok"));
        let Some(pass) = self.profile.running.as_mut().filter(|r| r.hash == hash) else {
            return;
        };
        let mut step = Step::new(
            format!("scripts.{}", o.id),
            if o.ok() {
                StepResult::Changed
            } else {
                StepResult::Failed
            },
        );
        step.ms = o.ms;
        if let Some(e) = &o.error {
            step = step.because(e.clone());
        }
        pass.steps.push(step);
        pass.left -= 1;
        if pass.left > 0 {
            return;
        }
        self.profile_pass_finished().await;
    }

    /// The secrets policy changed: a script skipped for its secrets may run now.
    pub(crate) async fn profile_secrets_changed(&mut self) {
        self.telemetry_policy_changed();
        if let Some(start) = self.profile.secret_retry.take() {
            log!("profile: secrets policy changed; passing again for skipped scripts");
            self.profile_pass(start, false).await;
        }
    }

    /// The pass's last script reported: say where the machine stands.
    async fn profile_pass_finished(&mut self) {
        let Some(pass) = self.profile.running.take() else {
            return;
        };
        // Steps in document order: plugins, env, then scripts as the profile lists them.
        let order: Vec<String> = self
            .profile
            .held
            .as_ref()
            .map(|p| p.scripts.iter().map(|s| format!("scripts.{}", s.id)).collect())
            .unwrap_or_default();
        let mut steps = pass.steps;
        steps.sort_by_key(|s| order.iter().position(|k| *k == s.entry).map_or(0, |i| i + 1));
        let state = State::of(&steps);
        log!(
            "profile: {} {:?} ({} steps, version {})",
            &pass.hash[..12],
            state,
            steps.len(),
            pass.version
        );
        self.profile_status(&pass.hash, state, &steps).await;
        if let Some((start, force)) = self.profile.again.take() {
            Box::pin(self.profile_pass(start, force)).await;
        }
    }

    /// The held profile's env secret refs for `t` (none without a profile).
    pub(crate) fn profile_secret_refs(&self, t: RefTarget) -> Vec<(String, String, bool)> {
        self.profile
            .held
            .as_ref()
            .map(|p| secret_refs(p, t))
            .unwrap_or_default()
    }

    /// A script's environment: the runner's own, the profile's env, and who it runs for.
    /// No secret values: a script's own come in [`ScriptJob::secret_env`].
    fn profile_script_env(&self, hash: &str) -> BTreeMap<String, String> {
        let mut env: BTreeMap<String, String> = std::env::vars()
            .filter(|(k, _)| !k.starts_with("TMUXEDO_TOKEN"))
            .collect();
        env.extend(self.launch.effective_shell().env);
        env.insert("TMUXEDO_PROFILE_HASH".into(), hash.into());
        env.insert("HOME".into(), self.opts.home.clone());
        env
    }

    /// The profile's env layer changed: new panes and chats get it at once
    /// (shell-init.sh is rewritten); open shells with `tmuxedo reload-shell`.
    fn profile_set_env(&mut self, layer: ProfileEnv) {
        let mut next = self.launch.clone();
        next.profile_env = layer;
        let shell = next.effective_shell();
        let hook = (!next.projects.is_empty()).then(|| self.opts.hook_exe.display().to_string());
        if let Err(e) =
            crate::launch_config::write_shell_files_with(&self.opts.home, &self.opts.state_dir, &shell, hook.as_deref())
        {
            log!("profile: shell files: {e}");
        }
        if let Ok(b) = serde_json::to_vec_pretty(&next) {
            let _ = crate::config::write_private(&self.opts.state_dir.join("config.json"), &b);
        }
        self.launch = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const H: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    fn profile(doc: Value, locked: &[&str]) -> Profile {
        parse_profile(&json!({"v": 1, "hash": H, "version": 1, "doc": doc, "locked": locked})).unwrap()
    }

    fn rec(ok: Option<&str>, tried: Option<&str>) -> ScriptRecord {
        ScriptRecord {
            ok_input: ok.map(Into::into),
            tried_input: tried.map(Into::into),
            exit: None,
            at: 0,
        }
    }

    #[test]
    fn scripts_run_by_mode_proof_setup_profiles_reconcile() {
        use ScriptRun::*;
        // Never run: every mode runs.
        for m in [Once, OnChange, EveryStart] {
            assert!(script_due(m, None, "a", false, false), "{m:?}");
        }
        let done = rec(Some("a"), Some("a"));
        // Same input, succeeded: a repeat push is a no-op, except every_start at start.
        assert!(!script_due(Once, Some(&done), "a", false, false));
        assert!(!script_due(OnChange, Some(&done), "a", false, false));
        assert!(!script_due(EveryStart, Some(&done), "a", false, false));
        assert!(!script_due(OnChange, Some(&done), "a", true, false));
        assert!(script_due(EveryStart, Some(&done), "a", true, false));
        // A change: on_change and every_start run, once never again.
        assert!(script_due(OnChange, Some(&done), "b", false, false));
        assert!(script_due(EveryStart, Some(&done), "b", false, false));
        assert!(!script_due(Once, Some(&done), "b", false, false));
        // Failed on this input: not again for the same push; again at start, on force, on a change.
        let failed = rec(None, Some("a"));
        assert!(!script_due(OnChange, Some(&failed), "a", false, false));
        assert!(script_due(OnChange, Some(&failed), "a", true, false));
        assert!(script_due(OnChange, Some(&failed), "a", false, true));
        assert!(script_due(OnChange, Some(&failed), "b", false, false));
        assert!(!script_due(Once, Some(&failed), "a", false, false));
        assert!(script_due(Once, Some(&failed), "a", true, false));
    }

    #[test]
    fn script_input_follows_body_shell_and_secret_versions() {
        let p = profile(
            json!({"v": 1, "scripts": [{"id": "s", "name": "S", "run": "on_change", "shell": "bash", "body": "echo hi", "secrets": ["K"], "timeoutSec": 5}]}),
            &[],
        );
        let s = &p.scripts[0];
        let v1 = script_input(s, &BTreeMap::from([("K".to_string(), 1)]));
        assert_eq!(v1, script_input(s, &BTreeMap::from([("K".to_string(), 1)])));
        assert_ne!(v1, script_input(s, &BTreeMap::from([("K".to_string(), 2)])));
        let mut sh = s.clone();
        sh.shell = "sh".into();
        assert_ne!(v1, script_input(&sh, &BTreeMap::from([("K".to_string(), 1)])));
    }

    #[test]
    fn env_layer_puts_locked_over_and_skips_secrets() {
        let p = profile(
            json!({"v": 1, "env": {"A": {"value": "1"}, "B": {"value": "2"}, "T": {"secret": "TOK"}}}),
            &["env.B"],
        );
        let (layer, steps) = env_layer(&p, &ProfileEnv::default());
        assert_eq!(layer.under, BTreeMap::from([("A".into(), "1".into())]));
        assert_eq!(layer.over, BTreeMap::from([("B".into(), "2".into())]));
        let r: Vec<_> = steps.iter().map(|s| (s.entry.as_str(), s.result)).collect();
        assert_eq!(
            r,
            [
                ("env.A", StepResult::Changed),
                ("env.B", StepResult::Changed),
                ("env.T", StepResult::Skipped)
            ]
        );
        // Again with the same layer: nothing changes.
        let (again, steps) = env_layer(&p, &layer);
        assert_eq!(again, layer);
        assert!(steps.iter().all(|s| s.result != StepResult::Changed));
        // A name dropped from the profile is a change.
        let fewer = profile(json!({"v": 1, "env": {"A": {"value": "1"}}}), &[]);
        let (l2, steps) = env_layer(&fewer, &layer);
        assert!(l2.over.is_empty());
        assert!(steps
            .iter()
            .any(|s| s.entry == "env.B" && s.result == StepResult::Changed));
    }

    #[test]
    fn env_secret_refs_are_ok_when_web_has_them_and_go_to_their_targets() {
        let p = parse_profile(
            &json!({"v": 1, "hash": H, "version": 1, "locked": ["env.L"], "secrets": {"TOK": 3, "GONE": 0},
            "doc": {"v": 1, "env": {
                "GITHUB_TOKEN": {"secret": "TOK"},
                "A": {"secret": "TOK", "to": ["agent"]},
                "C": {"secret": "TOK", "to": ["agent:claude", "pane"]},
                "L": {"secret": "TOK", "to": ["pane"]},
                "G": {"secret": "GONE"}}}}),
        )
        .unwrap();
        let (layer, steps) = env_layer(&p, &ProfileEnv::default());
        // Never in the layer (shell-init.sh): spawn time only.
        assert!(layer.under.is_empty() && layer.over.is_empty());
        let r: BTreeMap<_, _> = steps.iter().map(|s| (s.entry.as_str(), s.result)).collect();
        assert_eq!(r["env.GITHUB_TOKEN"], StepResult::Ok);
        assert_eq!(r["env.G"], StepResult::Skipped);
        let names = |t| {
            secret_refs(&p, t)
                .into_iter()
                .map(|(e, s, l)| format!("{e}={s}{}", if l { "!" } else { "" }))
                .collect::<Vec<_>>()
        };
        // Default `to` is pane; the env name is the key, not the secret's.
        assert_eq!(
            names(RefTarget::Pane),
            ["C=TOK", "G=GONE", "GITHUB_TOKEN=TOK", "L=TOK!"]
        );
        assert_eq!(names(RefTarget::Agent("claude")), ["A=TOK", "C=TOK"]);
        assert_eq!(names(RefTarget::Agent("codex")), ["A=TOK"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn script_secrets_reach_only_its_own_env_proof_setup_profiles_secret_refs() {
        use zeroize::Zeroizing;
        let tmp = std::env::temp_dir().join(format!("tmuxedo-profile-secret-{}", std::process::id()));
        const VALUE: &str = "s3cr3t-value-0123456789";
        let job = |id: &str, body: &str, secrets: Option<SecretAnswer>| ScriptJob {
            id: id.into(),
            input: "i".into(),
            shell: "sh".into(),
            body: body.into(),
            timeout: Duration::from_secs(10),
            cwd: tmp.join("work").join(id),
            env: BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
            secrets,
            secret_env: SecretEnv::default(),
        };
        // The script that names it gets it in its env…
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(Ok(vec![("K".to_string(), Zeroizing::new(VALUE.as_bytes().to_vec()))]))
            .unwrap();
        // The body never holds the value; it checks at run time whether its own file or argv does.
        let body = r#"echo "k=$K"
if grep -qF "$K" "$0"; then echo IN-FILE; fi
if [ -r /proc/$$/cmdline ] && tr '\0' '\n' < /proc/$$/cmdline | grep -qF "$K"; then echo IN-ARGV; fi"#;
        let j = job("with", body, Some(rx));
        // Debug (logs) never shows a value.
        assert!(!format!("{j:?}").contains(VALUE));
        let o = run_with_secrets(j).await;
        assert!(o.ok(), "{:?} {}", o.error, String::from_utf8_lossy(&o.log));
        let log = String::from_utf8_lossy(&o.log);
        assert!(log.contains(&format!("k={VALUE}")), "{log}");
        // …not in the body file or argv, and the body file is gone afterwards.
        assert!(!log.contains("IN-FILE") && !log.contains("IN-ARGV"), "{log}");
        assert!(!tmp.join("work/with/.tmuxedo-setup-script").exists());
        // …and a script that does not name it does not see it.
        let other = run_with_secrets(job("without", r#"echo "k=${K:-unset}""#, None)).await;
        assert!(String::from_utf8_lossy(&other.log).contains("k=unset"));
        // Offline: skipped (due again later), not a failed run.
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(Err(crate::api::err("offline", "machine offline"))).unwrap();
        let off = run_with_secrets(job("off", "echo ran", Some(rx))).await;
        assert!(off.skipped && off.log.is_empty(), "{off:?}");
        assert_eq!(off.error.as_deref(), Some("secret unavailable offline"));
        // Refused by web for another reason: a failure, still not run.
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(Err(crate::api::err("secret_unavailable", "K: no such secret")))
            .unwrap();
        let bad = run_with_secrets(job("bad", "echo ran", Some(rx))).await;
        assert!(!bad.skipped && !bad.ok() && bad.log.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn effective_shell_layers() {
        let mut l = crate::launch_config::LaunchConfig::default();
        l.shell.env.insert("A".into(), "web".into());
        l.shell.env.insert("B".into(), "web".into());
        l.profile_env.under.insert("A".into(), "profile".into());
        l.profile_env.under.insert("C".into(), "profile".into());
        l.profile_env.over.insert("B".into(), "locked".into());
        let e = l.effective_shell().env;
        assert_eq!(e["A"], "web");
        assert_eq!(e["B"], "locked");
        assert_eq!(e["C"], "profile");
        assert!(l.env_locked("B") && !l.env_locked("A"));
    }

    #[test]
    fn plugins_follow_profile_changes_and_locks_only() {
        let p = profile(
            json!({"v": 1, "plugins": {"claude": {"enabled": true}, "codex": {"enabled": false}}}),
            &["plugins.codex"],
        );
        let mut applied = Applied::default();
        // First apply: set what differs.
        assert_eq!(plugin_wanted("claude", true, &p, &applied, false), Some(true));
        assert_eq!(plugin_wanted("claude", true, &p, &applied, true), None);
        applied.plugins.insert("claude".into(), true);
        applied.plugins.insert("codex".into(), false);
        // The user turned claude off here; the profile did not change: left alone.
        assert_eq!(plugin_wanted("claude", true, &p, &applied, false), None);
        // codex is locked: put back.
        assert_eq!(plugin_wanted("codex", false, &p, &applied, true), Some(false));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_script_captures_exit_output_and_timeout() {
        let tmp = std::env::temp_dir().join(format!("tmuxedo-profile-test-{}", std::process::id()));
        let job = |body: &str, secs| ScriptJob {
            id: "t".into(),
            input: "i".into(),
            shell: "sh".into(),
            body: body.into(),
            timeout: Duration::from_secs(secs),
            cwd: tmp.join("work"),
            env: BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into()), ("X".into(), "42".into())]),
            secrets: None,
            secret_env: SecretEnv::default(),
        };
        let ok = run_script(job("echo out $X; echo err >&2; pwd", 10)).await;
        assert!(ok.ok(), "{:?}", ok.error);
        let log = String::from_utf8_lossy(&ok.log);
        assert!(
            log.contains("out 42") && log.contains("err") && log.contains("work"),
            "{log}"
        );
        let bad = run_script(job("exit 3", 10)).await;
        assert_eq!(bad.exit, Some(3));
        assert!(!bad.ok());
        let slow = run_script(job("sleep 30 & sleep 30", 1)).await;
        assert!(
            slow.error.as_deref().unwrap_or("").contains("timed out"),
            "{:?}",
            slow.error
        );
        assert!(slow.ms < 10_000);
        // A process left in the background does not hold the run open.
        let bg = run_script(job("(sleep 30 &) ; echo done", 10)).await;
        assert!(bg.ok() && bg.ms < 10_000, "{:?} {}", bg.error, bg.ms);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
