//! The runner's ssh-agent (docs/design/secrets-and-env.md §6a): the agent
//! can *use* a key but never *read* it. No key files in `~/.ssh`: panes
//! whose scope binds a key get `SSH_AUTH_SOCK` pointing at this agent.
//!
//! - **Keys** come from the policy web sends (`secrets.policy.ssh`): a
//!   `machine` key was generated on this machine (Secure Enclave through the
//!   Mac app when it is there, else in the TPM on Linux when there is one
//!   (`super::tpm`), else sealed on disk to the runner's own key);
//!   a `vault` key is fetched sealed (`secret_req` kind `ssh`) and held in
//!   memory for its lifetime (default 15 minutes), its material added to the
//!   mask set.
//! - **Who**: the caller's pane (`SO_PEERCRED` → session) must be in the
//!   key's scope (all machines, this machine, or a project) and, when the key
//!   names agents, run one of them.
//! - **Where**: a key with destinations signs a login only after a verified
//!   `session-bind@openssh.com` whose host key `known_hosts` lists for one of
//!   them, for the very session being signed, and never for a forwarded
//!   agent. Commit signing (`SSHSIG`) only when the key allows it.
//! - **Confirm each use**: a durable `ssh_confirm` event (push) and the
//!   signature waits for a `decision` with its prompt id; deny or 60 s
//!   without an answer refuses. Adding, removing and locking keys from a
//!   pane are refused.
//! - **Tasks** (headless-tasks.md, `task.start` `ssh_keys`): a command
//!   task's pane is offered the keys granted to that task and nothing else,
//!   only while it runs. A key loaded for a task is held for that task alone
//!   (fetched with its task id, so web checks the task) and dropped, with any
//!   confirmation still waiting, when the task ends.

use super::sshwire::{self as w, Bind, PrivateKey, Reader};
use crate::daemon::Daemon;
use crate::platform::LocalStream;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub const CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);

/// The confirmation wait: [`CONFIRM_TIMEOUT`], or `TMUXEDO_SSH_CONFIRM_TIMEOUT_MS` (tests).
pub fn confirm_timeout() -> Duration {
    tmuxedo_holder::env_var("SSH_CONFIRM_TIMEOUT_MS")
        .and_then(|v| v.parse().ok())
        .map(Duration::from_millis)
        .unwrap_or(CONFIRM_TIMEOUT)
}
pub const DEFAULT_LIFETIME: Duration = Duration::from_secs(15 * 60);

/// Where an app-held key lives, as web stores it, from what the app's
/// `ssh_create` said: the Mac app answers `secure_enclave` or `software`
/// (its Keychain), the Windows app `tpm` or `windows_software` (its key
/// storage provider).
pub fn app_hardware(said: Option<&str>) -> &'static str {
    match said {
        Some("tpm") => "tpm",
        Some("windows_software") => "windows_ksp",
        Some("software") => "mac_keychain",
        _ => "secure_enclave",
    }
}

/// A key the app holds: signatures go over the signer, never from a file.
pub fn app_held(hardware: Option<&str>) -> bool {
    matches!(
        hardware,
        Some("secure_enclave" | "mac_keychain" | "tpm" | "windows_ksp")
    )
}

/// A key id as web makes them (and `task.start` `ssh_keys` names them).
pub fn valid_key_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

pub fn socket_path(runner_socket: &Path) -> PathBuf {
    crate::platform::sibling_endpoint(
        runner_socket,
        "ssh-agent.sock",
        crate::platform::pipe::Endpoint::SshAgent,
    )
}

/// One key as the policy describes it (never private material).
#[derive(Debug, Clone, PartialEq)]
pub struct KeySpec {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub blob: Vec<u8>,
    pub line: String,
    pub destinations: Vec<String>,
    pub confirm: String,
    pub lifetime: Option<Duration>,
    pub scope: String,
    pub scope_ref: String,
    pub plugins: Vec<String>,
    pub signing: bool,
    pub hardware: Option<String>,
}

impl KeySpec {
    pub fn parse(v: &Value) -> Option<KeySpec> {
        let line = v["publicKey"].as_str()?.to_string();
        let strs = |k: &str| -> Vec<String> {
            v[k].as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        };
        Some(KeySpec {
            id: v["id"].as_str()?.to_string(),
            name: v["name"].as_str().unwrap_or("key").to_string(),
            kind: v["kind"].as_str().unwrap_or("vault").to_string(),
            blob: w::blob_of_line(&line)?,
            line,
            destinations: strs("destinations"),
            confirm: v["confirm"].as_str().unwrap_or("never").to_string(),
            lifetime: v["lifetimeMinutes"].as_u64().map(|m| Duration::from_secs(m * 60)),
            scope: v["scope"].as_str().unwrap_or("user").to_string(),
            scope_ref: v["scopeRef"].as_str().unwrap_or("").to_string(),
            plugins: strs("plugins"),
            signing: v["signing"].as_bool().unwrap_or(false),
            hardware: v["hardware"].as_str().map(String::from),
        })
    }
}

/// A key the agent offers: its public blob and comment.
pub type Identity = (Vec<u8>, String);

/// From the agent socket to the daemon.
pub enum Ask {
    Identities {
        pid: i32,
        /// `None`: the caller is in no pane the daemon knows (yet).
        reply: std::sync::mpsc::Sender<Option<Vec<Identity>>>,
    },
    Sign {
        pid: i32,
        blob: Vec<u8>,
        data: Vec<u8>,
        bind: Option<Bind>,
        reply: std::sync::mpsc::Sender<Option<Vec<u8>>>,
    },
}

struct Loaded {
    key_id: String,
    /// Loaded for this task only (`None`: for people's panes).
    task: Option<String>,
    key: PrivateKey,
    until: Instant,
}

/// Where a loaded key is kept: by key, and by task for a task's own copy.
fn loaded_slot(key_id: &str, task: Option<&str>) -> String {
    match task {
        Some(t) => format!("{key_id}@{t}"),
        None => key_id.to_string(),
    }
}

struct Pending {
    key_id: String,
    pane: String,
    data: Vec<u8>,
    deadline: Instant,
    reply: std::sync::mpsc::Sender<Option<Vec<u8>>>,
}

#[derive(Default)]
pub struct Rt {
    pub keys: Vec<KeySpec>,
    loaded: HashMap<String, Loaded>,
    pending: HashMap<String, Pending>,
    next: u64,
    /// Where machine keys live (sealed to the runner key).
    pub dir: Option<PathBuf>,
}

impl Rt {
    pub fn new(dir: PathBuf) -> Rt {
        Rt {
            dir: Some(dir),
            ..Rt::default()
        }
    }
}

/// The `known_hosts` files OpenSSH reads.
fn known_hosts_text(home: &str) -> String {
    let mut s = std::fs::read_to_string(Path::new(home).join(".ssh/known_hosts")).unwrap_or_default();
    s.push('\n');
    s.push_str(&std::fs::read_to_string("/etc/ssh/ssh_known_hosts").unwrap_or_default());
    s
}

/// May `key` sign `data` (with `bind`)? Err = why not (logged, never sent).
pub fn allowed(key: &KeySpec, data: &[u8], bind: Option<&Bind>, known_hosts: &str) -> Result<String, String> {
    if w::is_sshsig(data) {
        return if key.signing {
            Ok("commit signing".into())
        } else {
            Err("not allowed for signing".into())
        };
    }
    let Some(sid) = w::userauth_session(data) else {
        return Err("not a login or a commit signature".into());
    };
    if bind.is_some_and(|b| b.forwarding) {
        return Err("agent forwarding is refused".into());
    }
    if key.destinations.is_empty() {
        return Ok(bind.map(|_| "a host").unwrap_or("a host").into());
    }
    let Some(b) = bind.filter(|b| b.session_id == sid) else {
        return Err("no verified host for this login (OpenSSH 8.9 or newer binds sessions)".into());
    };
    for d in &key.destinations {
        let (keys, revoked) = w::known_keys(known_hosts, d);
        if revoked.contains(&b.host_key) {
            return Err(format!("{d}'s key is revoked"));
        }
        if keys.contains(&b.host_key) {
            return Ok(d.clone());
        }
    }
    Err(format!("the host is not one of {}", key.destinations.join(", ")))
}

// ── the socket ────────────────────────────────────────────────────────────

/// How many times (100 ms apart) a caller in no known pane is asked about again.
const PANE_WAIT_TRIES: usize = 20;

pub fn serve(path: &Path, ask: tokio::sync::mpsc::UnboundedSender<Ask>) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let l = crate::platform::bind_local(path)?;
    crate::platform::set_mode(path, 0o600)?;
    std::thread::Builder::new().name("ssh-agent".into()).spawn(move || {
        for s in l.incoming().flatten() {
            let ask = ask.clone();
            let _ = std::thread::Builder::new()
                .name("ssh-agent-conn".into())
                .spawn(move || connection(s, ask));
        }
    })?;
    Ok(())
}

fn read_msg(s: &mut LocalStream) -> Option<Vec<u8>> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len).ok()?;
    let n = u32::from_be_bytes(len) as usize;
    if n == 0 || n > 256 * 1024 {
        return None;
    }
    let mut body = vec![0u8; n];
    s.read_exact(&mut body).ok()?;
    Some(body)
}

fn connection(mut s: LocalStream, ask: tokio::sync::mpsc::UnboundedSender<Ask>) {
    let Some(pid) = crate::platform::peer_pid(&s) else {
        return;
    };
    let mut bind: Option<Bind> = None;
    while let Some(msg) = read_msg(&mut s) {
        let mut r = Reader::new(&msg);
        let reply = match r.u8() {
            Some(w::REQUEST_IDENTITIES) => {
                // A pane's first command can ask before the daemon has recorded the
                // pane's process: give an unknown caller a moment before answering none.
                let mut ids = vec![];
                for _ in 0..PANE_WAIT_TRIES {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let _ = ask.send(Ask::Identities { pid, reply: tx });
                    match rx.recv_timeout(Duration::from_secs(10)) {
                        Ok(Some(found)) => {
                            ids = found;
                            break;
                        }
                        Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                        Err(_) => break,
                    }
                }
                let mut out = vec![w::IDENTITIES_ANSWER];
                out.extend_from_slice(&(ids.len() as u32).to_be_bytes());
                for (blob, comment) in ids {
                    w::put_string(&mut out, &blob);
                    w::put_string(&mut out, comment.as_bytes());
                }
                out
            }
            Some(w::SIGN_REQUEST) => {
                let (Some(blob), Some(data)) = (r.string(), r.string()) else {
                    let _ = s.write_all(&w::frame(&[w::FAILURE]));
                    continue;
                };
                let (tx, rx) = std::sync::mpsc::channel();
                let _ = ask.send(Ask::Sign {
                    pid,
                    blob: blob.to_vec(),
                    data: data.to_vec(),
                    bind: bind.clone(),
                    reply: tx,
                });
                match rx
                    .recv_timeout(CONFIRM_TIMEOUT + Duration::from_secs(30))
                    .ok()
                    .flatten()
                {
                    Some(sig) => {
                        let mut out = vec![w::SIGN_RESPONSE];
                        w::put_string(&mut out, &sig);
                        out
                    }
                    None => vec![w::FAILURE],
                }
            }
            Some(w::EXTENSION) => match r.string() {
                Some(b"session-bind@openssh.com") => match w::session_bind(r.rest()) {
                    Some(b) => {
                        bind = Some(b);
                        vec![w::SUCCESS]
                    }
                    None => vec![w::FAILURE],
                },
                _ => vec![w::FAILURE],
            },
            // add / remove / lock / anything else: keys are managed by tmuxedo only.
            _ => vec![w::FAILURE],
        };
        if s.write_all(&w::frame(&reply)).is_err() {
            return;
        }
    }
}

// ── the daemon side ───────────────────────────────────────────────────────

impl Daemon {
    /// Does `k` apply to `pane_id` (scope, and the agent when the key names some)?
    fn ssh_applies(&self, k: &KeySpec, pane_id: &str, check_agent: bool) -> bool {
        // A task's pane: the keys granted to that task, while it runs, and no other.
        if let Some((_, grant)) = self.task_ssh_grant(pane_id) {
            if !grant.contains(&k.id) {
                return false;
            }
        }
        let cwd = self.state.pane(pane_id).map(|p| PathBuf::from(&p.pane.cwd));
        if !self.ssh_scope_ok(k, cwd.as_deref()) {
            return false;
        }
        if !check_agent || k.plugins.is_empty() {
            return true;
        }
        let kind = self
            .panes
            .get(pane_id)
            .and_then(|rt| rt.track.reported_kind.clone().or_else(|| rt.track.process_kind.clone()))
            .or_else(|| self.state.pane(pane_id).and_then(|p| p.meta.kind.clone()));
        kind.is_some_and(|kind| {
            k.plugins.iter().any(|p| {
                *p == kind
                    || self
                        .plugins
                        .active()
                        .any(|x| x.id() == p.as_str() && x.agent_label() == kind.as_str())
            })
        })
    }

    /// The key's scope covers this machine (and, for a project key, `cwd`'s project).
    fn ssh_scope_ok(&self, k: &KeySpec, cwd: Option<&Path>) -> bool {
        match k.scope.as_str() {
            "machine" => k.scope_ref == self.delivery.machine,
            "project" => cwd
                .and_then(|cwd| {
                    self.projects.project_for(
                        cwd,
                        &self.delivery.machine,
                        &std::collections::BTreeMap::from([(k.scope_ref.clone(), Default::default())]),
                    )
                })
                .is_some(),
            _ => true,
        }
    }

    /// `task.start` `ssh_keys`: every key is one this machine has now, its
    /// scope covers the task's folder, and it is not limited to agents (a
    /// command task is none). Refused with a sentence naming the key.
    pub(crate) fn ssh_task_check(&self, ids: &[String], folder: &Path) -> Result<(), crate::api::ApiErr> {
        use crate::api::err;
        for id in ids {
            let Some(k) = self.ssh.keys.iter().find(|k| &k.id == id) else {
                return Err(err(
                    "ssh_key_unavailable",
                    format!("SSH key {id} is not available on this machine (removed, or not shared with it)."),
                ));
            };
            if !self.ssh_scope_ok(k, Some(folder)) {
                return Err(err(
                    "ssh_key_unavailable",
                    format!(
                        "SSH key {} is limited to another machine or project than this task's folder.",
                        k.name
                    ),
                ));
            }
            if !k.plugins.is_empty() {
                return Err(err(
                    "ssh_key_unavailable",
                    format!(
                        "SSH key {} may only be used by {}, not by a command task.",
                        k.name,
                        k.plugins.join(", ")
                    ),
                ));
            }
        }
        Ok(())
    }

    /// A task ended: copies of keys loaded for it go, and confirmations
    /// still waiting in its pane are refused.
    pub(crate) fn ssh_task_ended(&mut self, task_id: &str) {
        self.ssh.loaded.retain(|_, l| l.task.as_deref() != Some(task_id));
        let pane = self.task_pane_of(task_id);
        let waiting: Vec<String> = self
            .ssh
            .pending
            .iter()
            .filter(|(_, p)| pane.as_deref() == Some(p.pane.as_str()))
            .map(|(k, _)| k.clone())
            .collect();
        for id in waiting {
            if let Some(p) = self.ssh.pending.remove(&id) {
                let _ = p.reply.send(None);
            }
        }
    }

    /// The pane gets `SSH_AUTH_SOCK` (and commit signing) when a key applies.
    pub(crate) fn ssh_pane_env(&self, pane_id: &str, env: &mut std::collections::BTreeMap<String, String>) {
        let keys: Vec<&KeySpec> = self
            .ssh
            .keys
            .iter()
            .filter(|k| self.ssh_applies(k, pane_id, false))
            .collect();
        if keys.is_empty() {
            env.remove("SSH_AUTH_SOCK");
            return;
        }
        env.insert(
            "SSH_AUTH_SOCK".into(),
            socket_path(&self.opts.runner_socket).display().to_string(),
        );
        if let Some(k) = keys.iter().find(|k| k.signing) {
            let n: usize = env.get("GIT_CONFIG_COUNT").and_then(|n| n.parse().ok()).unwrap_or(0);
            let entries = [
                ("gpg.format", "ssh".to_string()),
                ("user.signingkey", format!("key::{}", k.line)),
                ("commit.gpgsign", "true".to_string()),
                ("tag.gpgsign", "true".to_string()),
            ];
            for (i, (key, val)) in entries.iter().enumerate() {
                env.insert(format!("GIT_CONFIG_KEY_{}", n + i), key.to_string());
                env.insert(format!("GIT_CONFIG_VALUE_{}", n + i), val.clone());
            }
            env.insert("GIT_CONFIG_COUNT".into(), (n + entries.len()).to_string());
        }
    }

    /// `secrets.policy.ssh` changed.
    pub(crate) fn ssh_policy_changed(&mut self) {
        let next: Vec<KeySpec> = self
            .delivery
            .policy
            .ssh
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(KeySpec::parse)
            .collect();
        let ids: Vec<&str> = next.iter().map(|k| k.id.as_str()).collect();
        self.ssh.loaded.retain(|_, l| ids.contains(&l.key_id.as_str()));
        if next != self.ssh.keys {
            crate::log!("ssh agent: {} keys", next.len());
        }
        self.ssh.keys = next;
    }

    /// `secrets.revoked` names `ssh:<id>`: the key is gone (a machine key's sealed file too).
    pub(crate) fn ssh_revoked(&mut self, id: &str) {
        self.ssh.loaded.retain(|_, l| l.key_id != id);
        self.ssh.keys.retain(|k| k.id != id);
        if let Some(d) = &self.ssh.dir {
            let _ = std::fs::remove_file(d.join(format!("{id}.sealed")));
            let _ = std::fs::remove_file(d.join(format!("{id}.tpm")));
        }
        self.secrets.remove(super::Source::SshKey, &format!("ssh:{id}"));
        crate::log!("ssh agent: key {id} revoked");
    }

    pub(crate) fn on_ssh_ask(&mut self, a: Ask) {
        match a {
            Ask::Identities { pid, reply } => {
                let ids = self.pane_of_pid(pid).map(|pane| {
                    self.ssh
                        .keys
                        .iter()
                        .filter(|k| self.ssh_applies(k, &pane, true))
                        .map(|k| (k.blob.clone(), format!("{} (tmuxedo)", k.name)))
                        .collect()
                });
                let _ = reply.send(ids);
            }
            Ask::Sign {
                pid,
                blob,
                data,
                bind,
                reply,
            } => {
                let Some(pane) = self.pane_of_pid(pid) else {
                    let _ = reply.send(None);
                    return;
                };
                let Some(key) = self
                    .ssh
                    .keys
                    .iter()
                    .find(|k| k.blob == blob && self.ssh_applies(k, &pane, true))
                    .cloned()
                else {
                    let _ = reply.send(None);
                    return;
                };
                let what = match allowed(&key, &data, bind.as_ref(), &known_hosts_text(&self.opts.home)) {
                    Ok(w) => w,
                    Err(why) => {
                        crate::log!("ssh agent: {} refused in {pane}: {why}", key.name);
                        let _ = reply.send(None);
                        return;
                    }
                };
                if key.confirm != "never" {
                    self.ssh.next += 1;
                    let prompt = format!("ssh-{}-{}", self.ssh.next, crate::util::random_id());
                    self.queue_event(
                        &pane,
                        "ssh_confirm",
                        json!({
                            "promptId": prompt, "keyId": key.id, "key": key.name, "use": what,
                            "fingerprint": w::fingerprint(&key.blob), "stepUp": key.confirm == "each_stepup",
                        }),
                    );
                    self.ssh.pending.insert(
                        prompt,
                        Pending {
                            key_id: key.id.clone(),
                            pane: pane.clone(),
                            data,
                            deadline: Instant::now() + confirm_timeout(),
                            reply,
                        },
                    );
                    self.ssh_flush = true;
                    return;
                }
                self.ssh_sign(&key, &pane, data, reply);
            }
        }
    }

    /// A `decision` whose prompt id is an ssh confirmation.
    pub(crate) fn ssh_decision(&mut self, _pane_id: &str, prompt: &str, allow: bool) -> bool {
        let Some(p) = self.ssh.pending.remove(prompt) else {
            return prompt.starts_with("ssh-");
        };
        let key = self.ssh.keys.iter().find(|k| k.id == p.key_id).cloned();
        match (allow, key) {
            (true, Some(k)) => {
                crate::log!("ssh agent: {} approved for one use", k.name);
                // The pane that asked (a task's grant is checked against it again).
                self.ssh_sign(&k, &p.pane, p.data, p.reply);
            }
            _ => {
                crate::log!("ssh agent: a confirmation was denied");
                let _ = p.reply.send(None);
            }
        }
        true
    }

    /// Every few seconds: confirmations nobody answered are refused; expired keys unloaded.
    pub(crate) fn ssh_tick(&mut self) {
        let now = Instant::now();
        let late: Vec<String> = self
            .ssh
            .pending
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for id in late {
            if let Some(p) = self.ssh.pending.remove(&id) {
                crate::log!("ssh agent: a confirmation timed out; refused");
                let _ = p.reply.send(None);
            }
        }
        self.ssh.loaded.retain(|_, l| l.until > now);
        // A task's copy never outlives the task (task_collect drops it at once; this is the backstop).
        let ended: Vec<String> = self
            .ssh
            .loaded
            .values()
            .filter_map(|l| l.task.clone())
            .filter(|t| !self.task_is_running(t))
            .collect();
        for t in ended {
            self.ssh.loaded.retain(|_, l| l.task.as_deref() != Some(t.as_str()));
        }
    }

    fn ssh_sign(&mut self, key: &KeySpec, pane: &str, data: Vec<u8>, reply: std::sync::mpsc::Sender<Option<Vec<u8>>>) {
        // A task's pane uses (and loads) its own copy, fetched under its task id.
        let task = match self.task_ssh_grant(pane) {
            Some((id, grant)) if grant.contains(&key.id) => Some(id),
            Some(_) => {
                let _ = reply.send(None);
                return;
            }
            None => None,
        };
        let slot = loaded_slot(&key.id, task.as_deref());
        if let Some(l) = self.ssh.loaded.get(&slot) {
            let _ = reply.send(l.key.sign(&data).ok());
            return;
        }
        let lifetime = key.lifetime.unwrap_or(DEFAULT_LIFETIME);
        match key.kind.as_str() {
            "machine" => {
                // "tpm" names both this runner's own TPM key (its sealed seed is here)
                // and a key the Windows app holds: the seed file decides which.
                let own_tpm = self.ssh_tpm_salt_path(&key.id).is_some_and(|p| p.exists());
                if !own_tpm && app_held(key.hardware.as_deref()) {
                    let _ = reply.send(self.ssh_enclave_sign(key, &data));
                    return;
                }
                if own_tpm {
                    let sig = self.ssh_tpm_sign(key, &data);
                    if let Err(e) = &sig {
                        crate::log!("ssh agent: TPM key {} could not sign: {e}", key.name);
                    }
                    let _ = reply.send(sig.ok());
                    return;
                }
                match self.ssh_machine_key(&key.id) {
                    Some(k) => {
                        let sig = k.sign(&data).ok();
                        self.ssh.loaded.insert(
                            slot,
                            Loaded {
                                key_id: key.id.clone(),
                                task,
                                key: k,
                                until: Instant::now() + lifetime,
                            },
                        );
                        let _ = reply.send(sig);
                    }
                    None => {
                        crate::log!("ssh agent: machine key {} is not on this machine", key.name);
                        let _ = reply.send(None);
                    }
                }
            }
            _ => {
                let id = key.id.clone();
                let purpose = super::delivery::Purpose {
                    kind: "ssh".into(),
                    pane_id: Some(pane.to_string()),
                    task_id: task.clone(),
                    ..Default::default()
                };
                self.secret_want_unchecked(
                    vec![format!("ssh:{id}")],
                    purpose,
                    Box::new(move |d, r| {
                        let k = r.ok().and_then(|v| {
                            use base64::Engine;
                            let der = Zeroizing::new(
                                base64::engine::general_purpose::STANDARD
                                    .decode(v.first()?.1.as_slice())
                                    .ok()?,
                            );
                            let k = PrivateKey::from_pkcs8(&der).ok()?;
                            // Its material never shows in a pane or a frame.
                            let b64 = Zeroizing::new(
                                base64::engine::general_purpose::STANDARD
                                    .encode(der.as_slice())
                                    .into_bytes(),
                            );
                            let grew = d.secrets.insert(super::Source::SshKey, &format!("ssh:{id}"), b64);
                            d.mask_changed(grew);
                            Some(k)
                        });
                        // The task ended while its key was fetched: nothing is kept for it.
                        let k = k.filter(|_| task.as_deref().is_none_or(|t| d.task_is_running(t)));
                        match k {
                            Some(k) => {
                                let _ = reply.send(k.sign(&data).ok());
                                d.ssh.loaded.insert(
                                    slot,
                                    Loaded {
                                        key_id: id,
                                        task,
                                        key: k,
                                        until: Instant::now() + lifetime,
                                    },
                                );
                            }
                            None => {
                                crate::log!("ssh agent: vault key {id} unavailable");
                                let _ = reply.send(None);
                            }
                        }
                    }),
                );
            }
        }
    }

    fn ssh_machine_key(&self, id: &str) -> Option<PrivateKey> {
        let path = self.ssh.dir.as_ref()?.join(format!("{id}.sealed"));
        let sealed = std::fs::read_to_string(path).ok()?;
        let der = self
            .delivery
            .key
            .as_ref()?
            .open(sealed.trim(), &format!("ssh-key:{id}"))
            .ok()?;
        PrivateKey::from_pkcs8(&der).ok()
    }

    fn ssh_tpm_salt_path(&self, id: &str) -> Option<PathBuf> {
        Some(self.ssh.dir.as_ref()?.join(format!("{id}.tpm")))
    }

    /// A TPM key signs: its salt opened with the runner key, the key made
    /// inside the TPM, checked against the public key web holds, signed with.
    fn ssh_tpm_sign(&self, key: &KeySpec, data: &[u8]) -> Result<Vec<u8>, String> {
        let path = self.ssh_tpm_salt_path(&key.id).ok_or("no key folder")?;
        let sealed = std::fs::read_to_string(path).map_err(|_| "not on this machine".to_string())?;
        let salt = self
            .delivery
            .key
            .as_ref()
            .ok_or("no runner key")?
            .open(sealed.trim(), &format!("ssh-tpm:{}", key.id))?;
        super::tpm::Tpm::open()?.sign(&salt, &key.blob, data)
    }

    /// A new key in the TPM: a random salt sealed to the runner key, the
    /// public blob from the TPM. Nothing else is written.
    fn ssh_tpm_generate(&self, id: &str, runner_pub: &str, dir: &Path) -> Result<Vec<u8>, String> {
        let mut salt = Zeroizing::new([0u8; 32]);
        getrandom::getrandom(salt.as_mut_slice()).map_err(|e| e.to_string())?;
        let blob = super::tpm::Tpm::open()?.public_blob(salt.as_slice())?;
        let sealed = super::seal::seal(runner_pub, salt.as_slice(), &format!("ssh-tpm:{id}"))?;
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        crate::config::write_private(&dir.join(format!("{id}.tpm")), sealed.as_bytes())?;
        Ok(blob)
    }

    fn ssh_enclave_sign(&self, key: &KeySpec, data: &[u8]) -> Option<Vec<u8>> {
        use base64::Engine;
        let s = self.opts.signer.as_ref()?;
        let r = s
            .0
            .call(&json!({"op": "ssh_sign", "keyId": key.id, "data": base64::engine::general_purpose::STANDARD.encode(data)}))
            .ok()?;
        base64::engine::general_purpose::STANDARD
            .decode(r["sig"].as_str()?)
            .ok()
    }

    /// `ssh.generate {keyId, name}` (web, through the gateway): a new key held
    /// by this machine. The Mac app's Secure Enclave when it is there, else
    /// an ECDSA P-256 key in the TPM when there is one that works, else
    /// Ed25519 sealed to the runner key in the state directory. Returns the
    /// public half only, and where the key is held (`hardware`), honestly.
    pub(crate) fn ssh_generate(&mut self, p: &Value) -> crate::api::ApiResult {
        use crate::api::err;
        let id = p["keyId"]
            .as_str()
            .filter(|s| {
                !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            })
            .ok_or_else(|| err("invalid_params", "keyId"))?;
        let name = p["name"]
            .as_str()
            .unwrap_or("tmuxedo")
            .chars()
            .take(64)
            .collect::<String>();
        let comment = format!("{name} (tmuxedo, {})", crate::util::hostname());
        if let Some(s) = &self.opts.signer {
            if let Ok(r) = s.0.call(&json!({"op": "ssh_create", "keyId": id})) {
                if let Some(line) = r["publicKey"].as_str() {
                    if let Some(blob) = w::blob_of_line(line) {
                        return Ok(
                            json!({"publicKey": w::authorized_line(&blob, &comment), "fingerprint": w::fingerprint(&blob), "hardware": app_hardware(r["hardware"].as_str())}),
                        );
                    }
                }
            }
        }
        let key = self
            .delivery
            .key
            .as_ref()
            .ok_or_else(|| err("no_key", "this runner has no key to seal with"))?;
        let dir = self
            .ssh
            .dir
            .clone()
            .ok_or_else(|| err("internal_error", "no key folder"))?;
        let tpm = super::tpm::present();
        let mut tpm_error = None;
        if tpm {
            match self.ssh_tpm_generate(id, &key.public_b64(), &dir) {
                Ok(blob) => {
                    crate::log!("ssh agent: generated key {name} in the TPM ({})", w::fingerprint(&blob));
                    return Ok(json!({
                        "publicKey": w::authorized_line(&blob, &comment),
                        "fingerprint": w::fingerprint(&blob),
                        "hardware": "tpm",
                        "tpmPresent": true,
                    }));
                }
                Err(e) => {
                    crate::log!("ssh agent: the TPM could not make a key ({e}); sealing one on disk");
                    tpm_error = Some(e);
                }
            }
        }
        let (der, k) = PrivateKey::generate_ed25519().map_err(|e| err("internal_error", e))?;
        let sealed = super::seal::seal(&key.public_b64(), &der, &format!("ssh-key:{id}"))
            .map_err(|e| err("internal_error", e))?;
        std::fs::create_dir_all(&dir).map_err(|e| err("internal_error", e.to_string()))?;
        crate::config::write_private(&dir.join(format!("{id}.sealed")), sealed.as_bytes())
            .map_err(|e| err("internal_error", e))?;
        let blob = k.blob();
        crate::log!("ssh agent: generated key {name} ({})", w::fingerprint(&blob));
        let mut r = json!({
            "publicKey": w::authorized_line(&blob, &comment),
            "fingerprint": w::fingerprint(&blob),
            "hardware": "software",
            "tpmPresent": tpm,
        });
        if let Some(e) = tpm_error {
            r["tpmError"] = json!(e);
        }
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(dest: &[&str], signing: bool) -> KeySpec {
        let (_, k) = PrivateKey::generate_ed25519().unwrap();
        KeySpec {
            id: "k1".into(),
            name: "GitHub".into(),
            kind: "vault".into(),
            blob: k.blob(),
            line: w::authorized_line(&k.blob(), ""),
            destinations: dest.iter().map(|s| s.to_string()).collect(),
            confirm: "never".into(),
            lifetime: None,
            scope: "user".into(),
            scope_ref: String::new(),
            plugins: vec![],
            signing,
            hardware: None,
        }
    }

    fn login(sid: &[u8]) -> Vec<u8> {
        let mut d = vec![];
        w::put_string(&mut d, sid);
        d.push(50);
        d
    }

    #[test]
    fn destinations_need_a_verified_bind_for_this_session() {
        let (_, host_a) = PrivateKey::generate_ed25519().unwrap();
        let (_, host_b) = PrivateKey::generate_ed25519().unwrap();
        let kh = format!(
            "[127.0.0.1]:2201 {}\n[127.0.0.1]:2202 {}\n",
            w::authorized_line(&host_a.blob(), ""),
            w::authorized_line(&host_b.blob(), "")
        );
        let k = spec(&["[127.0.0.1]:2201"], false);
        let bind = |h: &PrivateKey, sid: &[u8], fwd: bool| Bind {
            host_key: h.blob(),
            session_id: sid.to_vec(),
            forwarding: fwd,
        };
        assert_eq!(
            allowed(&k, &login(b"s1"), Some(&bind(&host_a, b"s1", false)), &kh).unwrap(),
            "[127.0.0.1]:2201"
        );
        assert!(
            allowed(&k, &login(b"s1"), Some(&bind(&host_b, b"s1", false)), &kh).is_err(),
            "host B"
        );
        assert!(
            allowed(&k, &login(b"s2"), Some(&bind(&host_a, b"s1", false)), &kh).is_err(),
            "another session"
        );
        assert!(allowed(&k, &login(b"s1"), None, &kh).is_err(), "no bind");
        assert!(
            allowed(&k, &login(b"s1"), Some(&bind(&host_a, b"s1", true)), &kh).is_err(),
            "forwarded"
        );
        assert!(allowed(&k, b"SSHSIG...", None, &kh).is_err(), "not a signing key");
        assert!(allowed(&spec(&[], true), b"SSHSIG...", None, &kh).is_ok());
        assert!(allowed(&spec(&[], false), b"arbitrary", None, &kh).is_err());
        assert!(
            allowed(&spec(&[], false), &login(b"s9"), None, &kh).is_ok(),
            "no destinations: any host"
        );
    }

    #[test]
    fn app_held_keys_by_platform() {
        assert_eq!(app_hardware(Some("secure_enclave")), "secure_enclave");
        assert_eq!(app_hardware(Some("software")), "mac_keychain");
        assert_eq!(app_hardware(Some("tpm")), "tpm");
        assert_eq!(app_hardware(Some("windows_software")), "windows_ksp");
        for h in ["secure_enclave", "mac_keychain", "tpm", "windows_ksp"] {
            assert!(app_held(Some(h)), "{h}");
        }
        assert!(!app_held(Some("software")) && !app_held(None));
    }

    #[test]
    fn policy_entries_parse() {
        let (_, k) = PrivateKey::generate_ed25519().unwrap();
        let v = json!({"id":"k9","name":"deploy","kind":"machine","publicKey": w::authorized_line(&k.blob(), "x"),
            "destinations":["github.com"],"confirm":"each_stepup","lifetimeMinutes":30,"scope":"project","scopeRef":"github.com/o/r",
            "plugins":["claude"],"signing":true,"hardware":"software"});
        let s = KeySpec::parse(&v).unwrap();
        assert_eq!(s.blob, k.blob());
        assert_eq!(s.lifetime, Some(Duration::from_secs(1800)));
        assert_eq!(
            (s.confirm.as_str(), s.signing, s.scope.as_str()),
            ("each_stepup", true, "project")
        );
        assert!(KeySpec::parse(&json!({"id":"x"})).is_none());
    }
}
