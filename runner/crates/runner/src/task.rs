//! Headless tasks (docs/design/headless-tasks.md): a command or an agent the
//! server starts for an automation client, inside a policy its owner set.
//!
//! The server decides the policy; this side is the machine's own consent and
//! a second check of what reaches it:
//! - nothing runs unless the machine's owner gave it automation labels
//!   (`runner.toml` `automation_labels`, or `--automation-label`), and the
//!   request names one of them;
//! - a command runs directly (no shell), its program given by absolute path
//!   and resolved (symlinks followed) to one of the allowed programs;
//! - the work folder, resolved, lies under one of the allowed roots;
//! - an agent never runs in Auto-approve; a permission it asks for fails the
//!   task with what it needed (nobody is there to answer it).
//!
//! A task is an ordinary pane or chat: people see it, watch it and can take
//! it over. The task table is kept in `<state>/tasks.json` (0600, written
//! atomically on every change, never a secret value) and read back at
//! startup, so a runner restart does not forget its tasks: a task whose pane
//! or chat survived (the holder keeps them) carries on, one whose process is
//! gone fails `lost`. Deadlines and waits are wall-clock times, so a restart
//! never extends them.

use crate::api::{err, ApiErr, ApiResult};
use crate::daemon::Daemon;
use crate::util::now_ms;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tmuxedo_protocol::frames::{valid_automation_label, Automation, MAX_AUTOMATION_LABELS};
use zeroize::Zeroizing;

/// Method names (schema, guardrails and web's method table).
pub const METHODS: &[&str] = &[
    "task.start",
    "task.get",
    "task.list",
    "task.cancel",
    "task.takeover",
    "task.handback",
];
/// The most bytes of a result (output tail or the agent's last message).
pub const RESULT_MAX: usize = 64 * 1024;
/// Lines of a command's output kept as its result.
const TAIL_LINES: usize = 200;
/// Finished tasks remembered for `task.get` (the oldest go first).
const KEEP_FINISHED: usize = 200;
/// Tasks running at once on this machine, whatever the server allows.
pub const MAX_RUNNING: usize = 32;
/// The longest a task may run (24 h) and the default (1 h).
pub const MAX_TIMEOUT_MS: u64 = 24 * 3600 * 1000;
const DEFAULT_TIMEOUT_MS: u64 = 3600 * 1000;
/// Agent modes a task may use: never Auto-approve.
const AGENT_MODES: &[&str] = &["ask_first", "plan_first", "auto_edit"];
const MAX_ARGS: usize = 256;
const MAX_ARG_BYTES: usize = 4096;
const MAX_LIST: usize = 64;
/// Secrets one task may ask for (web's policy allows as many).
const MAX_SECRETS: usize = 32;
/// SSH keys one task may ask for (web's policy allows as many).
const MAX_SSH_KEYS: usize = 8;
/// Up to this many permission classes in ask_classes or never_classes.
const MAX_CLASSES: usize = 8;
/// How long a need left to the owner may wait by default (15 minutes).
const DEFAULT_ASK_TIMEOUT_MS: u64 = 15 * 60 * 1000;
/// Files a task may ask to have collected when it ends (`artifacts`).
pub const MAX_ARTIFACTS: usize = 16;
/// How long collecting a task's artifacts may take before the rest are refused (ms).
const COLLECT_TIMEOUT_MS: u64 = 120_000;
/// The task table across a restart (in the state dir).
const FILE: &str = "tasks.json";
const FILE_VERSION: u64 = 1;
/// Takeovers listed in a result; a later one extends the last.
const MAX_TAKEOVERS: usize = 32;
/// An implicit takeover (typing, chat messages) ends after this long without any (5 minutes).
const TAKEOVER_IDLE_MS: u64 = 5 * 60 * 1000;

/// The machine's consent as the hello carries it: valid labels only, none = no automation.
pub fn consent(labels: &[String]) -> Option<Automation> {
    let mut out: Vec<String> = vec![];
    for l in labels {
        let l = l.trim().to_ascii_lowercase();
        if valid_automation_label(&l) && !out.contains(&l) && out.len() < MAX_AUTOMATION_LABELS {
            out.push(l);
        }
    }
    (!out.is_empty()).then_some(Automation {
        labels: out,
        isolation: vec![],
        ssh_keys: true,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Kind {
    Command { pane_id: String },
    Agent { session_id: String },
}

/// A task as kept in memory and in `tasks.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    id: String,
    #[serde(flatten)]
    kind: Kind,
    label: String,
    cwd: String,
    started_at: String,
    /// When it times out (wall clock, ms since the epoch).
    deadline_ms: u64,
    /// `running` | `done` | `failed` | `cancelled` | `timed_out`.
    #[serde(deserialize_with = "de_status")]
    status: Static,
    #[serde(deserialize_with = "de_code")]
    reason_code: Option<Static>,
    reason: Option<String>,
    exit_code: Option<i32>,
    signal: Option<String>,
    output: Option<String>,
    output_truncated: bool,
    ended_at: Option<String>,
    finished_seq: u64,
    /// Agent tasks: what to do with a permission the agent asks for.
    asks: Asks,
    /// The most bytes of output kept in the result (`max_output_bytes`).
    output_max: usize,
    /// Its artifacts (`artifacts`): what is still to collect, and what came of each.
    art: Artifacts,
    /// The worktree it runs in (`worktree`), made by the runner and kept after it.
    #[serde(default)]
    worktree: Option<TaskWorktree>,
    /// People who took it over, oldest first.
    #[serde(default)]
    takeovers: Vec<Takeover>,
    /// What it runs in (`isolation`): `none`, `user` or `container`.
    #[serde(default = "no_isolation")]
    isolation: String,
    /// SSH key ids its pane may use through the runner's agent while it runs (`ssh_keys`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ssh_keys: Vec<String>,
}

fn no_isolation() -> String {
    "none".into()
}

/// A task's worktree: `<worktree_dir>/<repo>/<branch-slug>`, on a new branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TaskWorktree {
    /// The repository's main checkout (resolved).
    repo: String,
    /// The checkout (the task's folder).
    path: String,
    branch: String,
    /// What it was made from, as asked, and that commit.
    base: String,
    base_commit: String,
    /// The branch's commit when the task ended (None while it runs).
    head: Option<String>,
}

/// How a takeover began, which decides how it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Via {
    /// `task.takeover`: until `task.handback`.
    Explicit,
    /// Typing or chat messages: until 5 minutes without any.
    Activity,
    /// The chat was handed to a terminal: until it is handed back.
    Terminal,
}

/// A person's takeover of a running task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Takeover {
    /// A label (not an identity: the machine does not know who is behind a control socket).
    by: String,
    at: String,
    /// When it ended (None while open).
    until: Option<String>,
    via: Via,
    /// Its last activity, wall clock ms.
    last_ms: u64,
}

/// A takeover's `by`: control characters removed, at most 64 characters; empty: `a person`.
fn takeover_label(by: Option<&str>) -> String {
    let l: String = by.unwrap_or("").chars().filter(|c| !c.is_control()).take(64).collect();
    let l = l.trim();
    if l.is_empty() {
        "a person".into()
    } else {
        l.to_string()
    }
}

/// A static string (an alias, so serde does not take it for a borrowed one).
type Static = &'static str;

/// The statuses a task can have.
const STATUSES: &[&str] = &["running", "done", "failed", "cancelled", "timed_out"];

fn de_status<'de, D: serde::Deserializer<'de>>(d: D) -> Result<&'static str, D::Error> {
    let s = String::deserialize(d)?;
    STATUSES
        .iter()
        .find(|k| **k == s)
        .copied()
        .ok_or_else(|| serde::de::Error::custom(format!("unknown status {s}")))
}

/// Reason codes are static strings in memory; one read back from the file is
/// the same string (a code a newer runner wrote is kept as it was, leaked
/// once: at most a few hundred short strings per start).
fn de_code<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<&'static str>, D::Error> {
    const CODES: &[&str] = &[
        "timeout",
        "exit_status",
        "spawn_failed",
        "lost",
        "permission_never",
        "permission_needed",
        "ask_timed_out",
        "taken_over",
        "closed",
    ];
    Ok(
        Option::<String>::deserialize(d)?.map(|s| match CODES.iter().find(|k| **k == s) {
            Some(k) => *k,
            None => Box::leak(s.into_boxed_str()),
        }),
    )
}

/// A task's artifacts: files in its folder copied to the project's outbox when it ends.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Artifacts {
    /// Relative paths not collected yet, in the order asked.
    todo: Vec<String>,
    /// The cap on their total size (`max_artifact_bytes`) and what is used of it.
    cap: u64,
    used: u64,
    /// `{path, project, name, size, sha256}` or `{path, refused}`, in the order asked.
    done: Vec<Value>,
    /// Since when they are being collected, wall clock ms (the task is reported running until then).
    since: Option<u64>,
    /// The one the files worker is copying now.
    current: Option<String>,
}

/// A path relative to the task's folder (the protocol's path rules): no `..` or
/// `.` part, no empty part, no leading or trailing `/`, no `\`, no NUL, ≤ 4096 bytes.
fn valid_artifact_path(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= MAX_ARG_BYTES
        && !p.contains('\0')
        && !p.contains('\\')
        && p.split('/').all(|s| !s.is_empty() && s != "." && s != "..")
}

/// `artifacts`, `max_artifact_bytes` and `max_output_bytes` from task.start.
fn artifact_params(p: &Value) -> Result<(Vec<String>, u64, usize), ApiErr> {
    let list = match &p["artifacts"] {
        Value::Null => vec![],
        _ => str_list(p, "artifacts", MAX_ARTIFACTS)?,
    };
    if let Some(bad) = list.iter().find(|a| !valid_artifact_path(a)) {
        return Err(err(
            "invalid_params",
            format!("{bad:?} is not a path inside the task's folder"),
        ));
    }
    let cap = match &p["max_artifact_bytes"] {
        Value::Null if list.is_empty() => 0,
        v => v.as_u64().filter(|n| *n > 0).ok_or_else(|| {
            err(
                "invalid_params",
                "max_artifact_bytes must be a number above 0 with artifacts",
            )
        })?,
    };
    let out = match &p["max_output_bytes"] {
        Value::Null => RESULT_MAX,
        v => v
            .as_u64()
            .filter(|n| (1..=RESULT_MAX as u64).contains(n))
            .ok_or_else(|| err("invalid_params", format!("max_output_bytes must be 1 to {RESULT_MAX}")))?
            as usize,
    };
    Ok((list, cap, out))
}

/// The newest `max` bytes of `text` (cut on a character boundary), and whether it was cut.
fn cut_tail(text: String, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut i = text.len() - max;
    while !text.is_char_boundary(i) {
        i += 1;
    }
    (text[i..].to_string(), true)
}

/// What a `files.share` answer means for one artifact.
fn artifact_entry(path: &str, r: &ApiResult) -> (Value, u64) {
    match r {
        Ok(v) => {
            let size = v["size"].as_u64().unwrap_or(0);
            (
                json!({ "path": path, "project": v["project"], "name": v["name"], "size": size, "sha256": v["sha256"] }),
                size,
            )
        }
        Err(e) => {
            let why = match e.code.as_str() {
                "file_not_found" => "not_found",
                "file_too_large" => "too_large",
                "not_supported" => "not_supported",
                _ => "file_refused",
            };
            (json!({ "path": path, "refused": why }), 0)
        }
    }
}

/// The policy's answer to permission requests (`ask_classes`, `never_classes`):
/// a class is the need's risk class, or `normal`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Asks {
    ask: Vec<String>,
    never: Vec<String>,
    timeout: Duration,
    /// Needs left to the owner, by need id, with when they were first seen (wall clock ms).
    waiting: BTreeMap<String, u64>,
    /// `allow_tools` as task.start gave it (kept so the rules can be read back).
    #[serde(default)]
    allow_tools: Value,
    /// What the agent may do without asking (`allow_tools`), checked first.
    #[serde(skip)]
    tools: Vec<crate::task_tools::Rule>,
    /// The task's roots, resolved, for the tools' path rules.
    roots: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Denied outright, even if a person would approve (`permission_never`).
    Never,
    /// Left to the machine's owner as a needs-you item.
    Ask,
    /// Nobody answers for an automation (`permission_needed`).
    Fail,
}

impl Asks {
    fn verdict(&self, class: Option<&str>) -> Verdict {
        let class = class.unwrap_or("normal");
        if self.never.iter().any(|c| c == class) {
            Verdict::Never
        } else if self.ask.iter().any(|c| c == class) {
            Verdict::Ask
        } else {
            Verdict::Fail
        }
    }
}

/// `ask_classes` / `never_classes`: up to 8 plain class names each.
fn classes(p: &Value, key: &str) -> Result<Vec<String>, ApiErr> {
    let list = match &p[key] {
        Value::Null => return Ok(vec![]),
        _ => str_list(p, key, MAX_CLASSES)?,
    };
    match list
        .iter()
        .find(|c| c.is_empty() || c.len() > 32 || !c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
    {
        Some(bad) => Err(err("invalid_params", format!("{bad} is not a permission class"))),
        None => Ok(list),
    }
}

impl Task {
    fn running(&self) -> bool {
        self.status == "running"
    }

    /// Whether its artifacts are still being collected.
    fn collecting(&self) -> bool {
        self.art.since.is_some()
    }

    /// The task as reported. While its artifacts are collected it is reported
    /// `running` (with `artifacts_pending`), so nobody takes it for finished
    /// before its artifacts list is complete.
    fn info(&self) -> Value {
        let (kind, pane, session) = match &self.kind {
            Kind::Command { pane_id } => ("command", Some(pane_id.as_str()), None),
            Kind::Agent { session_id } => ("agent", None, Some(session_id.as_str())),
        };
        let pending = self.collecting();
        let status = if pending { "running" } else { self.status };
        let ended_at = if pending { None } else { self.ended_at.as_deref() };
        json!({
            "task_id": self.id, "kind": kind, "label": self.label, "cwd": self.cwd,
            "status": status, "reason_code": self.reason_code, "reason": self.reason,
            "exit_code": self.exit_code, "signal": self.signal,
            "output": self.output, "output_truncated": self.output_truncated,
            "pane_id": pane, "session_id": session,
            "started_at": self.started_at, "ended_at": ended_at,
            "artifacts": self.art.done, "artifacts_pending": pending,
            "worktree": self.worktree,
            "isolation": self.isolation,
            "takeovers": self.takeovers.iter()
                .map(|k| json!({ "by": k.by, "at": k.at, "until": k.until }))
                .collect::<Vec<_>>(),
        })
    }

    /// Whether a person holds it now.
    fn taken_over(&self) -> bool {
        self.takeovers.last().is_some_and(|k| k.until.is_none())
    }

    /// A person takes it over (or keeps it): true when that changed what is recorded.
    fn take_over(&mut self, by: &str, via: Via, now: u64) -> bool {
        if !self.running() {
            return false;
        }
        if let Some(k) = self.takeovers.last_mut().filter(|k| k.until.is_none()) {
            // Already held: activity keeps it; an explicit call makes it explicit.
            k.last_ms = now;
            if via == Via::Explicit && k.via != Via::Explicit {
                k.via = Via::Explicit;
                return true;
            }
            return false;
        }
        if self.takeovers.len() >= MAX_TAKEOVERS {
            if let Some(k) = self.takeovers.last_mut() {
                k.until = None;
                k.via = via;
                k.last_ms = now;
            }
            return true;
        }
        self.takeovers.push(Takeover {
            by: by.to_string(),
            at: crate::util::iso(now),
            until: None,
            via,
            last_ms: now,
        });
        true
    }

    /// Handed back (at `when`, ISO): true when one was open.
    fn hand_back(&mut self, when: String) -> bool {
        match self.takeovers.last_mut().filter(|k| k.until.is_none()) {
            Some(k) => {
                k.until = Some(when);
                true
            }
            None => false,
        }
    }

    /// An implicit takeover with no activity for [`TAKEOVER_IDLE_MS`] ends at its last activity.
    fn takeover_idle(&mut self, now: u64) -> bool {
        match self.takeovers.last() {
            Some(k)
                if k.until.is_none() && k.via == Via::Activity && now.saturating_sub(k.last_ms) >= TAKEOVER_IDLE_MS =>
            {
                let at = crate::util::iso(k.last_ms);
                self.hand_back(at)
            }
            _ => false,
        }
    }

    fn finish(&mut self, status: &'static str, code: Option<&'static str>, reason: Option<String>, seq: u64) {
        if !self.running() {
            return;
        }
        self.status = status;
        self.reason_code = code;
        self.reason = reason;
        self.ended_at = Some(crate::util::iso_now());
        self.finished_seq = seq;
        // A takeover still open ends with the task.
        if let Some(end) = self.ended_at.clone() {
            self.hand_back(end);
        }
    }
}

#[derive(Default)]
pub struct Tasks {
    map: BTreeMap<String, Task>,
    seq: u64,
    /// Changed since it was last saved.
    dirty: bool,
    /// The secrets a command task's pane starts with, by pane (never saved).
    env: BTreeMap<String, Vec<(String, Zeroizing<String>)>>,
    /// Tasks whose secrets could not be fetched: why (the next tick fails them).
    unfetched: BTreeMap<String, String>,
}

impl Tasks {
    fn running(&self) -> usize {
        self.map.values().filter(|t| t.running()).count()
    }

    fn next_seq(&mut self) -> u64 {
        self.seq += 1;
        self.seq
    }

    /// Forget the oldest finished tasks beyond [`KEEP_FINISHED`].
    fn trim(&mut self) {
        let mut done: Vec<(u64, String)> = self
            .map
            .values()
            .filter(|t| !t.running() && !t.collecting())
            .map(|t| (t.finished_seq, t.id.clone()))
            .collect();
        if done.len() <= KEEP_FINISHED {
            return;
        }
        done.sort();
        for (_, id) in done.iter().take(done.len() - KEEP_FINISHED) {
            self.map.remove(id);
        }
        self.dirty = true;
    }

    /// The table as `tasks.json` holds it.
    fn to_bytes(&self) -> Vec<u8> {
        let tasks: Vec<&Task> = self.map.values().collect();
        serde_json::to_vec(&json!({ "version": FILE_VERSION, "seq": self.seq, "tasks": tasks })).unwrap_or_default()
    }

    /// The table `tasks.json` held. A task that cannot be read is skipped; a
    /// file that cannot be read at all is an empty table. Collection cut off
    /// by the restart is set to start again (the file being copied first).
    fn from_bytes(b: &[u8]) -> Result<Tasks, String> {
        let v: Value = serde_json::from_slice(b).map_err(|e| e.to_string())?;
        if v["version"].as_u64() != Some(FILE_VERSION) {
            return Err(format!("version {} is not {FILE_VERSION}", v["version"]));
        }
        let mut out = Tasks {
            seq: v["seq"].as_u64().unwrap_or(0),
            ..Default::default()
        };
        for t in v["tasks"].as_array().map(Vec::as_slice).unwrap_or_default() {
            let mut t: Task = match serde_json::from_value(t.clone()) {
                Ok(t) => t,
                Err(e) => {
                    crate::log!("tasks.json: a task skipped ({e})");
                    continue;
                }
            };
            if !valid_task_id(&t.id) || out.map.contains_key(&t.id) {
                continue;
            }
            if !t.asks.allow_tools.is_null() {
                t.asks.tools =
                    crate::task_tools::parse(&json!({ "allow_tools": t.asks.allow_tools })).unwrap_or_default();
            }
            if t.art.since.take().is_some() {
                if let Some(cur) = t.art.current.take() {
                    t.art.todo.insert(0, cur);
                }
            }
            out.seq = out.seq.max(t.finished_seq);
            out.map.insert(t.id.clone(), t);
        }
        // Never more running than may run, never more finished than are kept.
        let mut running: Vec<String> = out.map.values().filter(|t| t.running()).map(|t| t.id.clone()).collect();
        running.sort_by_key(|id| std::cmp::Reverse(out.map[id].started_at.clone()));
        for id in running.iter().skip(MAX_RUNNING) {
            out.map.remove(id);
        }
        out.trim();
        out.dirty = false;
        Ok(out)
    }

    /// The table kept in `state_dir` before a restart (empty when there is none or it is unreadable).
    pub fn load(state_dir: &Path) -> Tasks {
        let path = state_dir.join(FILE);
        match std::fs::read(&path) {
            Ok(b) => Tasks::from_bytes(&b).unwrap_or_else(|e| {
                crate::log!("{}: unusable ({e}); starting with no tasks", path.display());
                Tasks::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Tasks::default(),
            Err(e) => {
                crate::log!("{}: {e}; starting with no tasks", path.display());
                Tasks::default()
            }
        }
    }

    /// Write the table to `state_dir` if it changed (0600, atomic).
    pub fn save(&mut self, state_dir: &Path) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        let path = state_dir.join(FILE);
        if self.map.is_empty() {
            let _ = std::fs::remove_file(&path);
            return;
        }
        if let Err(e) = crate::config::write_private(&path, &self.to_bytes()) {
            crate::log!("saving tasks: {e}");
        }
    }
}

fn valid_task_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn str_list(p: &Value, key: &str, max: usize) -> Result<Vec<String>, ApiErr> {
    let a = p[key]
        .as_array()
        .ok_or_else(|| err("invalid_params", format!("{key} must be a list of strings")))?;
    if a.len() > max {
        return Err(err("invalid_params", format!("{key} holds more than {max} items")));
    }
    a.iter()
        .map(|v| {
            v.as_str()
                .filter(|s| !s.contains('\0') && s.len() <= MAX_ARG_BYTES)
                .map(str::to_owned)
                .ok_or_else(|| err("invalid_params", format!("{key} must be a list of strings")))
        })
        .collect()
}

/// An absolute path, resolved (symlinks followed); None when it does not exist.
fn resolve(p: &str) -> Option<PathBuf> {
    let path = Path::new(p);
    if !path.is_absolute() {
        return None;
    }
    path.canonicalize().ok()
}

/// The program `argv0` names, resolved, if it is one of `allowed` (also resolved).
pub fn allowed_program(argv0: &str, allowed: &[String]) -> Result<PathBuf, ApiErr> {
    if !Path::new(argv0).is_absolute() {
        return Err(err(
            "command_not_allowed",
            "the program must be given by its absolute path",
        ));
    }
    let real = resolve(argv0).filter(|r| r.is_file()).ok_or_else(|| {
        err(
            "command_not_allowed",
            format!("{argv0} is not a program on this machine"),
        )
    })?;
    if allowed.iter().filter_map(|a| resolve(a)).any(|a| a == real) {
        Ok(real)
    } else {
        Err(err(
            "command_not_allowed",
            format!("{argv0} is not on the account's command list"),
        ))
    }
}

/// The work folder, resolved, if it lies under one of `roots` (also resolved).
pub fn allowed_cwd(cwd: &str, roots: &[String]) -> Result<PathBuf, ApiErr> {
    let real = resolve(cwd)
        .filter(|r| r.is_dir())
        .ok_or_else(|| err("cwd_not_allowed", format!("{cwd} is not a folder on this machine")))?;
    if roots.iter().filter_map(|r| resolve(r)).any(|r| real.starts_with(&r)) {
        Ok(real)
    } else {
        Err(err(
            "cwd_not_allowed",
            format!("{cwd} is outside the account's work roots"),
        ))
    }
}

/// What a task runs, checked before anything is made.
enum Run {
    Command(Vec<String>),
    Agent { agent: String, mode: String, text: String },
}

/// A worktree checked and about to be made.
#[derive(Debug)]
struct WorktreePlan {
    repo: PathBuf,
    path: PathBuf,
    branch: String,
    base: String,
    base_commit: String,
}

/// The repository a task's worktree comes from: resolved (`..`, symlinks),
/// under one of `roots`, the top of a git work tree that is not itself a linked worktree.
pub fn allowed_repo(repo: &str, roots: &[String]) -> Result<(PathBuf, String), ApiErr> {
    let real = resolve(repo)
        .filter(|r| r.is_dir())
        .ok_or_else(|| err("repo_not_allowed", format!("{repo} is not a folder on this machine")))?;
    if !roots.iter().filter_map(|r| resolve(r)).any(|r| real.starts_with(&r)) {
        return Err(err(
            "repo_not_allowed",
            format!("{repo} is outside the account's work roots"),
        ));
    }
    let not_repo = |why: &str| err("not_git_repo", format!("{repo} {why}"));
    let sp = crate::worktree::space(&real, false).ok_or_else(|| not_repo("is not a git repository"))?;
    if sp.is_linked_worktree {
        return Err(not_repo("is a linked worktree; give the repository's main checkout"));
    }
    if crate::worktree::canonical(&sp.repo_root) != real {
        return Err(not_repo("is not the top of its repository"));
    }
    Ok((real, sp.repo_name))
}

/// Make a planned worktree: on its new branch, from the base's commit.
fn task_worktree_make(plan: WorktreePlan) -> Result<TaskWorktree, ApiErr> {
    crate::worktree::add(&plan.repo, &plan.path, &plan.branch, &plan.base_commit, false)
        .map_err(|e| err("worktree_create_failed", e))?;
    Ok(TaskWorktree {
        repo: plan.repo.to_string_lossy().into_owned(),
        path: crate::worktree::canonical(&plan.path).to_string_lossy().into_owned(),
        branch: plan.branch,
        base: plan.base,
        base_commit: plan.base_commit,
        head: None,
    })
}

impl Daemon {
    /// Check task.start's `worktree {repo, branch?, base?}` (docs/design/headless-tasks.md
    /// "worktree targets"): nothing is made yet.
    fn task_worktree_plan(&self, id: &str, w: &Value, roots: &[String]) -> Result<WorktreePlan, ApiErr> {
        let field = |k: &str| -> Result<Option<&str>, ApiErr> {
            match &w[k] {
                Value::Null => Ok(None),
                Value::String(s) => Ok(Some(s.as_str())),
                _ => Err(err("invalid_params", format!("worktree.{k} must be a string"))),
            }
        };
        if !w.is_object() {
            return Err(err("invalid_params", "worktree must be an object"));
        }
        let repo = field("repo")?.ok_or_else(|| err("invalid_params", "worktree.repo is required"))?;
        let (repo, repo_name) = allowed_repo(repo, roots)?;
        let branch = field("branch")?.map_or_else(|| format!("task/{id}"), str::to_owned);
        if !crate::worktree::valid_ref_name(&branch) {
            return Err(err(
                "invalid_params",
                format!("{branch} is not a branch name a task may use"),
            ));
        }
        let base = field("base")?.unwrap_or("HEAD").to_string();
        if base != "HEAD" && !crate::worktree::valid_ref_name(&base) && !crate::worktree::valid_commit_hex(&base) {
            return Err(err("invalid_params", format!("{base} is not a branch, tag or commit")));
        }
        match crate::worktree::branch_exists(&repo, &branch, false) {
            Ok(false) => {}
            Ok(true) => {
                return Err(err(
                    "branch_exists",
                    format!("{branch} exists; a task works on a new branch"),
                ))
            }
            Err(e) => return Err(err("worktree_create_failed", e)),
        }
        let base_commit = crate::worktree::commit_of(&repo, &base, false).map_err(|_| {
            err(
                "worktree_create_failed",
                format!("{base} is not a commit in the repository"),
            )
        })?;
        let path = crate::worktree::default_checkout_path(&self.opts.worktree_dir, &repo_name, &branch);
        if path.symlink_metadata().is_ok() {
            return Err(err(
                "worktree_exists",
                format!("{} exists; a task never reuses a checkout", path.display()),
            ));
        }
        Ok(WorktreePlan {
            repo,
            path,
            branch,
            base,
            base_commit,
        })
    }

    /// Someone typed into a pane: if it is a running command task's, a person has it.
    pub(crate) fn task_typed(&mut self, pane_id: &str) {
        let now = now_ms();
        let t = self
            .tasks
            .map
            .values_mut()
            .find(|t| t.running() && matches!(&t.kind, Kind::Command { pane_id: p } if p == pane_id));
        if let Some(t) = t {
            if t.take_over("control", Via::Activity, now) {
                crate::log!("task {}: taken over (typing)", t.id);
                self.tasks.dirty = true;
            }
        }
    }

    /// Someone sent, interrupted or switched mode in a chat: if it is a running agent task's,
    /// a person has it.
    pub(crate) fn task_chat_activity(&mut self, session_id: &str) {
        let now = now_ms();
        let t = self
            .tasks
            .map
            .values_mut()
            .find(|t| t.running() && matches!(&t.kind, Kind::Agent { session_id: s } if s == session_id));
        if let Some(t) = t {
            if t.take_over("control", Via::Activity, now) {
                crate::log!("task {}: taken over (chat)", t.id);
                self.tasks.dirty = true;
            }
        }
    }

    pub(crate) async fn task_request(&mut self, method: &str, p: &Value) -> ApiResult {
        let r = self.task_request_inner(method, p).await;
        self.task_save();
        r
    }

    async fn task_request_inner(&mut self, method: &str, p: &Value) -> ApiResult {
        match method {
            "task.start" => self.task_start(p).await,
            "task.get" => {
                let id = p["task_id"].as_str().unwrap_or("");
                self.tasks
                    .map
                    .get(id)
                    .map(|t| json!({ "type": "task_info", "task": t.info() }))
                    .ok_or_else(|| err("task_not_found", format!("no task {id}")))
            }
            "task.list" => {
                let tasks: Vec<Value> = self.tasks.map.values().map(Task::info).collect();
                Ok(json!({ "type": "task_list", "tasks": tasks }))
            }
            "task.cancel" => {
                let id = p["task_id"].as_str().unwrap_or("").to_string();
                if !self.tasks.map.contains_key(&id) {
                    return Err(err("task_not_found", format!("no task {id}")));
                }
                self.task_stop(&id, "cancelled", None, None).await;
                Ok(json!({ "type": "task_info", "task": self.tasks.map[&id].info() }))
            }
            "task.takeover" | "task.handback" => {
                let id = p["task_id"].as_str().unwrap_or("");
                let Some(t) = self.tasks.map.get_mut(id) else {
                    return Err(err("task_not_found", format!("no task {id}")));
                };
                if !t.running() {
                    return Err(err("task_not_running", format!("task {id} has ended")));
                }
                let changed = if method == "task.takeover" {
                    t.take_over(&takeover_label(p["by"].as_str()), Via::Explicit, now_ms())
                } else {
                    t.hand_back(crate::util::iso_now())
                };
                if changed {
                    self.tasks.dirty = true;
                    crate::log!(
                        "task {id}: {}",
                        if method == "task.takeover" {
                            "taken over"
                        } else {
                            "handed back"
                        }
                    );
                }
                Ok(json!({ "type": "task_info", "task": self.tasks.map[id].info() }))
            }
            _ => Err(err("method_not_found", format!("unknown method {method}"))),
        }
    }

    async fn task_start(&mut self, p: &Value) -> ApiResult {
        // The machine's own consent comes first: the server cannot turn it on.
        let Some(own) = consent(&self.opts.automation_labels) else {
            return Err(err(
                "automation_disabled",
                "this machine's owner has not turned automation on",
            ));
        };
        // Observe-only means nothing new runs here, from anyone.
        if self.opts.guardrails.observe_only {
            return Err(err("observe_only", "this machine is observe-only"));
        }
        let asked = str_list(p, "labels", MAX_AUTOMATION_LABELS)?;
        if !asked.iter().any(|l| own.labels.contains(l)) {
            return Err(err(
                "automation_not_allowed",
                "none of the policy's labels is one this machine's owner gave it",
            ));
        }
        let id = p["task_id"].as_str().unwrap_or("").to_string();
        if !valid_task_id(&id) {
            return Err(err("invalid_params", "task_id must be 1 to 64 of A-Z a-z 0-9 - _"));
        }
        if self.tasks.map.contains_key(&id) {
            return Err(err("task_exists", format!("task {id} exists")));
        }
        if self.tasks.running() >= MAX_RUNNING {
            return Err(err("limit_reached", format!("{MAX_RUNNING} tasks already run here")));
        }
        // An agent task is an agent session: refused up front on a full machine (its chat
        // reserves the slot as it starts, crate::session_limit). A command task never counts.
        if p["kind"].as_str() == Some("agent") {
            self.session_check()?;
        }
        let timeout_ms = match &p["timeout_ms"] {
            Value::Null => DEFAULT_TIMEOUT_MS,
            v => v
                .as_u64()
                .filter(|t| (1000..=MAX_TIMEOUT_MS).contains(t))
                .ok_or_else(|| err("invalid_params", "timeout_ms must be 1000 to 86400000"))?,
        };
        let roots = str_list(p, "roots", MAX_LIST)?;
        let secrets = match &p["secrets"] {
            Value::Null => vec![],
            _ => str_list(p, "secrets", MAX_SECRETS)?,
        };
        if let Some(bad) = secrets.iter().find(|n| !crate::launch_config::valid_env_name(n)) {
            return Err(err("invalid_params", format!("{bad} is not a secret name")));
        }
        let mut ssh_keys = match &p["ssh_keys"] {
            Value::Null => vec![],
            _ => str_list(p, "ssh_keys", MAX_SSH_KEYS)?,
        };
        if let Some(bad) = ssh_keys.iter().find(|k| !crate::secrets::ssh::valid_key_id(k)) {
            return Err(err("invalid_params", format!("{bad} is not an SSH key id")));
        }
        ssh_keys.sort();
        ssh_keys.dedup();
        if !ssh_keys.is_empty() && p["kind"].as_str() == Some("agent") {
            return Err(err("invalid_params", "ssh_keys are for command tasks"));
        }
        let mut asks = Asks {
            ask: classes(p, "ask_classes")?,
            never: classes(p, "never_classes")?,
            timeout: Duration::from_millis(match &p["ask_timeout_ms"] {
                Value::Null => DEFAULT_ASK_TIMEOUT_MS,
                v => v
                    .as_u64()
                    .filter(|t| (60_000..=3_600_000).contains(t))
                    .ok_or_else(|| err("invalid_params", "ask_timeout_ms must be 60000 to 3600000"))?,
            }),
            waiting: BTreeMap::new(),
            tools: crate::task_tools::parse(p)?,
            allow_tools: p.get("allow_tools").cloned().unwrap_or(Value::Null),
            roots: roots.iter().filter_map(|r| resolve(r)).collect(),
        };
        if (!asks.ask.is_empty() || !asks.never.is_empty() || !asks.tools.is_empty())
            && p["kind"].as_str() != Some("agent")
        {
            return Err(err(
                "invalid_params",
                "ask_classes, never_classes and allow_tools are for agent tasks",
            ));
        }
        let (artifacts, artifact_cap, output_max) = artifact_params(p)?;
        // Isolation: only a mode this machine's owner set up (crate::isolation).
        let isolation = match &p["isolation"] {
            Value::Null => "none".to_string(),
            Value::String(s) => s.clone(),
            _ => return Err(err("invalid_params", "isolation must be a string")),
        };
        self.opts
            .isolation
            .check(&isolation, p["kind"].as_str() == Some("agent"), !secrets.is_empty())?;
        // The agent's socket belongs to this machine's user: an isolated task cannot reach it.
        if !ssh_keys.is_empty() && isolation != "none" {
            return Err(err(
                "isolation_unavailable",
                "a task with SSH keys runs as this machine's user (isolation none)",
            ));
        }
        // A worktree is checked now and made once everything else is.
        let plan = match &p["worktree"] {
            Value::Null => None,
            w => {
                if !p["cwd"].is_null() {
                    return Err(err("invalid_params", "a task takes cwd or worktree, not both"));
                }
                Some(self.task_worktree_plan(&id, w, &roots)?)
            }
        };
        let cwd = match plan {
            Some(_) => None,
            None => {
                let cwd = p["cwd"]
                    .as_str()
                    .ok_or_else(|| err("invalid_params", "cwd or worktree is required"))?;
                Some(allowed_cwd(cwd, &roots)?.to_string_lossy().into_owned())
            }
        };
        // Each key must be one this machine has, for this folder, and not limited to agents.
        if !ssh_keys.is_empty() {
            let folder = plan
                .as_ref()
                .map_or_else(|| PathBuf::from(cwd.as_deref().unwrap_or("")), |w| w.repo.clone());
            self.ssh_task_check(&ssh_keys, &folder)?;
        }
        let label = p["label"]
            .as_str()
            .map(|l| l.chars().filter(|c| !c.is_control()).take(60).collect::<String>())
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| format!("Task {}", &id[..id.len().min(8)]));
        let run = match p["kind"].as_str() {
            Some("command") => {
                let argv = str_list(p, "argv", MAX_ARGS)?;
                let first = argv
                    .first()
                    .ok_or_else(|| err("invalid_params", "argv must name a program"))?;
                let allowed = str_list(p, "allowed_commands", MAX_LIST)?;
                let program = allowed_program(first, &allowed)?;
                let mut argv = argv;
                argv[0] = program.to_string_lossy().into_owned();
                Run::Command(argv)
            }
            Some("agent") => {
                if !secrets.is_empty() {
                    return Err(err("invalid_params", "secrets are for command tasks"));
                }
                let agent = p["agent"]
                    .as_str()
                    .ok_or_else(|| err("invalid_params", "agent is required"))?;
                let allowed = str_list(p, "allowed_agents", MAX_LIST)?;
                if !allowed.iter().any(|a| a == agent) {
                    return Err(err(
                        "agent_not_allowed",
                        format!("{agent} is not on the account's agent list"),
                    ));
                }
                let mode = p["mode"].as_str().unwrap_or("ask_first");
                if !AGENT_MODES.contains(&mode) {
                    return Err(err(
                        "mode_not_allowed",
                        format!("a task's agent runs in {}", AGENT_MODES.join(", ")),
                    ));
                }
                let text = p["text"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                    .ok_or_else(|| err("invalid_params", "text (the prompt) is required"))?;
                Run::Agent {
                    agent: agent.to_string(),
                    mode: mode.to_string(),
                    text: text.to_string(),
                }
            }
            _ => return Err(err("invalid_params", "kind must be command or agent")),
        };
        // A task runs inside its isolation's wrapper: checked before a worktree is made.
        {
            let folder = plan
                .as_ref()
                .map_or_else(|| PathBuf::from(cwd.as_deref().unwrap_or("")), |w| w.path.clone());
            self.opts.isolation.wrap(&isolation, &folder, &secrets, vec![])?;
        }
        let (cwd, worktree) = match plan {
            Some(plan) => {
                let wt = task_worktree_make(plan)?;
                crate::log!("task {id}: worktree {} on {}", wt.path, wt.branch);
                // The checkout is the task's folder: its tool rules reach it.
                asks.roots.push(PathBuf::from(&wt.path));
                (wt.path.clone(), Some(wt))
            }
            None => (cwd.unwrap_or_default(), None),
        };
        let kind = match run {
            Run::Command(argv) => {
                let argv = match self.opts.isolation.wrap(&isolation, Path::new(&cwd), &secrets, argv) {
                    Ok(a) => a,
                    Err(e) => {
                        // The checkout resolved to a folder the wrapper cannot take: it goes.
                        if let Some(wt) = &worktree {
                            let _ = crate::worktree::remove(Path::new(&wt.repo), Path::new(&wt.path), false, false);
                        }
                        return Err(e);
                    }
                };
                let (ws, tab, pane) = self
                    .state
                    .create_workspace(&cwd, Some(label.clone()), argv, BTreeMap::new());
                // It starts once the task is recorded (its pane's SSH grant comes
                // from the record), and with secrets once they arrive.
                self.emit(crate::events::Event::new(
                    "workspace_created",
                    json!({ "workspace": self.workspace_info(&ws) }),
                ));
                self.emit(crate::events::Event::new(
                    "tab_created",
                    json!({ "tab": self.tab_info(&tab) }),
                ));
                self.emit(crate::events::Event::new(
                    "pane_created",
                    json!({ "pane": self.pane_info(&pane) }),
                ));
                self.commit_topology().await;
                Kind::Command { pane_id: pane }
            }
            Run::Agent { agent, mode, text } => {
                let started = self
                    .chat_start_isolated(
                        &json!({
                            "agent": agent, "mode": mode, "cwd": cwd, "text": text, "title": label,
                        }),
                        &isolation,
                    )
                    .await
                    .and_then(|r| {
                        r["session"]["id"]
                            .as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| err("internal", "the chat has no id"))
                    });
                match started {
                    Ok(sid) => Kind::Agent { session_id: sid },
                    Err(e) => {
                        // Nothing ran in it: the new worktree goes (its branch stays).
                        if let Some(wt) = &worktree {
                            if let Err(why) =
                                crate::worktree::remove(Path::new(&wt.repo), Path::new(&wt.path), false, false)
                            {
                                crate::log!("task {id}: worktree {} kept ({why})", wt.path);
                            }
                        }
                        return Err(e);
                    }
                }
            }
        };
        crate::log!("task {id}: started ({})", p["kind"].as_str().unwrap_or(""));
        let t = Task {
            id: id.clone(),
            kind,
            label,
            cwd,
            started_at: crate::util::iso_now(),
            deadline_ms: now_ms() + timeout_ms,
            status: "running",
            reason_code: None,
            reason: None,
            exit_code: None,
            signal: None,
            output: None,
            output_truncated: false,
            ended_at: None,
            finished_seq: 0,
            asks,
            output_max,
            art: Artifacts {
                todo: artifacts,
                cap: artifact_cap,
                ..Default::default()
            },
            worktree,
            takeovers: vec![],
            isolation,
            ssh_keys,
        };
        let pane = match &t.kind {
            Kind::Command { pane_id } => Some(pane_id.clone()),
            Kind::Agent { .. } => None,
        };
        self.tasks.map.insert(id.clone(), t);
        self.tasks.dirty = true;
        if let Some(pane) = pane {
            if secrets.is_empty() {
                self.task_launch(&pane);
            } else {
                self.task_fetch(&id, &pane, secrets);
            }
        }
        Ok(json!({ "type": "task_info", "task": self.tasks.map[&id].info() }))
    }

    /// Keep the task table on disk if it changed.
    pub(crate) fn task_save(&mut self) {
        let dir = self.opts.state_dir.clone();
        self.tasks.save(&dir);
    }

    /// The running task whose command lives in this pane.
    fn task_of_pane(&self, pane_id: &str) -> Option<String> {
        self.tasks
            .map
            .values()
            .find(|t| t.running() && matches!(&t.kind, Kind::Command { pane_id: p } if p == pane_id))
            .map(|t| t.id.clone())
    }

    /// A running task whose pane or chat did not survive a restart: failed `lost`.
    fn task_lost(&mut self, id: &str, why: &str) {
        let seq = self.tasks.next_seq();
        let Some(t) = self.tasks.map.get_mut(id) else { return };
        if !t.running() {
            return;
        }
        t.finish("failed", Some("lost"), Some(why.to_string()), seq);
        self.tasks.dirty = true;
        crate::log!("task {id}: lost ({why})");
        self.task_collect(id);
    }

    /// At startup, before panes are adopted: a running command task's pane
    /// that the holder no longer has (holder restart, or the command had not
    /// started yet). Its task fails `lost` and the pane is not started again.
    pub(crate) fn task_pane_gone(&mut self, pane_id: &str) -> bool {
        let Some(id) = self.task_of_pane(pane_id) else {
            return false;
        };
        self.task_lost(&id, "the machine restarted and the task's command was gone");
        true
    }

    /// At startup, before chats are adopted: the running agent tasks whose turn was open.
    pub(crate) fn task_open_turns(&self) -> Vec<String> {
        self.tasks
            .map
            .values()
            .filter(|t| t.running())
            .filter(|t| match &t.kind {
                Kind::Agent { session_id } => self
                    .chats
                    .sessions
                    .get(session_id)
                    .is_some_and(|s| s.meta.turn.is_some()),
                Kind::Command { .. } => false,
            })
            .map(|t| t.id.clone())
            .collect()
    }

    /// At startup, once panes and chats are adopted: an agent task whose open
    /// turn did not survive (its process stopped, or the turn was
    /// interrupted) fails `lost`; artifacts cut off by the restart are
    /// collected again.
    pub(crate) fn task_restored(&mut self, open_turns: Vec<String>) {
        for id in open_turns {
            let Some(Kind::Agent { session_id }) = self.tasks.map.get(&id).map(|t| t.kind.clone()) else {
                continue;
            };
            let alive = self
                .chats
                .sessions
                .get(&session_id)
                .is_some_and(|s| s.meta.turn.is_some());
            if !alive {
                self.task_lost(&id, "the machine restarted and the agent's turn was gone");
            }
        }
        let again: Vec<String> = self
            .tasks
            .map
            .values()
            .filter(|t| !t.running() && !t.art.todo.is_empty())
            .map(|t| t.id.clone())
            .collect();
        for id in again {
            crate::log!("task {id}: collecting its artifacts again after a restart");
            self.task_collect(&id);
        }
        let running = self.tasks.running();
        if running > 0 {
            crate::log!("{running} task(s) carried over from before the restart");
        }
        self.task_save();
    }

    /// Start a command task's pane. Checkpoints (crate::checkpoint): the
    /// folder is recorded before the command starts, off the loop, so a
    /// headless run can be undone; the command starts from
    /// `Internal::TaskCheckpointed`.
    fn task_launch(&mut self, pane: &str) {
        if let Some(work) = self.checkpoint_turn(tmuxedo_protocol::checkpoint::Target::Pane(pane.to_string())) {
            let (tx, pane_id) = (self.internal_tx.clone(), pane.to_string());
            tokio::spawn(async move {
                work.await;
                let _ = tx.send(crate::daemon::Internal::TaskCheckpointed { pane_id });
            });
        } else {
            self.spawn_pane(pane, None);
        }
    }

    /// Fetch the secrets a command task asked for (web checks the account's
    /// policy, the secret's binding and that the task runs here), then start
    /// it with them in its env only. They are masked like every delivered
    /// value. A failed fetch fails the task as `spawn_failed`.
    fn task_fetch(&mut self, id: &str, pane: &str, names: Vec<String>) {
        let purpose = crate::secrets::delivery::Purpose {
            kind: "task".into(),
            task_id: Some(id.to_string()),
            ..Default::default()
        };
        let (id, pane) = (id.to_string(), pane.to_string());
        self.secret_want(
            names,
            purpose,
            Box::new(move |d: &mut Daemon, r| {
                if !d.tasks.map.get(&id).is_some_and(|t| t.running()) {
                    return;
                }
                match r {
                    Ok(values) => {
                        let env = values
                            .into_iter()
                            .map(|(n, v)| (n, Zeroizing::new(String::from_utf8_lossy(&v).into_owned())))
                            .collect();
                        d.tasks.env.insert(pane.clone(), env);
                        d.task_launch(&pane);
                    }
                    Err(e) => {
                        crate::log!("task {id}: secrets: {}", e.message);
                        d.tasks.unfetched.insert(id, format!("secrets: {}", e.message));
                    }
                }
            }),
        );
    }

    /// The secrets a command task's pane starts with.
    pub(crate) fn task_pane_env(&self, pane_id: &str) -> Vec<(String, String)> {
        self.tasks
            .env
            .get(pane_id)
            .map(|e| e.iter().map(|(n, v)| (n.clone(), v.to_string())).collect())
            .unwrap_or_default()
    }

    /// End a running task: stop its pane or close its chat.
    async fn task_stop(&mut self, id: &str, status: &'static str, code: Option<&'static str>, reason: Option<String>) {
        let Some(t) = self.tasks.map.get(id) else { return };
        if !t.running() {
            return;
        }
        let kind = t.kind.clone();
        let seq = self.tasks.next_seq();
        if let Some(t) = self.tasks.map.get_mut(id) {
            t.finish(status, code, reason, seq);
        }
        self.tasks.dirty = true;
        match kind {
            Kind::Command { pane_id } => {
                let max = self.tasks.map.get(id).map_or(RESULT_MAX, |t| t.output_max);
                if let Some((text, cut)) = self.task_tail(&pane_id, max) {
                    if let Some(t) = self.tasks.map.get_mut(id) {
                        t.output = Some(text);
                        t.output_truncated = cut;
                    }
                }
                if let Ok(closed) = self.state.close_pane(&pane_id) {
                    self.kill_panes(&closed.panes);
                    self.emit_closed(&closed);
                    if self.state.workspaces.is_empty() {
                        self.ensure_a_pane();
                    }
                    self.commit_topology().await;
                }
            }
            Kind::Agent { session_id } => {
                let _ = self.chat_close(&json!({ "session_id": session_id })).await;
            }
        }
        crate::log!("task {id}: {status}");
        self.task_collect(id);
        self.tasks.trim();
    }

    /// The last lines a command printed, masked like every pane, at most `max` bytes.
    fn task_tail(&mut self, pane_id: &str, max: usize) -> Option<(String, bool)> {
        let rt = self.panes.get_mut(pane_id)?;
        let (text, more) = rt.read_text("recent", Some(TAIL_LINES))?;
        let text = self.secrets.set().mask_str(&text);
        let text = crate::chat::mask::mask_shapes(&text);
        let (text, cut) = cut_tail(text, max.min(RESULT_MAX));
        Some((text, more || cut))
    }

    /// A task just ended: collect its artifacts, if it asked for any and ended
    /// done, failed or timed out (not cancelled, not lost).
    fn task_collect(&mut self, id: &str) {
        if self.tasks.map.get(id).is_some_and(|t| !t.running()) {
            // Its SSH keys go with it: loaded copies and confirmations still waiting.
            self.ssh_task_ended(id);
        }
        let Some(t) = self.tasks.map.get_mut(id) else { return };
        if t.running() {
            return;
        }
        // Where its branch ended up (the worktree stays for whoever reviews it).
        if let Some(wt) = t.worktree.as_mut().filter(|w| w.head.is_none()) {
            wt.head = crate::worktree::commit_of(Path::new(&wt.path), "HEAD", false).ok();
            self.tasks.dirty = true;
        }
        if t.collecting() || t.art.todo.is_empty() {
            return;
        }
        if !matches!(t.status, "done" | "failed" | "timed_out") || t.reason_code == Some("lost") {
            t.art.todo.clear();
            self.tasks.dirty = true;
            return;
        }
        t.art.since = Some(now_ms());
        self.task_artifact_next(id);
    }

    /// Send the next artifact to the files worker (one at a time, so each is
    /// capped at what is left of `max_artifact_bytes`); none left: collected.
    fn task_artifact_next(&mut self, id: &str) {
        self.tasks.dirty = true;
        loop {
            let Some(t) = self.tasks.map.get_mut(id) else { return };
            if t.art.todo.is_empty() {
                t.art.since = None;
                crate::log!("task {id}: {} artifact(s) collected", t.art.done.len());
                return;
            }
            let path = t.art.todo.remove(0);
            let left = t.art.cap.saturating_sub(t.art.used);
            let Some(files) = self.files.as_ref() else {
                // No files on this machine: nothing can be collected.
                t.art.done.push(json!({ "path": path, "refused": "not_supported" }));
                continue;
            };
            if left == 0 {
                t.art.done.push(json!({ "path": path, "refused": "too_large" }));
                continue;
            }
            t.art.current = Some(path.clone());
            let cwd = Path::new(&t.cwd);
            // Only the task's own folder is a source: not its repository, not the files root.
            let params = json!({
                "path": cwd.join(&path).display().to_string(),
                "project": crate::files::project_key(cwd),
                "allowed": [t.cwd.clone()],
                "no_files_root": true,
                "max_size": left,
                "note": format!("Artifact of task {}", t.label),
            });
            files.send(crate::files::worker::Msg::Call {
                method: "files.share".into(),
                params,
                reply: crate::api::ReplyTo::Task {
                    task_id: id.to_string(),
                    path,
                },
            });
            return;
        }
    }

    /// The files worker's answer for one artifact (crate::api::ReplyTo::Task).
    pub(crate) fn task_artifact_done(&mut self, id: &str, path: &str, r: ApiResult) {
        let Some(t) = self.tasks.map.get_mut(id) else { return };
        if !t.collecting() || t.art.current.as_deref() != Some(path) {
            return;
        }
        t.art.current = None;
        let (entry, size) = artifact_entry(path, &r);
        t.art.used = t.art.used.saturating_add(size);
        t.art.done.push(entry);
        self.task_artifact_next(id);
        self.task_save();
    }

    /// A command task's checkpoint is done: its command starts now, unless
    /// the task was cancelled meanwhile.
    pub(crate) fn task_checkpointed(&mut self, pane_id: &str) {
        if self.task_runs_pane(pane_id) && self.state.pane(pane_id).is_some() && !self.panes.contains_key(pane_id) {
            self.spawn_pane(pane_id, None);
        }
    }

    /// The folder of the newest command task that ran in this pane (its
    /// checkpoints outlive the pane).
    pub(crate) fn task_pane_cwd(&self, pane_id: &str) -> Option<String> {
        self.tasks
            .map
            .values()
            .filter(|t| matches!(&t.kind, Kind::Command { pane_id: p } if p == pane_id))
            .max_by(|a, b| a.started_at.cmp(&b.started_at))
            .map(|t| t.cwd.clone())
    }

    /// A task's pane: the task's id and the SSH keys it may use now (none
    /// once it ended). `None` for a pane no task ever ran in.
    pub(crate) fn task_ssh_grant(&self, pane_id: &str) -> Option<(String, Vec<String>)> {
        let t = self
            .tasks
            .map
            .values()
            .filter(|t| matches!(&t.kind, Kind::Command { pane_id: p } if p == pane_id))
            .max_by(|a, b| a.started_at.cmp(&b.started_at))?;
        Some((t.id.clone(), if t.running() { t.ssh_keys.clone() } else { vec![] }))
    }

    /// A command task's pane.
    pub(crate) fn task_pane_of(&self, id: &str) -> Option<String> {
        match &self.tasks.map.get(id)?.kind {
            Kind::Command { pane_id } => Some(pane_id.clone()),
            Kind::Agent { .. } => None,
        }
    }

    /// Whether this task is still running.
    pub(crate) fn task_is_running(&self, id: &str) -> bool {
        self.tasks.map.get(id).is_some_and(|t| t.running())
    }

    /// Whether a running task's command lives in this pane.
    pub(crate) fn task_runs_pane(&self, pane_id: &str) -> bool {
        self.tasks
            .map
            .values()
            .any(|t| t.running() && matches!(&t.kind, Kind::Command { pane_id: p } if p == pane_id))
    }

    /// Handle a task pane's exit a moment later, so output still in flight is read first.
    pub(crate) fn task_exit_later(
        &self,
        pane_id: String,
        hid: String,
        code: Option<i32>,
        signal: Option<String>,
        tries: u32,
    ) {
        let tx = self.internal_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = tx.send(crate::daemon::Internal::TaskExit {
                pane_id,
                hid,
                code,
                signal,
                tries,
            });
        });
    }

    /// A pane's process exited: if it was a task's command, keep its result.
    pub(crate) fn task_pane_exited(&mut self, pane_id: &str, code: Option<i32>, signal: Option<String>) {
        let Some(id) = self
            .tasks
            .map
            .values()
            .find(|t| matches!(&t.kind, Kind::Command { pane_id: p } if p == pane_id))
            .map(|t| t.id.clone())
        else {
            return;
        };
        let max = self.tasks.map.get(&id).map_or(RESULT_MAX, |t| t.output_max);
        let tail = self.task_tail(pane_id, max);
        let seq = self.tasks.next_seq();
        let Some(t) = self.tasks.map.get_mut(&id) else { return };
        self.tasks.dirty = true;
        if t.output.is_none() {
            if let Some((text, cut)) = tail {
                t.output = Some(text);
                t.output_truncated = cut;
            }
        }
        t.exit_code = code;
        t.signal = signal;
        if t.running() {
            let (status, rc) = if code == Some(0) {
                ("done", None)
            } else {
                ("failed", Some("exit_status"))
            };
            t.finish(status, rc, None, seq);
            crate::log!("task {id}: {status} (code {code:?})");
        }
        self.task_collect(&id);
        self.tasks.trim();
        self.task_save();
    }

    /// Every few seconds: time-outs, agents that asked for a permission or finished.
    pub(crate) async fn task_tick(&mut self) {
        let now = now_ms();
        let mut stops: Vec<Stop> = std::mem::take(&mut self.tasks.unfetched)
            .into_iter()
            .map(|(id, why)| (id, "failed", Some("spawn_failed"), Some(why)))
            .collect();
        let mut done: Vec<Done> = vec![];
        let mut waiting: Vec<(String, BTreeMap<String, u64>)> = vec![];
        let mut allowed: Vec<(String, String, String)> = vec![];
        // Sessions taken to a terminal (true) or back from one (false).
        let mut terminal: Vec<(String, bool)> = vec![];
        for t in self.tasks.map.values().filter(|t| t.running()) {
            if now >= t.deadline_ms {
                stops.push((t.id.clone(), "timed_out", Some("timeout"), None));
                continue;
            }
            match &t.kind {
                Kind::Command { pane_id } => {
                    // The process could not start: the pane went without an exit.
                    if self.state.pane(pane_id).is_none() && !self.panes.contains_key(pane_id) {
                        done.push((
                            t.id.clone(),
                            "failed",
                            Some("spawn_failed"),
                            Some("the program could not start".into()),
                            String::new(),
                        ));
                    }
                }
                Kind::Agent { session_id } => {
                    let Some(s) = self.chats.sessions.get(session_id) else {
                        done.push((t.id.clone(), "failed", Some("lost"), None, String::new()));
                        continue;
                    };
                    // In a terminal, a person has it: a takeover until it comes back.
                    let in_terminal = s.status() == "terminal";
                    let terminal_held = t.taken_over() && t.takeovers.last().is_some_and(|k| k.via == Via::Terminal);
                    if in_terminal != terminal_held {
                        terminal.push((t.id.clone(), in_terminal));
                    }
                    let held = in_terminal || t.taken_over();
                    // Each need by the policy: never, ask the owner (until the wait ends) or fail.
                    // Held by a person, the needs are theirs: only the tool rules and `never` still act.
                    let mut stop: Option<Stop> = None;
                    let mut seen = BTreeMap::new();
                    for (nid, n) in &s.needs {
                        let title = &n.item.title;
                        // Pre-approved by the policy's tools: the runner answers it.
                        let i = &n.item;
                        if i.kind == "permission"
                            && crate::task_tools::allows(
                                &t.asks.tools,
                                i.tool.as_deref().unwrap_or(""),
                                i.input.as_ref().unwrap_or(&Value::Null),
                                &t.asks.roots,
                                i.risk == "high",
                            )
                        {
                            allowed.push((t.id.clone(), session_id.clone(), nid.clone()));
                            continue;
                        }
                        match t.asks.verdict(n.item.risk_class.as_deref()) {
                            Verdict::Never => {
                                stop = Some((
                                    t.id.clone(),
                                    "failed",
                                    Some("permission_never"),
                                    Some(format!("the policy never allows: {title}")),
                                ));
                                break;
                            }
                            Verdict::Fail | Verdict::Ask if held => {}
                            Verdict::Fail => {
                                // Nobody answers for an automation: deny and fail, saying what it needed.
                                stop = Some((
                                    t.id.clone(),
                                    "failed",
                                    Some("permission_needed"),
                                    Some(format!("needed permission: {title}")),
                                ));
                                break;
                            }
                            Verdict::Ask => {
                                let since = t.asks.waiting.get(nid).copied().unwrap_or(now);
                                if now.saturating_sub(since) >= t.asks.timeout.as_millis() as u64 {
                                    stop = Some((
                                        t.id.clone(),
                                        "failed",
                                        Some("ask_timed_out"),
                                        Some(format!("nobody answered in time: {title}")),
                                    ));
                                    break;
                                }
                                seen.insert(nid.clone(), since);
                            }
                        }
                    }
                    if let Some(stop) = stop {
                        stops.push(stop);
                        continue;
                    }
                    if seen != t.asks.waiting {
                        waiting.push((t.id.clone(), seen));
                    }
                    if s.status() == "closed" {
                        done.push((t.id.clone(), "failed", Some("closed"), None, String::new()));
                        continue;
                    }
                    // Not done while a person has it: it ends when they hand it back.
                    if held || !s.needs.is_empty() {
                        continue;
                    }
                    match s.status() {
                        "idle" | "parked" if s.meta.turns > 0 && s.meta.turn.is_none() => {
                            done.push((t.id.clone(), "done", None, None, s.last_reply.clone()))
                        }
                        _ => {}
                    }
                }
            }
        }
        for (id, sid, need) in allowed {
            let p = json!({ "session_id": sid, "need_id": need, "response": { "kind": "allow_once" }, "by": "policy" });
            match self.chat_respond(&p).await {
                Ok(_) => crate::log!("task {id}: allowed by its policy"),
                Err(e) => crate::log!("task {id}: could not answer {need}: {}", e.message),
            }
        }
        for (id, to_terminal) in terminal {
            if let Some(t) = self.tasks.map.get_mut(&id) {
                let changed = if to_terminal {
                    t.take_over("terminal", Via::Terminal, now)
                } else {
                    t.hand_back(crate::util::iso(now))
                };
                if changed {
                    crate::log!(
                        "task {id}: {}",
                        if to_terminal {
                            "taken to a terminal"
                        } else {
                            "back from a terminal"
                        }
                    );
                    self.tasks.dirty = true;
                }
            }
        }
        for t in self.tasks.map.values_mut().filter(|t| t.running()) {
            if t.takeover_idle(now) {
                crate::log!("task {}: handed back (idle)", t.id);
                self.tasks.dirty = true;
            }
        }
        for (id, seen) in waiting {
            if let Some(t) = self.tasks.map.get_mut(&id) {
                if seen.len() > t.asks.waiting.len() {
                    crate::log!("task {id}: waiting for its owner to answer");
                }
                t.asks.waiting = seen;
                self.tasks.dirty = true;
            }
        }
        for (id, status, code, reason, output) in done {
            let seq = self.tasks.next_seq();
            if let Some(t) = self.tasks.map.get_mut(&id) {
                if matches!(t.kind, Kind::Agent { .. }) && status == "done" {
                    let (text, cut) = cut_tail(output, t.output_max);
                    t.output = Some(text);
                    t.output_truncated = cut;
                }
                t.finish(status, code, reason, seq);
                crate::log!("task {id}: {status}");
            }
            self.tasks.dirty = true;
            self.task_collect(&id);
        }
        for (id, status, code, reason) in stops {
            self.task_stop(&id, status, code, reason).await;
        }
        let live: Vec<String> = self
            .tasks
            .map
            .values()
            .filter(|t| t.running())
            .filter_map(|t| match &t.kind {
                Kind::Command { pane_id } => Some(pane_id.clone()),
                Kind::Agent { .. } => None,
            })
            .collect();
        self.tasks.env.retain(|p, _| live.contains(p));
        // Artifacts the files worker never answered for (it stopped): refused, so the task ends.
        let mut late = false;
        for t in self.tasks.map.values_mut() {
            if t.art.since.is_some_and(|s| now.saturating_sub(s) >= COLLECT_TIMEOUT_MS) {
                late = true;
                crate::log!("task {}: artifacts not collected in time", t.id);
                let left = t.art.current.take().into_iter().chain(std::mem::take(&mut t.art.todo));
                for path in left {
                    t.art.done.push(json!({ "path": path, "refused": "file_refused" }));
                }
                t.art.since = None;
            }
        }
        self.tasks.dirty |= late;
        self.tasks.trim();
        self.task_save();
    }
}

/// A task to stop: id, status, reason code, reason.
type Stop = (String, &'static str, Option<&'static str>, Option<String>);
/// A task already over: the same, plus its output.
type Done = (String, &'static str, Option<&'static str>, Option<String>, String);

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, status: Static, seq: u64) -> Task {
        Task {
            id: id.into(),
            kind: Kind::Command {
                pane_id: format!("w1:{id}"),
            },
            label: format!("Task {id}"),
            cwd: "/srv/work".into(),
            started_at: format!("2026-10-27T10:00:{:02}Z", seq % 60),
            deadline_ms: 1_800_000_000_000 + seq,
            status,
            reason_code: (status == "failed").then_some("exit_status"),
            reason: None,
            exit_code: (status != "running").then_some(1),
            signal: None,
            output: (status != "running").then(|| "out".to_string()),
            output_truncated: false,
            ended_at: (status != "running").then(|| "2026-10-27T10:01:00Z".to_string()),
            finished_seq: seq,
            asks: Asks::default(),
            output_max: RESULT_MAX,
            art: Artifacts::default(),
            worktree: None,
            takeovers: vec![],
            isolation: "none".into(),
            ssh_keys: vec![],
        }
    }

    fn table(tasks: Vec<Task>) -> Tasks {
        let mut t = Tasks::default();
        for x in tasks {
            t.seq = t.seq.max(x.finished_seq);
            t.map.insert(x.id.clone(), x);
        }
        t.dirty = true;
        t
    }

    #[test]
    fn the_table_round_trips_with_its_policy_and_wall_clock_times() {
        let mut a = task("a1", "running", 0);
        a.kind = Kind::Agent {
            session_id: "c-1".into(),
        };
        a.asks = Asks {
            ask: vec!["normal".into()],
            never: vec!["git_push".into()],
            timeout: Duration::from_millis(60_000),
            waiting: BTreeMap::from([("n1".to_string(), 1_700_000_000_123)]),
            allow_tools: json!([{ "tool": "read" }, { "tool": "run", "command": ["cargo", "test"] }]),
            tools: vec![],
            roots: vec![PathBuf::from("/srv/work")],
        };
        a.art = Artifacts {
            todo: vec!["out.txt".into()],
            cap: 100,
            ..Default::default()
        };
        let mut b = task("b2", "failed", 7);
        b.reason_code = Some("a_newer_code");
        let back = Tasks::from_bytes(&table(vec![a, b]).to_bytes()).unwrap();
        assert_eq!(back.seq, 7);
        assert!(!back.dirty);
        let a = &back.map["a1"];
        assert_eq!(
            a.kind,
            Kind::Agent {
                session_id: "c-1".into()
            }
        );
        assert_eq!(a.status, "running");
        assert_eq!(
            a.deadline_ms, 1_800_000_000_000,
            "the deadline is the same wall-clock time"
        );
        assert_eq!(a.asks.waiting["n1"], 1_700_000_000_123);
        assert_eq!(a.asks.timeout, Duration::from_millis(60_000));
        assert_eq!(a.asks.never, vec!["git_push"]);
        // The tool rules are read back from what task.start gave.
        assert_eq!(
            a.asks.tools,
            vec![
                crate::task_tools::Rule::Read,
                crate::task_tools::Rule::Run(vec!["cargo".into(), "test".into()])
            ]
        );
        assert_eq!(a.art.todo, vec!["out.txt"]);
        let b = &back.map["b2"];
        assert_eq!(
            (b.status, b.reason_code, b.exit_code),
            ("failed", Some("a_newer_code"), Some(1))
        );
        assert_eq!(b.info()["output"], "out");
    }

    #[test]
    fn a_passed_deadline_stays_passed() {
        let mut t = task("late", "running", 0);
        t.deadline_ms = now_ms() - 1000;
        let back = Tasks::from_bytes(&table(vec![t]).to_bytes()).unwrap();
        assert!(back.map["late"].deadline_ms < now_ms());
    }

    #[test]
    fn the_table_is_bounded() {
        let mut list: Vec<Task> = (0..KEEP_FINISHED as u64 + 50)
            .map(|i| task(&format!("f{i}"), "done", i + 1))
            .collect();
        list.extend((0..MAX_RUNNING + 5).map(|i| task(&format!("r{i}"), "running", 0)));
        let mut t = table(list);
        t.trim();
        let back = Tasks::from_bytes(&t.to_bytes()).unwrap();
        assert_eq!(back.map.values().filter(|t| !t.running()).count(), KEEP_FINISHED);
        assert_eq!(back.running(), MAX_RUNNING);
        // The oldest finished went first.
        assert!(!back.map.contains_key("f0") && back.map.contains_key(&format!("f{}", KEEP_FINISHED + 49)));
    }

    #[test]
    fn collection_cut_off_by_a_restart_starts_again() {
        let mut t = task("art", "done", 3);
        t.art = Artifacts {
            todo: vec!["b.txt".into()],
            cap: 10,
            used: 2,
            done: vec![json!({ "path": "a.txt", "size": 2 })],
            since: Some(now_ms()),
            current: Some("c.txt".into()),
        };
        assert_eq!(t.info()["status"], "running");
        let back = Tasks::from_bytes(&table(vec![t]).to_bytes()).unwrap();
        let a = &back.map["art"].art;
        assert_eq!(a.todo, vec!["c.txt", "b.txt"]);
        assert_eq!((a.since, a.current.clone(), a.used, a.done.len()), (None, None, 2, 1));
    }

    #[test]
    fn a_missing_or_bad_file_is_an_empty_table_and_bad_tasks_are_skipped() {
        let d = tempfile::tempdir().unwrap();
        assert!(Tasks::load(d.path()).map.is_empty());
        for bad in [&b"{not json"[..], br#"{"version":99,"tasks":[]}"#, b""] {
            std::fs::write(d.path().join(FILE), bad).unwrap();
            assert!(Tasks::load(d.path()).map.is_empty());
        }
        let mut v: Value =
            serde_json::from_slice(&table(vec![task("ok", "running", 0), task("x", "done", 1)]).to_bytes()).unwrap();
        v["tasks"][1]["status"] = json!("exploded");
        v["tasks"].as_array_mut().unwrap().push(json!({ "id": "../x" }));
        std::fs::write(d.path().join(FILE), serde_json::to_vec(&v).unwrap()).unwrap();
        let t = Tasks::load(d.path());
        assert_eq!(t.map.keys().collect::<Vec<_>>(), vec!["ok"]);
    }

    #[test]
    fn saving_writes_a_private_file_only_when_changed() {
        use crate::platform::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let mut t = table(vec![task("s1", "running", 0)]);
        t.save(d.path());
        let path = d.path().join(FILE);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!t.dirty);
        std::fs::remove_file(&path).unwrap();
        t.save(d.path());
        assert!(!path.exists(), "nothing changed: nothing written");
        t.dirty = true;
        t.save(d.path());
        assert_eq!(Tasks::load(d.path()).map["s1"].id, "s1");
        // No secret value is ever part of the table.
        t.env.insert(
            "w1:s1".into(),
            vec![("TOKEN".into(), Zeroizing::new("sekrit-value".into()))],
        );
        t.dirty = true;
        t.save(d.path());
        assert!(!String::from_utf8(std::fs::read(&path).unwrap())
            .unwrap()
            .contains("sekrit-value"));
    }

    #[test]
    fn consent_keeps_valid_labels_only() {
        assert_eq!(consent(&[]), None);
        assert_eq!(consent(&["".into(), "Bad Label".into()]), None);
        let c = consent(&["CI".into(), "ci".into(), "macos".into()]).unwrap();
        assert_eq!(c.labels, vec!["ci".to_string(), "macos".to_string()]);
    }

    #[test]
    fn a_need_is_decided_by_its_class_and_never_wins() {
        let asks = Asks {
            ask: vec!["normal".into(), "install".into(), "git_push".into()],
            never: vec!["git_push".into(), "credentials".into()],
            ..Asks::default()
        };
        assert_eq!(asks.verdict(None), Verdict::Ask);
        assert_eq!(asks.verdict(Some("install")), Verdict::Ask);
        assert_eq!(asks.verdict(Some("git_push")), Verdict::Never);
        assert_eq!(asks.verdict(Some("credentials")), Verdict::Never);
        assert_eq!(asks.verdict(Some("network")), Verdict::Fail);
        assert_eq!(Asks::default().verdict(None), Verdict::Fail);
    }

    #[test]
    fn permission_classes_are_plain_names() {
        assert_eq!(classes(&json!({}), "ask_classes").unwrap(), Vec::<String>::new());
        assert_eq!(
            classes(&json!({"ask_classes": ["normal", "git_push"]}), "ask_classes").unwrap(),
            vec!["normal", "git_push"]
        );
        assert!(classes(&json!({"ask_classes": ["Git Push"]}), "ask_classes").is_err());
        assert!(classes(&json!({"ask_classes": [""]}), "ask_classes").is_err());
        assert!(classes(&json!({"ask_classes": vec!["a"; 9]}), "ask_classes").is_err());
    }

    #[test]
    fn task_ids_are_short_and_plain() {
        assert!(valid_task_id("a1-b_2"));
        assert!(!valid_task_id(""));
        assert!(!valid_task_id("../x"));
        assert!(!valid_task_id(&"a".repeat(65)));
    }

    #[test]
    fn programs_resolve_through_symlinks_to_the_list() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("tool");
        std::fs::write(&real, "#!/bin/sh\n").unwrap();
        let other = d.path().join("other");
        std::fs::write(&other, "#!/bin/sh\n").unwrap();
        let link = d.path().join("link");
        crate::platform::fs::symlink(&other, &link).unwrap();
        let allowed = vec![real.to_string_lossy().into_owned()];
        assert!(allowed_program(real.to_str().unwrap(), &allowed).is_ok());
        // A link to another program is that program.
        assert_eq!(
            allowed_program(link.to_str().unwrap(), &allowed).unwrap_err().code,
            "command_not_allowed"
        );
        // A relative path is never resolved against anything.
        assert_eq!(
            allowed_program("tool", &allowed).unwrap_err().code,
            "command_not_allowed"
        );
        // A link that names an allowed program is that program.
        let good = d.path().join("good");
        crate::platform::fs::symlink(&real, &good).unwrap();
        assert_eq!(
            allowed_program(good.to_str().unwrap(), &allowed).unwrap(),
            real.canonicalize().unwrap()
        );
    }

    #[test]
    fn work_folders_stay_under_a_root() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(d.path().join("rootless")).unwrap();
        let roots = vec![root.to_string_lossy().into_owned()];
        assert!(allowed_cwd(root.join("sub").to_str().unwrap(), &roots).is_ok());
        // `..` and a sibling whose name starts like the root are outside.
        let up = format!("{}/sub/../../rootless", root.display());
        assert_eq!(allowed_cwd(&up, &roots).unwrap_err().code, "cwd_not_allowed");
        let sib = d.path().join("rootless");
        assert_eq!(
            allowed_cwd(sib.to_str().unwrap(), &roots).unwrap_err().code,
            "cwd_not_allowed"
        );
        // A link inside the root that leads out is outside.
        let esc = root.join("esc");
        crate::platform::fs::symlink(d.path().join("rootless"), &esc).unwrap();
        assert_eq!(
            allowed_cwd(esc.to_str().unwrap(), &roots).unwrap_err().code,
            "cwd_not_allowed"
        );
    }

    #[test]
    fn artifact_paths_stay_inside_the_task_folder() {
        for ok in ["out.txt", "dist/app.tar.gz", ".env.example", "a/.b/c"] {
            assert!(valid_artifact_path(ok), "{ok}");
        }
        let long = "a".repeat(MAX_ARG_BYTES + 1);
        for bad in [
            "",
            "/etc/passwd",
            "a/",
            "a//b",
            "../x",
            "a/../b",
            "./a",
            "a/.",
            "a\\b",
            "a\0b",
            long.as_str(),
        ] {
            assert!(!valid_artifact_path(bad), "{bad:?}");
        }
    }

    #[test]
    fn artifact_params_need_a_cap_and_keep_the_output_limit() {
        assert_eq!(artifact_params(&json!({})).unwrap(), (vec![], 0, RESULT_MAX));
        let (l, cap, out) =
            artifact_params(&json!({ "artifacts": ["a.txt"], "max_artifact_bytes": 10, "max_output_bytes": 100 }))
                .unwrap();
        assert_eq!((l, cap, out), (vec!["a.txt".to_string()], 10, 100));
        let many: Vec<String> = (0..=MAX_ARTIFACTS).map(|i| format!("f{i}")).collect();
        for bad in [
            json!({ "artifacts": ["a.txt"] }),
            json!({ "artifacts": ["a.txt"], "max_artifact_bytes": 0 }),
            json!({ "artifacts": ["../a.txt"], "max_artifact_bytes": 10 }),
            json!({ "artifacts": "a.txt", "max_artifact_bytes": 10 }),
            json!({ "artifacts": many, "max_artifact_bytes": 10 }),
            json!({ "max_output_bytes": 0 }),
            json!({ "max_output_bytes": RESULT_MAX + 1 }),
        ] {
            assert_eq!(artifact_params(&bad).unwrap_err().code, "invalid_params", "{bad}");
        }
    }

    #[test]
    fn output_is_cut_to_its_newest_bytes_on_a_character() {
        assert_eq!(cut_tail("hello".into(), 10), ("hello".into(), false));
        assert_eq!(cut_tail("hello".into(), 3), ("llo".into(), true));
        assert_eq!(cut_tail("aé".into(), 1), ("".into(), true));
    }

    #[test]
    fn share_answers_become_artifact_entries() {
        let ok: ApiResult = Ok(json!({ "project": "p", "name": "a.txt", "size": 3, "sha256": "ab" }));
        assert_eq!(
            artifact_entry("a.txt", &ok),
            (
                json!({ "path": "a.txt", "project": "p", "name": "a.txt", "size": 3, "sha256": "ab" }),
                3
            )
        );
        for (code, why) in [
            ("file_not_found", "not_found"),
            ("file_too_large", "too_large"),
            ("file_refused", "file_refused"),
            ("invalid_params", "file_refused"),
            ("no_space", "file_refused"),
        ] {
            let r: ApiResult = Err(err(code, "x"));
            assert_eq!(artifact_entry("a", &r), (json!({ "path": "a", "refused": why }), 0));
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn a_worktree_repo_is_the_top_of_a_repository_under_the_roots() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("work");
        let repo = root.join("app");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        let roots = vec![root.to_string_lossy().into_owned()];
        let (real, name) = allowed_repo(&repo.to_string_lossy(), &roots).unwrap();
        assert_eq!(real, crate::worktree::canonical(&repo));
        assert_eq!(name, "app");
        let code = |r: &Path| allowed_repo(&r.to_string_lossy(), &roots).unwrap_err().code;
        // Not the top, not a repository at all.
        assert_eq!(code(&repo.join("sub")), "not_git_repo");
        std::fs::create_dir_all(root.join("plain")).unwrap();
        assert_eq!(code(&root.join("plain")), "not_git_repo");
        // A linked worktree is not a repository to branch from.
        git(&repo, &["worktree", "add", "-q", "-b", "side", "../linked"]);
        assert_eq!(code(&root.join("linked")), "not_git_repo");
        // Outside the roots, by path, by `..`, or through a symlink inside them.
        let outside = d.path().join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        git(&outside, &["init", "-q"]);
        assert_eq!(code(&outside), "repo_not_allowed");
        assert_eq!(code(&root.join("../elsewhere")), "repo_not_allowed");
        crate::platform::fs::symlink(&outside, root.join("link")).unwrap();
        assert_eq!(code(&root.join("link")), "repo_not_allowed");
        assert_eq!(code(&root.join("missing")), "repo_not_allowed");
        // A symlink to a repository inside the roots is that repository.
        crate::platform::fs::symlink(&repo, root.join("alias")).unwrap();
        assert_eq!(
            allowed_repo(&root.join("alias").to_string_lossy(), &roots).unwrap().0,
            real
        );
    }

    #[test]
    fn a_takeover_is_recorded_until_handed_back() {
        let mut t = task("k", "running", 0);
        assert!(!t.taken_over());
        let t0 = 1_800_000_000_000;
        assert!(t.take_over("Sam", Via::Explicit, t0));
        assert!(t.taken_over());
        // Typing while held keeps the one takeover.
        assert!(!t.take_over("control", Via::Activity, t0 + 1000));
        assert_eq!(t.takeovers.len(), 1);
        assert!(t.hand_back("2027-01-15T08:00:05Z".into()));
        assert!(!t.hand_back("2027-01-15T08:00:06Z".into()), "nothing open");
        let info = t.info();
        assert_eq!(
            info["takeovers"],
            json!([{ "by": "Sam", "at": crate::util::iso(t0), "until": "2027-01-15T08:00:05Z" }])
        );
        // An explicit one never goes idle; typing's does, at its last keystroke.
        assert!(t.take_over("control", Via::Activity, t0 + 10_000));
        assert!(!t.takeover_idle(t0 + 10_000 + TAKEOVER_IDLE_MS - 1));
        assert!(!t.take_over("control", Via::Activity, t0 + 20_000));
        assert!(t.takeover_idle(t0 + 20_000 + TAKEOVER_IDLE_MS));
        assert_eq!(
            t.takeovers[1].until.as_deref(),
            Some(crate::util::iso(t0 + 20_000).as_str())
        );
        assert!(t.take_over("Sam", Via::Explicit, t0 + 30_000));
        assert!(!t.takeover_idle(t0 + 30_000 + TAKEOVER_IDLE_MS * 10));
        // The task ending closes it.
        t.finish("done", None, None, 1);
        assert!(!t.taken_over());
        assert_eq!(t.takeovers[2].until, t.ended_at);
        assert!(
            !t.take_over("late", Via::Explicit, t0 + 40_000),
            "an ended task is not taken over"
        );
    }

    #[test]
    fn takeovers_are_capped_and_labelled() {
        let mut t = task("k", "running", 0);
        for i in 0..MAX_TAKEOVERS as u64 + 5 {
            t.take_over("control", Via::Activity, 1_800_000_000_000 + i * 1000);
            t.hand_back(crate::util::iso(1_800_000_000_000 + i * 1000 + 500));
        }
        assert_eq!(t.takeovers.len(), MAX_TAKEOVERS);
        assert_eq!(
            t.takeovers.last().unwrap().until.as_deref(),
            Some(crate::util::iso(1_800_000_000_000 + (MAX_TAKEOVERS as u64 + 4) * 1000 + 500).as_str()),
            "a later one extends the last"
        );
        assert_eq!(takeover_label(None), "a person");
        assert_eq!(takeover_label(Some("  ")), "a person");
        assert_eq!(takeover_label(Some("Sam\n")), "Sam");
        assert_eq!(takeover_label(Some(&"x".repeat(100))).chars().count(), 64);
    }

    #[test]
    fn worktree_and_takeovers_persist_and_old_tables_still_load() {
        let mut a = task("w1", "running", 0);
        a.worktree = Some(TaskWorktree {
            repo: "/srv/work/app".into(),
            path: "/srv/worktrees/app/task-w1".into(),
            branch: "task/w1".into(),
            base: "HEAD".into(),
            base_commit: "0123456789abcdef0123456789abcdef01234567".into(),
            head: None,
        });
        a.take_over("Sam", Via::Explicit, 1_800_000_000_000);
        a.take_over("control", Via::Activity, 1_800_000_001_000);
        let bytes = table(vec![a.clone()]).to_bytes();
        let back = Tasks::from_bytes(&bytes).unwrap();
        assert_eq!(back.map["w1"].worktree, a.worktree);
        assert_eq!(back.map["w1"].takeovers, a.takeovers);
        assert!(back.map["w1"].taken_over());
        // A table written before these fields loads with none.
        fn strip(v: &mut Value) {
            match v {
                Value::Object(m) => {
                    m.remove("worktree");
                    m.remove("takeovers");
                    m.values_mut().for_each(strip);
                }
                Value::Array(a) => a.iter_mut().for_each(strip),
                _ => {}
            }
        }
        let mut v: Value = serde_json::from_slice(&bytes).unwrap();
        strip(&mut v);
        let old = Tasks::from_bytes(&serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(old.map["w1"].worktree, None);
        assert!(old.map["w1"].takeovers.is_empty());
    }

    #[test]
    fn a_tasks_isolation_persists_and_old_tables_load_as_none() {
        let mut a = task("i1", "running", 0);
        a.isolation = "container".into();
        let bytes = table(vec![a]).to_bytes();
        let back = Tasks::from_bytes(&bytes).unwrap();
        assert_eq!(back.map["i1"].isolation, "container");
        assert_eq!(back.map["i1"].info()["isolation"], "container");
        let mut v: Value = serde_json::from_slice(&bytes).unwrap();
        let s = serde_json::to_string(&v).unwrap();
        assert!(s.contains("\"isolation\":\"container\""), "{s}");
        // Written before isolation: runs as the runner's user.
        fn strip(v: &mut Value) {
            match v {
                Value::Object(m) => {
                    m.remove("isolation");
                    m.values_mut().for_each(strip);
                }
                Value::Array(a) => a.iter_mut().for_each(strip),
                _ => {}
            }
        }
        strip(&mut v);
        let old = Tasks::from_bytes(&serde_json::to_vec(&v).unwrap()).unwrap();
        assert_eq!(old.map["i1"].isolation, "none");
    }
}
