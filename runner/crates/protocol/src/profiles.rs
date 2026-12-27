//! Setup profiles on the wire (docs/design/setup-profiles.md §7.1,
//! docs/protocol.md "Setup profiles"): the `profile` frame web sends through
//! the gateway, and the `profile_status` the runner answers with.
//!
//! The document was validated by web (packages/protocol/src/profiles.ts
//! `parseProfile`); the runner checks it again and drops an entry it cannot
//! use rather than refusing the frame. A frame that is not v1, has no
//! SHA-256 hash or no version is refused whole. Secret values never appear:
//! only names and versions. Both sides check
//! `packages/protocol/fixtures/profiles.json`.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{json, Map, Value};

/// `hello.runner.features`: this runner applies profiles.
pub const FEATURE: &str = "profiles";
/// `hello.runner.features`: the runner serves the token-less OTLP relay
/// (docs/design/setup-profiles.md §10): the profile's `telemetry` block is
/// forwarded to its collector, an agent may export to the loopback receiver
/// without a token, and `profile_status.telemetry` carries the counters.
/// Web and the agent-env side (items `telemetry`, `plugin-telemetry-env`)
/// point agents at the relay only on a runner that says this.
pub const FEATURE_OTLP_RELAY: &str = "otlp-relay";
/// `hello.runner.features`: while the profile has `telemetry`, the runner also
/// sets each plugin's `[telemetry]` env on its agents (§10). A runner with the
/// relay alone forwards only what an agent already exports, so web says so.
/// Dropped from the hello when the holder cannot keep a chat's env.
pub const FEATURE_TELEMETRY_ENV: &str = "telemetry-env";
/// The limits web enforces (`PROFILE_LIMITS`); a frame over them is cut here too.
pub const MAX_ENV: usize = 128;
pub const MAX_SCRIPTS: usize = 32;
pub const MAX_PLUGINS: usize = 32;
pub const MAX_SCRIPT_BODY: usize = 64 * 1024;
pub const MAX_ENV_VALUE: usize = 4 * 1024;
pub const MAX_CHECK: usize = 4 * 1024;
pub const DEFAULT_TIMEOUT_SEC: u64 = 600;
pub const MAX_TIMEOUT_SEC: u64 = 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptRun {
    Once,
    OnChange,
    EveryStart,
}

/// One setup script (§3.1). `secrets`: names only, delivered by `secret_req`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Script {
    pub id: String,
    pub name: String,
    pub run: ScriptRun,
    pub shell: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    #[serde(rename = "timeoutSec")]
    pub timeout_sec: u64,
}

/// One env entry: a literal, or a secret reference with its bindings.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum EnvEntry {
    Value { value: String },
    Secret { secret: String, to: Vec<String> },
}

/// What the runner keeps of an effective profile.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Profile {
    pub hash: String,
    pub version: u64,
    pub plugins: BTreeMap<String, bool>,
    pub env: BTreeMap<String, EnvEntry>,
    pub scripts: Vec<Script>,
    pub locked: BTreeSet<String>,
    pub secrets: BTreeMap<String, u64>,
    /// The document as sent, for `applied.json` and the parts later items read
    /// (telemetry, models).
    #[serde(skip)]
    pub doc: Value,
}

impl Profile {
    /// Is `key` (`env.NAME`, `plugins.<id>`, …) locked by a team or template?
    pub fn is_locked(&self, key: &str) -> bool {
        self.locked.contains(key)
    }
}

pub fn valid_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn valid_env_name(n: &str) -> bool {
    let mut c = n.chars();
    matches!(c.next(), Some(f) if f.is_ascii_uppercase() || f == '_')
        && c.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && n.len() <= 64
}

fn reserved_env(n: &str) -> bool {
    n.starts_with("TMUXEDO_") || n.starts_with("AIMUX_") || n == "BROWSER" || n == "PATH"
}

fn valid_plugin_id(s: &str) -> bool {
    (2..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn valid_script_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 48
        && s.as_bytes()[0] != b'-'
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_target(t: &str) -> bool {
    t == "pane" || t == "agent" || t.strip_prefix("agent:").is_some_and(valid_plugin_id)
}

fn one_line(s: &str) -> bool {
    !s.contains(['\0', '\r', '\n'])
}

fn parse_script(v: &Value) -> Option<Script> {
    let o = v.as_object()?;
    let id = o.get("id")?.as_str().filter(|s| valid_script_id(s))?.to_string();
    let run = match o.get("run")?.as_str()? {
        "once" => ScriptRun::Once,
        "on_change" => ScriptRun::OnChange,
        "every_start" => ScriptRun::EveryStart,
        _ => return None,
    };
    let shell = o
        .get("shell")?
        .as_str()
        .filter(|s| matches!(*s, "bash" | "sh" | "zsh"))?
        .to_string();
    let body = o
        .get("body")?
        .as_str()
        .filter(|b| b.len() <= MAX_SCRIPT_BODY && !b.contains('\0'))?
        .to_string();
    let check = match o.get("check") {
        None | Some(Value::Null) => None,
        Some(c) => Some(
            c.as_str()
                .filter(|c| c.len() <= MAX_CHECK && !c.contains('\0'))?
                .to_string(),
        ),
    };
    let secrets = match o.get("secrets") {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => {
            let names: Vec<String> = a.iter().filter_map(|n| n.as_str()).map(str::to_string).collect();
            if names.len() != a.len() || names.iter().any(|n| !valid_env_name(n)) {
                return None;
            }
            names
        }
        _ => return None,
    };
    let timeout_sec = match o.get("timeoutSec") {
        None | Some(Value::Null) => DEFAULT_TIMEOUT_SEC,
        Some(t) => t.as_u64().filter(|t| (1..=MAX_TIMEOUT_SEC).contains(t))?,
    };
    let name = o
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&id)
        .chars()
        .take(80)
        .collect();
    Some(Script {
        id,
        name,
        run,
        shell,
        body,
        check,
        secrets,
        timeout_sec,
    })
}

fn parse_env(v: &Value) -> Option<EnvEntry> {
    let o = v.as_object()?;
    if let Some(s) = o.get("value") {
        let s = s.as_str().filter(|s| s.len() <= MAX_ENV_VALUE && one_line(s))?;
        return Some(EnvEntry::Value { value: s.to_string() });
    }
    let secret = o.get("secret")?.as_str().filter(|s| valid_env_name(s))?.to_string();
    let to = match o.get("to") {
        None | Some(Value::Null) => vec!["pane".to_string()],
        Some(Value::Array(a)) => {
            let t: Vec<String> = a
                .iter()
                .filter_map(Value::as_str)
                .filter(|t| valid_target(t))
                .map(str::to_string)
                .collect();
            if t.is_empty() {
                return None;
            }
            t
        }
        _ => return None,
    };
    Some(EnvEntry::Secret { secret, to })
}

/// A `profile` frame (its fields, `t` aside). None: refused whole.
pub fn parse_profile(f: &Value) -> Option<Profile> {
    if f.get("v").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let hash = f.get("hash")?.as_str().filter(|h| valid_hash(h))?.to_string();
    let version = f.get("version")?.as_u64()?;
    let doc = f.get("doc").filter(|d| d.is_object())?.clone();
    if doc.get("v").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let empty = Map::new();
    let obj = |k: &str| doc.get(k).and_then(Value::as_object).unwrap_or(&empty);
    let mut plugins = BTreeMap::new();
    for (id, e) in obj("plugins").iter().take(MAX_PLUGINS) {
        if let (true, Some(on)) = (valid_plugin_id(id), e.get("enabled").and_then(Value::as_bool)) {
            plugins.insert(id.clone(), on);
        }
    }
    let mut env = BTreeMap::new();
    for (name, e) in obj("env").iter().take(MAX_ENV) {
        if !valid_env_name(name) || reserved_env(name) {
            continue;
        }
        if let Some(e) = parse_env(e) {
            env.insert(name.clone(), e);
        }
    }
    let mut scripts: Vec<Script> = vec![];
    for s in doc
        .get("scripts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .take(MAX_SCRIPTS)
    {
        if let Some(s) = parse_script(s) {
            if !scripts.iter().any(|x| x.id == s.id) {
                scripts.push(s);
            }
        }
    }
    let locked = f
        .get("locked")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .filter(|k| k.len() <= 80)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let secrets = f
        .get("secrets")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter(|(k, _)| valid_env_name(k))
                .filter_map(|(k, v)| Some((k.clone(), v.as_u64()?)))
                .collect()
        })
        .unwrap_or_default();
    Some(Profile {
        hash,
        version,
        plugins,
        env,
        scripts,
        locked,
        secrets,
        doc,
    })
}

/// How one entry went (`profile_status.steps[]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepResult {
    Ok,
    Changed,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Step {
    pub entry: String,
    pub result: StepResult,
    pub ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Step {
    pub fn new(entry: impl Into<String>, result: StepResult) -> Step {
        Step {
            entry: entry.into(),
            result,
            ms: 0,
            error: None,
        }
    }
    pub fn because(mut self, why: impl Into<String>) -> Step {
        let w: String = why.into();
        self.error = Some(w.chars().take(500).collect());
        self
    }
}

/// `profile_status.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Applying,
    Applied,
    Partial,
    Failed,
    Drift,
}

impl State {
    /// The state a finished pass ends in: failed when every step that did
    /// something failed, partial when some did, else applied. Skipped steps
    /// (e.g. a secret this runner cannot fetch yet) make it partial.
    pub fn of(steps: &[Step]) -> State {
        let failed = steps.iter().filter(|s| s.result == StepResult::Failed).count();
        let skipped = steps.iter().any(|s| s.result == StepResult::Skipped);
        let done = steps
            .iter()
            .filter(|s| matches!(s.result, StepResult::Ok | StepResult::Changed))
            .count();
        if failed > 0 && done == 0 {
            State::Failed
        } else if failed > 0 || skipped {
            State::Partial
        } else {
            State::Applied
        }
    }
}

/// The `profile_status` frame (`at`: ms since the epoch).
pub fn status_frame(hash: &str, state: State, steps: &[Step], at: u64) -> Value {
    json!({ "t": "profile_status", "hash": hash, "state": state, "steps": steps, "at": at })
}

/// Web asks the runner to apply its held profile again (`{repair?: bool}`):
/// a failed script retries; `repair` also puts drifted entries back.
/// Web-only (machine.call): not in the public method table.
pub const METHOD_APPLY: &str = "profile.apply";

/// One entry the machine no longer matches (`profile_status.drift[]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Drift {
    pub entry: String,
    pub detail: String,
}

impl Drift {
    pub fn new(entry: impl Into<String>, detail: impl Into<String>) -> Drift {
        let d: String = detail.into();
        Drift {
            entry: entry.into(),
            detail: d.chars().take(500).collect(),
        }
    }
}

/// `profile_status` with the drift items (`drift` left out when there are none).
pub fn status_frame_drift(hash: &str, state: State, steps: &[Step], drift: &[Drift], at: u64) -> Value {
    let mut f = status_frame(hash, state, steps, at);
    if !drift.is_empty() {
        f["drift"] = json!(drift);
    }
    f
}

/// Bytes of log text in one `profile_log` frame at most.
pub const LOG_CHUNK: usize = 16 * 1024;

/// One script run's (already masked) log as `profile_log` frames, in order:
/// `{t, hash, scriptId, runId, seq, chunk}`, chunks of at most [`LOG_CHUNK`]
/// bytes cut on character boundaries; the last also carries
/// `end: {exitCode, startedAt, endedAt}` (`exitCode` null: killed or never started).
pub fn log_frames(
    hash: &str,
    script_id: &str,
    run_id: &str,
    log: &str,
    exit: Option<i32>,
    started_at: u64,
    ended_at: u64,
) -> Vec<Value> {
    let mut chunks = vec![];
    let mut rest = log;
    while !rest.is_empty() {
        let mut n = rest.len().min(LOG_CHUNK);
        while !rest.is_char_boundary(n) {
            n -= 1;
        }
        chunks.push(&rest[..n]);
        rest = &rest[n..];
    }
    if chunks.is_empty() {
        chunks.push("");
    }
    let last = chunks.len() - 1;
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let mut f = json!({
                "t": "profile_log", "hash": hash, "scriptId": script_id, "runId": run_id, "seq": i, "chunk": c,
            });
            if i == last {
                f["end"] = json!({ "exitCode": exit, "startedAt": started_at, "endedAt": ended_at });
            }
            f
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    #[test]
    fn refuses_frames_without_v1_hash_or_version() {
        let ok = json!({"v": 1, "hash": H, "version": 3, "doc": {"v": 1}});
        assert!(parse_profile(&ok).is_some());
        for bad in [
            json!({"v": 2, "hash": H, "version": 3, "doc": {"v": 1}}),
            json!({"v": 1, "hash": "abc", "version": 3, "doc": {"v": 1}}),
            json!({"v": 1, "hash": H, "doc": {"v": 1}}),
            json!({"v": 1, "hash": H, "version": 3, "doc": {"v": 2}}),
            json!({"v": 1, "hash": H, "version": 3}),
        ] {
            assert!(parse_profile(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn state_of_steps() {
        let s = |r| Step::new("env.A", r);
        assert_eq!(State::of(&[]), State::Applied);
        assert_eq!(State::of(&[s(StepResult::Ok), s(StepResult::Changed)]), State::Applied);
        assert_eq!(State::of(&[s(StepResult::Ok), s(StepResult::Failed)]), State::Partial);
        assert_eq!(State::of(&[s(StepResult::Ok), s(StepResult::Skipped)]), State::Partial);
        assert_eq!(State::of(&[s(StepResult::Failed)]), State::Failed);
    }
}
