//! The workflow engine on the runner (docs/protocol.md "Workflow runs",
//! docs/design/multi-agent-workflows.md §4.2): runs a team's steps in panes with
//! what the runner already has (worktrees, panes, agent launches, needs-you).
//!
//! Every side effect is preceded by a write of what is about to happen, and a
//! restart reads that back: crate::workflow::run has the table. Nothing that may
//! have reached an agent is ever done twice without a person saying so.
//!
//! The panes and worktrees come from [`super::plan::build`], the same function
//! the dry run answers from, with the run's number instead of `{run}`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tmuxedo_protocol::frames::AgentStatus;
use tmuxedo_protocol::frames::RunnerFrame;
use tmuxedo_protocol::needs::{NeedsOption, NeedsResponse, NeedsYou, RespondParams, MAX_OPTIONS, MAX_TEXT, MAX_TITLE};
use tmuxedo_protocol::role_set::{parse_role_set, RoleSet, RoleSetEntry};
use tmuxedo_protocol::roles::Role;
use tmuxedo_protocol::runs::{spend_cap_ok, PaneWorkflow, FEATURE_RUNS, RUN_ENDED, RUN_STARTED, RUN_STEP_CHANGED};
use tmuxedo_schema::repo_trust::{self, Closure, RepoRole};
use tmuxedo_schema::workflow::{self, Step, StepKind, Workflow};

use super::approval::{self, Approval, Approvals};
use super::run::{self, Branch, Gate, Node, Phase, RepoRef, Run, Source};
use crate::api::{err, ApiErr, ApiResult};
use crate::daemon::{Daemon, Internal};
use crate::events::Event;
use crate::log;
use crate::needs::{cut, MACHINE};
use crate::util::now_ms;
use crate::worktree;

/// Runner API methods answered here.
pub const METHODS: &[&str] = &[
    "workflow.start",
    "workflow.list",
    "workflow.get",
    "workflow.cancel",
    "workflow.repo_list",
    "workflow.approve",
];
/// How long a started agent may take to be ready for its prompt.
pub const AGENT_READY: Duration = Duration::from_secs(120);
/// After a restart, how long an agent's state may stay unclear before a person is asked.
pub const UNSURE_AFTER_RESTART: Duration = Duration::from_secs(120);
/// A screen says "idle" for a moment after a restart: this long before it counts.
const RESTORE_SETTLE: Duration = Duration::from_secs(10);
/// A status must hold this long before the prompt goes: a CLI's first idle isn't its input box yet.
const READY_SETTLE: Duration = Duration::from_millis(800);
/// The largest diff written; past it, the file says it was cut.
const MAX_DIFF_BYTES: u64 = 32 * 1024 * 1024;
const ITEM_PREFIX: &str = "wf-";
/// Ended runs told to a gateway at welcome.
const FRAMES_ENDED_ON_WELCOME: usize = 8;

/// The daemon's table of runs.
#[derive(Default)]
pub struct Workflows {
    pub runs: BTreeMap<String, Run>,
    /// Something moved: the next fast tick looks.
    pub dirty: bool,
    /// The items of what was on disk haven't been raised yet.
    raise_loaded: bool,
    /// Diffs being written off the loop.
    diffing: HashSet<(String, String, u32)>,
    /// pane → when it first looked ready for its prompt.
    ready_since: HashMap<String, Instant>,
    /// What this gateway connection was last sent of each run, and whether the
    /// run was still going then (one that ended changes no more).
    frames_sent: HashMap<String, (String, bool)>,
}

impl Workflows {
    /// The records, with what a restart means for each (crate::workflow::run).
    pub fn load(state_dir: &Path) -> Workflows {
        let mut runs = run::load_all(state_dir);
        let now = now_ms();
        for r in runs.values_mut() {
            if !r.is_active() {
                continue;
            }
            let before = r.clone();
            run::after_restart(r, now);
            if *r != before {
                if let Err(why) = run::save(state_dir, r) {
                    log!("workflow: run {}: {why}", r.id);
                }
            }
        }
        let active = runs.values().filter(|r| r.is_active()).count();
        if active > 0 {
            log!("workflow: {active} run(s) carried over from before the restart");
        }
        Workflows {
            dirty: !runs.is_empty(),
            raise_loaded: !runs.is_empty(),
            runs,
            ..Default::default()
        }
    }

    /// The run and branch a pane belongs to, while it can still change.
    fn of_pane(&self, pane: &str) -> Option<(String, String, u32)> {
        self.runs.values().filter(|r| r.is_active()).find_map(|r| {
            r.nodes.iter().find_map(|n| {
                n.branches
                    .iter()
                    .find(|b| b.pane_id.as_deref() == Some(pane) && !b.phase.finished())
                    .map(|b| (r.id.clone(), n.step_id.clone(), b.i))
            })
        })
    }

    pub fn has_pane(&self, pane: &str) -> bool {
        self.of_pane(pane).is_some()
    }
}

/// What a caller named to run.
struct Loaded {
    text: String,
    source: Source,
    /// Only for a repo file: whether this exact closure was approved.
    unapproved: bool,
    /// Only for a repo file: its closure and what its approval granted.
    repo: Option<RepoTrust>,
}

/// A repository team's closure (D-27) and what the person's approval of it granted.
pub(crate) struct RepoTrust {
    pub closure: Closure,
    /// The repository's roles in the closure, as a run gets them: each with
    /// only the secrets granted. They answer their ids before the library does.
    pub roles: Vec<RoleSetEntry>,
    /// Their names, for the checks.
    pub names: BTreeMap<String, String>,
    /// What the approval of this closure granted; nothing when there is none.
    pub grants: Vec<String>,
    pub approved: bool,
}

impl RepoTrust {
    /// The roles a run here uses: the library's, with the repository's over the same ids.
    pub fn overlay<'a>(trust: Option<&'a RepoTrust>, library: Vec<&'a RoleSetEntry>) -> Vec<&'a RoleSetEntry> {
        let Some(t) = trust else { return library };
        let mut out: Vec<&RoleSetEntry> = library
            .into_iter()
            .filter(|e| !t.closure.roles.contains(&e.role.id))
            .collect();
        out.extend(t.roles.iter());
        out
    }

    /// Secrets the closure's roles ask for and the approval didn't grant, as warnings.
    pub fn withheld_problems(&self) -> Vec<workflow::WorkflowProblem> {
        self.closure
            .withheld(&self.grants)
            .into_iter()
            .map(|(secret, ids)| {
                let who: Vec<&str> = ids
                    .iter()
                    .map(|id| self.names.get(id).map_or(id.as_str(), String::as_str))
                    .collect();
                workflow::WorkflowProblem::new(
                    workflow::Severity::Warning,
                    "secret_not_granted",
                    "",
                    format!(
                        "{} asks for {secret}, which wasn't granted when this team was approved. It runs without it.",
                        who.join(", ")
                    ),
                )
            })
            .collect()
    }
}

/// The closure of a repository's team file and its approval, if any.
fn repo_trust(
    store: &Approvals,
    repo_key: &str,
    rel: &str,
    text: &str,
    repo: &BTreeMap<String, RepoRole>,
    library: &BTreeMap<String, Role>,
) -> RepoTrust {
    let closure = match workflow::parse(text).workflow {
        Some(wf) => repo_trust::closure(&wf, text, repo, library),
        None => Closure::team_only(text),
    };
    let approval = store.find(repo_key, rel, &closure.hash);
    let grants = approval.map(|a| a.grants.clone()).unwrap_or_default();
    let roles = closure
        .roles
        .iter()
        .map(|id| {
            let r = &repo[id];
            let role = repo_trust::granted_role(&r.role, &grants);
            RoleSetEntry {
                // A ref is [A-Za-z0-9:_-] (role_set::ref_ok); the id names one file.
                r#ref: format!("repo:{id}"),
                version: 1,
                hash: repo_trust::sha256_hex(role.canonical().as_bytes()),
                builtin: false,
                role,
            }
        })
        .collect();
    let names = closure
        .roles
        .iter()
        .map(|id| (id.clone(), repo[id].role.name.clone()))
        .collect();
    RepoTrust {
        approved: approval.is_some(),
        closure,
        roles,
        names,
        grants,
    }
}

fn opt_str<'a>(p: &'a Value, k: &str) -> Option<&'a str> {
    p.get(k).and_then(Value::as_str).filter(|v| !v.is_empty())
}

fn run_id_param(p: &Value) -> Result<String, ApiErr> {
    match opt_str(p, "run_id") {
        Some(id) if run::valid_id(id) => Ok(id.to_string()),
        Some(_) => Err(err("invalid_params", "run_id is a number")),
        None => Err(err("invalid_params", "run_id is required")),
    }
}

/// `{inputs}` checked against what the team declares; defaults stay defaults.
/// A value of the wrong type or a name it doesn't declare is a mistake in
/// the request, so it stops here rather than running with something else.
pub fn checked_inputs(wf: &Workflow, given: &Map<String, Value>) -> Result<Map<String, Value>, ApiErr> {
    let mut out = Map::new();
    for (k, v) in given {
        let Some(input) = wf.inputs.get(k) else {
            return Err(err("invalid_params", format!("this team has no input {k}")));
        };
        let value = match (input.kind.as_str(), v) {
            ("int", Value::Number(n)) if n.is_u64() => v.clone(),
            ("int", Value::String(s)) => match s.trim().parse::<u64>() {
                Ok(n) => json!(n),
                Err(_) => return Err(err("invalid_params", format!("input {k} is a whole number"))),
            },
            ("int", _) => return Err(err("invalid_params", format!("input {k} is a whole number"))),
            (_, Value::String(_)) => v.clone(),
            (_, Value::Number(n)) => json!(n.to_string()),
            (_, Value::Bool(b)) => json!(b.to_string()),
            _ => return Err(err("invalid_params", format!("input {k} is text"))),
        };
        out.insert(k.clone(), value);
    }
    for (k, input) in &wf.inputs {
        if !out.contains_key(k) && input.default.is_none() {
            return Err(err("input_missing", format!("this team needs a value for {k}")));
        }
    }
    Ok(out)
}

/// A step's `needs_you` on a gate, in the words of an item.
fn gate_item(run: &Run, n: &Node, step: &Step, id: &str) -> NeedsYou {
    let g = n.gate.as_ref();
    let mode = g.map_or("approve", |g| g.mode.as_str());
    let title = step
        .title
        .clone()
        .unwrap_or_else(|| format!("{}: step {}", run.name, step.id));
    let stop = NeedsResponse::new("deny", "deny", "Stop the run", "stepup");
    let (kind, responses) = match mode {
        "reply" => (
            "question",
            vec![NeedsResponse::new("reply", "reply", "Answer", "stepup"), stop],
        ),
        "choose" => {
            let mut r = NeedsResponse::new("choose", "choose", "Choose", "stepup");
            r.options = Some(
                run::choices(run, step)
                    .into_iter()
                    .take(MAX_OPTIONS)
                    .map(|(id, label)| NeedsOption { id, label })
                    .collect(),
            );
            ("question", vec![r, stop])
        }
        _ => (
            "review",
            vec![NeedsResponse::new("approve", "approve", "Approve", "stepup"), stop],
        ),
    };
    core_item(
        id,
        kind,
        &title,
        json!({ "workflow": { "runId": run.id, "stepId": step.id, "name": run.name } }),
        responses,
        g.and_then(|g| g.opened_at.clone()),
    )
}

fn core_item(
    id: &str,
    kind: &str,
    title: &str,
    detail: Value,
    responses: Vec<NeedsResponse>,
    at: Option<String>,
) -> NeedsYou {
    NeedsYou {
        id: id.to_string(),
        pane_id: MACHINE.into(),
        chat_id: None,
        plugin: crate::needs_files::CORE_PLUGIN.into(),
        kind: kind.into(),
        title: cut(title, MAX_TITLE),
        detail: Some(detail),
        context: None,
        risk: "normal".into(),
        risk_class: None,
        why: None,
        responses,
        answer_via: "action".into(),
        fingerprint: None,
        source: "core".into(),
        created_at: at.unwrap_or_else(crate::util::iso_now),
        expires_at: None,
    }
}

fn interrupted_id(run: &str, step: &str, i: u32) -> String {
    format!("{ITEM_PREFIX}{run}-{step}-{i}-interrupted")
}

fn interrupted_text(reason: Option<&str>) -> &'static str {
    match reason {
        Some("restart_while_creating") => {
            "The runner restarted while this was being set up. A worktree or pane may exist. tmuxedo won't start it again on its own."
        }
        Some("restart_while_prompting") => {
            "The runner restarted while this agent was being given its prompt. It may be working on it. tmuxedo won't send it again on its own."
        }
        Some("process_lost") => {
            "This agent's process was lost in a restart, and it may have stopped partway. tmuxedo won't start it again on its own."
        }
        _ => "After a restart, tmuxedo can't tell whether this agent finished. Look at its pane, then say which.",
    }
}

/// Everything in a diff but its contents: git's own view of a work tree against
/// `base`, untracked files included, without touching the index or the tree.
fn write_diff(dir: &Path, base: &str, trust: bool, out: &Path) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
    let index = tmp.path().join("index");
    let git = || {
        let mut c = Command::new("git");
        if trust {
            c.arg("-c").arg(format!("safe.directory={}", dir.display()));
        }
        c.arg("-C")
            .arg(dir)
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_INDEX_FILE", &index)
            .stderr(Stdio::piped());
        c
    };
    for args in [vec!["read-tree", "HEAD"], vec!["add", "-A"]] {
        let o = git().args(&args).output().map_err(|e| e.to_string())?;
        if !o.status.success() {
            return Err(String::from_utf8_lossy(&o.stderr).trim().to_string());
        }
    }
    let mut child = git()
        .args(["diff", "--cached", "--no-color", "--no-ext-diff", base])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut from = child.stdout.take().ok_or("no output")?;
    let part = out.with_extension("diff.part");
    let mut to = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&part)
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        crate::platform::set_file_mode(&to, 0o600).map_err(|e| e.to_string())?;
    }
    let mut buf = vec![0u8; 64 * 1024];
    let mut left = MAX_DIFF_BYTES;
    let mut cut = false;
    loop {
        let n = from.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        if n as u64 > left {
            to.write_all(&buf[..left as usize]).map_err(|e| e.to_string())?;
            cut = true;
            break;
        }
        to.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        left -= n as u64;
    }
    drop(from);
    if cut {
        let _ = child.kill();
        let note = format!("\n# tmuxedo: this diff was cut at {MAX_DIFF_BYTES} bytes\n");
        to.write_all(note.as_bytes()).map_err(|e| e.to_string())?;
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if !cut && !status.success() {
        let _ = std::fs::remove_file(&part);
        return Err(format!("git diff failed with {status}"));
    }
    to.sync_all().map_err(|e| e.to_string())?;
    std::fs::rename(&part, out).map_err(|e| e.to_string())
}

/// The signature events are told from: a node's status and its branches' words.
fn node_sig(n: &Node) -> String {
    let mut s = format!("{}|{}", n.step_id, n.status);
    for b in &n.branches {
        s.push_str(&format!("|{}:{}:{}", b.i, b.status, b.pane_id.as_deref().unwrap_or("")));
    }
    s
}

fn node_event(run: &str, n: &Node) -> Value {
    let branches: Vec<Value> = n
        .branches
        .iter()
        .map(|b| {
            json!({
                "i": b.i, "status": b.status, "paneId": b.pane_id, "worktree": b.worktree,
                "plugin": b.plugin, "since": b.since, "reason": b.reason, "diffPath": b.diff_path,
            })
        })
        .collect();
    let mut v = json!({ "runId": run, "stepId": n.step_id, "kind": n.kind, "status": n.status, "branches": branches });
    if let Some(r) = &n.reason {
        v["reason"] = json!(r);
    }
    if let Some(i) = &n.gate_item_id {
        v["gateItemId"] = json!(i);
    }
    v
}

fn snapshot_set(run: &Run) -> Option<RoleSet> {
    let refs: Vec<Value> = run
        .roles
        .as_array()?
        .iter()
        .filter_map(|r| r.get("ref").cloned())
        .collect();
    parse_role_set(&json!({ "v": 1, "roles": run.roles, "machine": refs, "projects": {} }))
}

impl Daemon {
    pub(crate) async fn workflow_request(&mut self, method: &str, p: &Value) -> ApiResult {
        match method {
            "workflow.start" => self.workflow_start(p).await,
            "workflow.list" => {
                let mut runs: Vec<&Run> = self.workflows.runs.values().collect();
                runs.sort_by_key(|r| std::cmp::Reverse(r.id.parse::<u64>().unwrap_or(0)));
                let list: Vec<Value> = runs.iter().take(200).map(|r| r.summary()).collect();
                Ok(json!({ "type": "workflow_list", "runs": list }))
            }
            "workflow.get" => {
                let id = run_id_param(p)?;
                let r = self
                    .workflows
                    .runs
                    .get(&id)
                    .ok_or_else(|| err("workflow_run_not_found", format!("no run {id}")))?;
                let whole = p["include_text"].as_bool() == Some(true);
                Ok(json!({ "type": "workflow_run", "run": r.view(whole) }))
            }
            "workflow.cancel" => self.workflow_cancel(p).await,
            "workflow.repo_list" => self.workflow_repo_list(p),
            "workflow.approve" => self.workflow_approve(p),
            m => Err(err("unknown_method", m)),
        }
    }

    // ── what to run ──────────────────────────────────────────────────────

    fn workflow_config_dir(&self) -> PathBuf {
        Path::new(&self.opts.home).join(".config/tmuxedo/workflows")
    }

    /// A file named by a caller, as a source.
    fn workflow_file(&self, path: &Path, trust: bool) -> Result<Loaded, ApiErr> {
        let parent = path.parent().unwrap_or(Path::new("/"));
        // Your own folder is yours, even if you keep it in a dotfiles repository.
        let own = worktree::canonical(parent).starts_with(worktree::canonical(&self.workflow_config_dir()));
        let space = if own { None } else { worktree::space(parent, trust) };
        // In a repository git won't open (someone else's, not trusted): that it can't
        // be read as one doesn't make its files the caller's own.
        if space.is_none() && !own && parent.ancestors().any(|a| a.join(".git").exists()) {
            return Err(err(
                "repository_not_trusted",
                "This file is in a repository Git won't open for this user, so it can't be checked or approved.",
            ));
        }
        if let Some(space) = space {
            let root = worktree::canonical(&space.repo_root);
            let rel = worktree::canonical(parent)
                .strip_prefix(&root)
                .map(|p| p.to_path_buf())
                .map_err(|_| err("invalid_request", "that file isn't inside its repository"))?
                .join(path.file_name().unwrap_or_default());
            let rel = rel.to_string_lossy().into_owned();
            let bytes = approval::read_repo_file(&root, &rel).map_err(|m| err("invalid_request", m))?;
            let text = String::from_utf8(bytes).map_err(|_| err("invalid_request", "the team file isn't text"))?;
            let (repo_roles, _) = approval::list_repo_roles(&root);
            let library = self.library_roles(Some(parent.to_string_lossy().as_ref()));
            let store = Approvals::load(&self.opts.state_dir);
            let trust = repo_trust(&store, &space.key, &rel, &text, &repo_roles, &library);
            return Ok(Loaded {
                text,
                source: Source {
                    kind: "repo".into(),
                    repo_key: Some(space.key),
                    path: Some(rel),
                    hash: trust.closure.hash.clone(),
                },
                unapproved: !trust.approved,
                repo: Some(trust),
            });
        }
        // Outside any repository: the caller's own file, as if they had pasted it.
        let m = path
            .symlink_metadata()
            .map_err(|_| err("invalid_request", format!("{} not found", path.display())))?;
        if !m.is_file() || m.len() > workflow::MAX_WORKFLOW_BYTES as u64 {
            return Err(err("invalid_request", format!("{} isn't a team file", path.display())));
        }
        let text = std::fs::read_to_string(path).map_err(|e| err("invalid_request", e.to_string()))?;
        let hash = approval::hash(text.as_bytes());
        Ok(Loaded {
            text,
            source: Source {
                kind: "library".into(),
                repo_key: None,
                path: None,
                hash,
            },
            unapproved: false,
            repo: None,
        })
    }

    /// `{text}`, `{path}` or `{name}`: the team and where it came from.
    fn workflow_load(&self, p: &Value, trust: bool) -> Result<Loaded, ApiErr> {
        let (text, path, name) = (p["text"].as_str(), opt_str(p, "path"), opt_str(p, "name"));
        if [text.is_some(), path.is_some(), name.is_some()]
            .iter()
            .filter(|b| **b)
            .count()
            > 1
        {
            return Err(err("invalid_request", "give one of text, path or name"));
        }
        if let Some(text) = text {
            return Ok(Loaded {
                text: text.to_string(),
                source: Source {
                    kind: "library".into(),
                    repo_key: None,
                    path: None,
                    hash: approval::hash(text.as_bytes()),
                },
                unapproved: false,
                repo: None,
            });
        }
        let folder = self.plan_folder(p);
        if let Some(path) = path {
            let mut full = worktree::expand_tilde(path, &self.opts.home);
            if !full.is_absolute() {
                let base = folder.ok_or_else(|| err("invalid_request", "a relative path needs cwd"))?;
                // From the top of the repository, as `workflow.repo_list` names them.
                let top = worktree::space(Path::new(&base), trust).map(|s| s.repo_root);
                full = top.unwrap_or_else(|| PathBuf::from(&base)).join(full);
            }
            return self.workflow_file(&full, trust);
        }
        let Some(name) = name else {
            return Err(err("invalid_params", "text, path or name is required"));
        };
        let plain = name.len() <= 80
            && !name.starts_with('.')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        if !plain {
            return Err(err("invalid_params", "a team's name is letters, digits, ., _ and -"));
        }
        // Your own file first: a repository can't take a name from you.
        let own = self.workflow_config_dir().join(format!("{name}.toml"));
        if own.symlink_metadata().is_ok() {
            return self.workflow_file(&own, trust);
        }
        if let Some(space) = folder.as_deref().and_then(|f| worktree::space(Path::new(f), trust)) {
            for dir in approval::REPO_DIRS {
                let file = worktree::canonical(&space.repo_root)
                    .join(dir)
                    .join(format!("{name}.toml"));
                if file.symlink_metadata().is_ok() {
                    return self.workflow_file(&file, trust);
                }
            }
        }
        Err(err("workflow_not_found", format!("no team called {name} here")))
    }

    /// The repository's teams, whether each is approved, and what to compare it with.
    fn workflow_repo_list(&self, p: &Value) -> ApiResult {
        let trust = p["trust_repository"].as_bool() == Some(true);
        let folder = self.plan_folder(p).ok_or_else(|| {
            err(
                "invalid_request",
                "cwd or workspace_id is required when no workspace is active",
            )
        })?;
        let space = worktree::space(Path::new(&folder), trust)
            .ok_or_else(|| err("not_git_worktree", "this folder isn't in a Git repository"))?;
        let root = worktree::canonical(&space.repo_root);
        let store = Approvals::load(&self.opts.state_dir);
        let (repo_roles, role_problems) = approval::list_repo_roles(&root);
        let library = self.library_roles(Some(folder.as_str()));
        let mut files = Vec::new();
        for rel in approval::list_repo_files(&root) {
            let Ok(bytes) = approval::read_repo_file(&root, &rel) else {
                continue;
            };
            let Ok(text) = String::from_utf8(bytes) else { continue };
            let parsed = workflow::parse(&text);
            let t = repo_trust(&store, &space.key, &rel, &text, &repo_roles, &library);
            let roles: Vec<Value> = t
                .closure
                .roles
                .iter()
                .map(|id| {
                    let r = &repo_roles[id];
                    let doc: Value = serde_json::from_str(&r.role.canonical()).unwrap_or(Value::Null);
                    json!({ "id": id, "path": r.path, "hash": r.hash, "text": r.text, "role": doc })
                })
                .collect();
            let mut f = json!({
                "path": rel,
                "name": parsed.workflow.as_ref().map(|w| w.name.clone()),
                "hash": t.closure.hash,
                "fileHash": t.closure.team_hash,
                "approved": t.approved,
                "text": text,
                "roles": roles,
                "library": t.closure.library,
                "missing": t.closure.missing,
                "secrets": t.closure.to_json()["secrets"],
            });
            if t.approved {
                f["grants"] = json!(t.grants);
            }
            if let Some(last) = store.last(&space.key, &rel).filter(|l| l.hash != t.closure.hash) {
                f["previous"] = json!({
                    "hash": last.hash, "text": last.text, "roles": last.roles,
                    "grants": last.grants, "approvedAt": last.approved_at,
                });
            }
            files.push(f);
        }
        let role_problems: Vec<Value> = role_problems
            .iter()
            .map(|p| json!({ "path": p.path, "message": p.message }))
            .collect();
        Ok(json!({
            "type": "workflow_repo_list",
            "repo_key": space.key,
            "repo_root": root,
            "files": files,
            "role_problems": role_problems,
        }))
    }

    /// Approve one version of a repo's team: the caller states the closure
    /// hash it reviewed, which must still be the closure's, and each secret
    /// it grants (`grants`, required, may be empty): approving grants none.
    fn workflow_approve(&self, p: &Value) -> ApiResult {
        let trust = p["trust_repository"].as_bool() == Some(true);
        let path = opt_str(p, "path").ok_or_else(|| err("invalid_params", "path is required"))?;
        let want = opt_str(p, "hash").ok_or_else(|| err("invalid_params", "hash is required"))?;
        let grants: Vec<String> = match p.get("grants") {
            Some(Value::Array(a)) if a.len() <= 64 => a
                .iter()
                .map(|g| g.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| err("invalid_params", "grants is a list of secret names"))?,
            Some(_) => return Err(err("invalid_params", "grants is a list of secret names")),
            None => {
                return Err(err(
                    "invalid_params",
                    "grants is required: name each secret you grant this team, or none",
                ))
            }
        };
        let folder = self.plan_folder(p).ok_or_else(|| {
            err(
                "invalid_request",
                "cwd or workspace_id is required when no workspace is active",
            )
        })?;
        let space = worktree::space(Path::new(&folder), trust)
            .ok_or_else(|| err("not_git_worktree", "this folder isn't in a Git repository"))?;
        let root = worktree::canonical(&space.repo_root);
        let bytes = approval::read_repo_file(&root, path).map_err(|m| err("invalid_request", m))?;
        let text = String::from_utf8(bytes).map_err(|_| err("invalid_request", "the team file isn't text"))?;
        let (repo_roles, _) = approval::list_repo_roles(&root);
        let library = self.library_roles(Some(folder.as_str()));
        let state_dir = &self.opts.state_dir;
        let mut store = Approvals::load(state_dir);
        let t = repo_trust(&store, &space.key, path, &text, &repo_roles, &library);
        let hash = t.closure.hash.clone();
        if hash != want {
            return Err(err(
                "hash_changed",
                "This team or one of its roles has changed since it was reviewed. Review it again.",
            ));
        }
        let unknown = t.closure.unknown_grants(&grants);
        if !unknown.is_empty() {
            return Err(err(
                "secret_not_asked",
                format!(
                    "This team doesn't ask for {}, so it can't be granted.",
                    unknown.join(", ")
                ),
            ));
        }
        let mut grants = grants;
        grants.sort();
        grants.dedup();
        let roles = t
            .closure
            .roles
            .iter()
            .map(|id| (repo_roles[id].path.clone(), repo_roles[id].text.clone()))
            .collect();
        store.add(Approval {
            repo_key: space.key.clone(),
            path: path.to_string(),
            hash: hash.clone(),
            approved_at: crate::util::iso_now(),
            text,
            grants: grants.clone(),
            roles,
        });
        store.save(state_dir).map_err(|m| err("internal", m))?;
        // Names only: a secret's name is no secret, and the log says what was granted.
        log!(
            "workflow: approved a repo team, version {} ({} roles, granted {:?})",
            &hash[..12],
            t.closure.roles.len(),
            grants
        );
        Ok(json!({ "type": "workflow_approved", "path": path, "hash": hash, "grants": grants }))
    }

    /// `workflow.plan`, for a text or a file.
    pub(crate) fn workflow_plan(&self, p: &Value) -> ApiResult {
        let trust = p["trust_repository"].as_bool() == Some(true);
        let loaded = self.workflow_load(p, trust)?;
        let inputs = match p.get("inputs") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(o)) => o.clone(),
            Some(_) => return Err(err("invalid_params", "inputs must be an object")),
        };
        let mut a = self.plan_answer(p, &loaded.text, inputs, None, loaded.unapproved, loaded.repo.as_ref())?;
        a["source"] = json!(loaded.source);
        Ok(a)
    }

    // ── starting ─────────────────────────────────────────────────────────

    async fn workflow_start(&mut self, p: &Value) -> ApiResult {
        // Observe-only means nothing new runs here, from anyone.
        if self.opts.guardrails.observe_only {
            return Err(err("observe_only", "this machine is observe-only"));
        }
        // A full machine starts no team (each step's agent meets the limit again as it starts).
        self.session_check()?;
        let trust = p["trust_repository"].as_bool() == Some(true);
        let loaded = self.workflow_load(p, trust)?;
        if loaded.unapproved {
            return Err(err(
                "workflow_not_approved",
                format!(
                    "This team comes from a repository and this version ({}) hasn't been approved. Review and approve it to run it.",
                    &loaded.source.hash[..12]
                ),
            ));
        }
        let parsed = workflow::parse(&loaded.text);
        let Some(wf) = parsed.workflow.clone() else {
            let why = parsed
                .problems
                .first()
                .map_or("It can't be read.", |x| x.message.as_str());
            return Err(err("workflow_invalid", why));
        };
        let active = self.workflows.runs.values().filter(|r| r.is_active()).count();
        if active >= run::MAX_ACTIVE {
            return Err(err(
                "limit_reached",
                format!("{} runs already go here", run::MAX_ACTIVE),
            ));
        }
        let given = match p.get("inputs") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(o)) => o.clone(),
            Some(_) => return Err(err("invalid_params", "inputs must be an object")),
        };
        let inputs = checked_inputs(&wf, &given)?;
        // The run's own spend cap, over the team's.
        let cap = match p.get("spend_cap_usd") {
            None | Some(Value::Null) => None,
            Some(v) => Some(v.as_f64().filter(|c| spend_cap_ok(*c)).ok_or_else(|| {
                err(
                    "invalid_params",
                    "spend_cap_usd must be a number of dollars above 0 and at most 100000",
                )
            })?),
        };
        let id = run::peek_next(&self.opts.state_dir).to_string();
        // The same answer a dry run gives, with this run's number: what it lists is what is made.
        let plan = self.plan_answer(p, &loaded.text, inputs.clone(), Some(&id), false, loaded.repo.as_ref())?;
        if plan["can_run"] != json!(true) {
            let problems = plan["problems"].as_array().cloned().unwrap_or_default();
            let blocking: Vec<&Value> = problems
                .iter()
                .filter(|x| matches!(x["severity"].as_str(), Some("error" | "blocks_run")))
                .collect();
            let first = blocking
                .first()
                .and_then(|x| x["code"].as_str())
                .unwrap_or("workflow_refused");
            let said: Vec<&str> = blocking.iter().filter_map(|x| x["message"].as_str()).collect();
            return Err(err(first, said.join(" ")));
        }
        // Every role, whole (D-26): nothing later reads the library.
        let role_set = crate::role_set::load(&self.opts.state_dir);
        let folder = self.plan_folder(p);
        let keys = role_set.as_ref().map(crate::role_set::keys).unwrap_or_default();
        let project = folder
            .as_deref()
            .and_then(|c| self.projects.project_for(Path::new(c), &self.delivery.machine, &keys));
        let effective = role_set
            .as_ref()
            .map(|s| s.effective(project.as_deref()))
            .unwrap_or_default();
        // A repository's roles as approved, each with only the secrets granted.
        let effective = RepoTrust::overlay(loaded.repo.as_ref(), effective);
        let snap = super::snapshot::snapshot(&wf, &loaded.text, &effective).map_err(|gaps| {
            err(
                "role_unavailable",
                format!("This team's roles aren't all here: {gaps:?}"),
            )
        })?;
        let mut record = run::new_record(id.clone(), &wf, &loaded.text, inputs, &snap, loaded.source);
        if let Some(cap) = cap {
            record.spend_cap_usd = Some(cap);
        }
        record.folder = folder;
        record.trust = trust;
        let wants_repo = wf.steps.iter().any(|s| s.worktree.is_some());
        if wants_repo {
            let src = self.worktree_source(p, trust)?;
            let base =
                worktree::commit_of(&src.repo_root, "HEAD", trust).map_err(|m| err("worktree_create_failed", m))?;
            record.repo = Some(RepoRef {
                root: src.repo_root.display().to_string(),
                name: src.repo_name.clone(),
                base_commit: base,
            });
        }
        record.nodes = nodes_from_plan(&wf, &plan);
        if let Some(pane) = plan["panes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|x| x["plugin"].is_null())
        {
            return Err(err(
                "cli_not_installed",
                format!(
                    "No agent CLI is ready on this machine for step {}.",
                    pane["step"].as_str().unwrap_or("?")
                ),
            ));
        }
        run::save(&self.opts.state_dir, &record).map_err(|m| err("internal", m))?;
        if let Ok(n) = id.parse() {
            let _ = run::take(&self.opts.state_dir, n);
        }
        log!("workflow: run {id} started ({} steps)", record.nodes.len());
        let view = record.view(false);
        let nodes: Vec<Value> = record.nodes.iter().map(|n| node_event(&id, n)).collect();
        let data = json!({
            "runId": id, "name": record.name, "teamHash": record.team_hash,
            "source": record.source.kind, "nodes": nodes,
        });
        self.workflows.runs.insert(id.clone(), record);
        self.workflows.dirty = true;
        self.send_event("", RUN_STARTED, data.clone()).await;
        self.emit(Event::new(RUN_STARTED, data));
        self.workflow_send_frames().await;
        Ok(json!({
            "type": "workflow_started",
            "run": view,
            "panes": plan["panes"],
            "worktrees": plan["worktrees"],
            "files": plan["files"],
            "memory": plan["memory"],
            "problems": plan["problems"],
        }))
    }

    // ── the tick ─────────────────────────────────────────────────────────

    /// Move every going run as far as it can go now.
    pub(crate) async fn workflow_tick(&mut self) {
        self.workflows.dirty = false;
        let ids: Vec<String> = self
            .workflows
            .runs
            .values()
            .filter(|r| r.is_active())
            .map(|r| r.id.clone())
            .collect();
        let mut moved = false;
        for id in ids {
            moved |= self.workflow_advance(&id).await;
        }
        if moved {
            run::trim(&self.opts.state_dir, &mut self.workflows.runs);
        }
        if moved || std::mem::take(&mut self.workflows.raise_loaded) {
            self.needs_sync(MACHINE).await;
        }
        self.workflow_send_frames().await;
    }

    /// `run` frames for what changed since the gateway last heard. A branch
    /// can change between ticks, so this compares the frame, not the steps.
    async fn workflow_send_frames(&mut self) {
        if !self.wire.gateway_features.iter().any(|f| f == FEATURE_RUNS) || !self.gateway_ready() {
            return;
        }
        let mut out = vec![];
        for r in self.workflows.runs.values() {
            let active = r.is_active();
            let sent = self.workflows.frames_sent.get(&r.id);
            // Ended before this connection (the resend picks those), or told already that it ended.
            if !active && sent.is_none_or(|(_, was_active)| !was_active) {
                continue;
            }
            let f = r.frame();
            let text = serde_json::to_string(&f).unwrap_or_default();
            if sent.is_some_and(|(t, _)| *t == text) {
                continue;
            }
            out.push((r.id.clone(), text, active, f));
        }
        for (id, text, active, f) in out {
            self.workflows.frames_sent.insert(id, (text, active));
            self.send_frame(RunnerFrame::Run(Box::new(f))).await;
        }
    }

    /// After `welcome`: what's going and the newest that ended (a gateway keeps
    /// them for late joiners; older ones are in `workflow.list`).
    pub(crate) async fn workflow_frames_resend(&mut self) {
        self.workflows.frames_sent.clear();
        if !self.wire.gateway_features.iter().any(|f| f == FEATURE_RUNS) {
            return;
        }
        let mut ended: Vec<&Run> = self.workflows.runs.values().filter(|r| !r.is_active()).collect();
        ended.sort_by_key(|r| std::cmp::Reverse(r.id.parse::<u64>().unwrap_or(0)));
        let frames: Vec<_> = ended
            .into_iter()
            .take(FRAMES_ENDED_ON_WELCOME)
            .map(|r| (r.id.clone(), r.frame()))
            .collect();
        for (id, f) in frames {
            let text = serde_json::to_string(&f).unwrap_or_default();
            self.workflows.frames_sent.insert(id, (text, false));
            self.send_frame(RunnerFrame::Run(Box::new(f))).await;
        }
        self.workflow_send_frames().await;
    }

    fn workflow_save(&self, run: &Run) {
        if let Err(why) = run::save(&self.opts.state_dir, run) {
            log!("workflow: run {}: could not write its record: {why}", run.id);
        }
    }

    async fn workflow_advance(&mut self, id: &str) -> bool {
        let Some(mut r) = self.workflows.runs.get(id).cloned() else {
            return false;
        };
        let parsed = workflow::parse(&r.text);
        let Some(wf) = parsed.workflow else {
            // Only an edited record gets here: don't guess what it meant.
            log!("workflow: run {id}: its team can't be read any more");
            r.reason = Some("record_unreadable".into());
            run::finish(&mut r, "failed");
            self.workflow_save(&r);
            self.workflows.runs.insert(id.to_string(), r);
            return true;
        };
        let before: Vec<String> = r.nodes.iter().map(node_sig).collect();
        let was = r.clone();
        self.workflow_observe(&mut r, &wf).await;
        // The spend cap (docs/design/multi-agent-workflows.md §4.4): what the run's
        // API-key agents reported reached it, so nothing more is spent.
        if r.over_cap() {
            log!("workflow: run {id}: its spend cap is reached");
            r.reason = Some("spend_cap".into());
            self.workflow_stop(&mut r, "failed");
        }
        for _ in 0..=r.nodes.len() {
            if !r.is_active() {
                break;
            }
            let s = run::settle(&mut r, &wf);
            if s.stop {
                self.workflow_stop(&mut r, "failed");
                break;
            }
            for step in &s.start {
                self.workflow_begin_step(&mut r, step).await;
            }
            if !r.is_active() {
                break;
            }
        }
        self.workflow_raise_items(&mut r, &wf);
        let changed = r != was;
        if changed {
            self.workflow_save(&r);
        }
        let ended = !r.is_active();
        let events: Vec<Value> = r
            .nodes
            .iter()
            .enumerate()
            .filter(|(i, n)| before.get(*i) != Some(&node_sig(n)))
            .map(|(_, n)| node_event(id, n))
            .collect();
        let end = ended.then(|| json!({ "runId": id, "status": r.status, "reason": r.reason }));
        self.workflows.runs.insert(id.to_string(), r);
        for e in events {
            self.send_event("", RUN_STEP_CHANGED, e.clone()).await;
            self.emit(Event::new(RUN_STEP_CHANGED, e));
        }
        if let Some(e) = end {
            log!("workflow: run {id} ended: {}", e["status"].as_str().unwrap_or(""));
            self.send_event("", RUN_ENDED, e.clone()).await;
            self.emit(Event::new(RUN_ENDED, e));
        }
        changed
    }

    /// Item ids for gates whose turn has come, and reviews of finished steps.
    fn workflow_raise_items(&self, r: &mut Run, wf: &Workflow) {
        let id = r.id.clone();
        for n in &mut r.nodes {
            if n.kind == "gate" && n.status == "blocked" && n.gate_item_id.is_none() {
                n.gate_item_id = Some(format!("{ITEM_PREFIX}{id}-{}", n.step_id));
            }
            let reviewed = wf
                .steps
                .iter()
                .any(|s| s.id == n.step_id && s.kind == StepKind::Agent && s.needs_you.as_deref() == Some("review"));
            if reviewed && n.status == "done" && !n.review_raised {
                n.review_raised = true;
                n.review_item_id = Some(format!("{ITEM_PREFIX}{id}-{}-review", n.step_id));
                n.review_opened_at = Some(crate::util::iso_now());
            }
        }
    }

    /// The agent status, kind and change numbers of a pane; none once it's closed
    /// (a closed pane's process can end, and its agent with it, a moment before
    /// the pane itself is gone: that is a pane closed, not an agent that exited).
    fn workflow_look(&self, pane: &str) -> Option<Look> {
        let rt = self.panes.get(pane).filter(|rt| !rt.closing)?;
        Some(Look {
            alive: rt.alive,
            status: rt.track.effective,
            source: rt.track.source,
            has_agent: rt.track.kind().is_some(),
            started: rt.track.reported.is_some() || rt.track.process_kind.is_some(),
            seq: rt.track.state_change_seq,
            completion: rt.track.completion_seq,
        })
    }

    /// What happened in the panes since the last look, branch by branch.
    async fn workflow_observe(&mut self, r: &mut Run, wf: &Workflow) {
        let now = now_ms();
        let unsure = self.opts.workflow_unsure.as_millis() as u64;
        let ready_limit = self.opts.workflow_agent_ready.as_millis() as u64;
        for ni in 0..r.nodes.len() {
            if r.nodes[ni].kind != "agent" {
                continue;
            }
            let Some(step) = wf.steps.iter().find(|s| s.id == r.nodes[ni].step_id).cloned() else {
                continue;
            };
            for bi in 0..r.nodes[ni].branches.len() {
                let phase = r.nodes[ni].branches[bi].phase;
                if !matches!(
                    phase,
                    Phase::Opened
                        | Phase::Launching
                        | Phase::Prompting
                        | Phase::Working
                        | Phase::Diffing
                        | Phase::Interrupted
                ) {
                    continue;
                }
                if phase == Phase::Diffing {
                    self.workflow_diff(r, ni, bi);
                    continue;
                }
                let pane = r.nodes[ni].branches[bi].pane_id.clone().unwrap_or_default();
                let look = self.workflow_look(&pane);
                if phase == Phase::Interrupted {
                    // Only "can't tell" clears on its own, and only on the agent's own word.
                    let unsure_one = r.nodes[ni].branches[bi].reason.as_deref() == Some("unsure_after_restart");
                    if let (true, Some(l)) = (unsure_one, &look) {
                        if l.source == tmuxedo_protocol::frames::AgentSource::Reported {
                            let b = &mut r.nodes[ni].branches[bi];
                            b.reason = None;
                            b.item_opened_at = None;
                            b.set(Phase::Working);
                            b.restored_at_ms = Some(now);
                        }
                    }
                    continue;
                }
                let Some(l) = look else {
                    // Its pane closed: whatever it was doing, nothing more will come.
                    r.nodes[ni].branches[bi].fail("pane_gone");
                    continue;
                };
                match phase {
                    Phase::Opened => {
                        if !l.alive {
                            self.workflows.dirty = true;
                            continue;
                        }
                        r.nodes[ni].branches[bi].set(Phase::Launching);
                        r.nodes[ni].branches[bi].launched_at_ms = Some(now);
                        // Written first: this line is never typed twice.
                        self.workflow_save(r);
                        let b = r.nodes[ni].branches[bi].clone();
                        if let Err(e) = self.workflow_launch(r, &step, &b, &pane).await {
                            log!("workflow: run {}: {}: {}", r.id, step.id, e.message);
                            r.nodes[ni].branches[bi].fail(&e.code);
                        }
                    }
                    Phase::Launching => {
                        let b = &mut r.nodes[ni].branches[bi];
                        b.status = if l.status == AgentStatus::Blocked {
                            "blocked".into()
                        } else {
                            Phase::Launching.status().into()
                        };
                        let waited = now.saturating_sub(b.launched_at_ms.unwrap_or(now));
                        let ready = l.started && matches!(l.status, AgentStatus::Idle | AgentStatus::Done);
                        if !ready {
                            self.workflows.ready_since.remove(&pane);
                            // A dialog at start is someone's to answer: the clock waits for them.
                            if l.status != AgentStatus::Blocked && waited > ready_limit {
                                b.fail("agent_not_ready");
                            }
                            continue;
                        }
                        let since = *self
                            .workflows
                            .ready_since
                            .entry(pane.clone())
                            .or_insert_with(Instant::now);
                        if since.elapsed() < READY_SETTLE {
                            self.workflows.dirty = true;
                            continue;
                        }
                        self.workflows.ready_since.remove(&pane);
                        b.set(Phase::Prompting);
                        // Written first: if this is the last thing a runner does, the next
                        // one knows the agent may have its prompt and won't send it again.
                        self.workflow_save(r);
                        let text = step.prompt.as_deref().unwrap_or("");
                        let i = r.nodes[ni].branches[bi].i;
                        let prompt = run::clean_prompt(&run::expand_prompt(text, r, wf, i));
                        // No prompt: "its agent starts and waits for you" (`prompt_empty`). The
                        // step is done when that person's turn is.
                        let sent = if prompt.trim().is_empty() {
                            Ok(())
                        } else {
                            self.workflow_send_prompt(&pane, &prompt)
                        };
                        if let Err(e) = sent {
                            r.nodes[ni].branches[bi].fail(&e.code);
                            continue;
                        }
                        let b = &mut r.nodes[ni].branches[bi];
                        b.prompt_seq = Some(l.seq);
                        b.restored_at_ms = None;
                        b.set(Phase::Working);
                    }
                    Phase::Working => {
                        let b = &mut r.nodes[ni].branches[bi];
                        let finished = match b.prompt_seq {
                            Some(s) => {
                                let word = l.completion.is_some_and(|c| c > s);
                                let moved = l.seq > s && matches!(l.status, AgentStatus::Idle | AgentStatus::Done);
                                if !word && !moved && !l.has_agent {
                                    b.fail("agent_exited");
                                    continue;
                                }
                                word || moved
                            }
                            None => {
                                let since = now.saturating_sub(b.restored_at_ms.unwrap_or(now));
                                use tmuxedo_protocol::frames::AgentSource as Src;
                                let idle = matches!(l.status, AgentStatus::Idle | AgentStatus::Done);
                                let said = match l.source {
                                    Src::Reported => idle,
                                    Src::Screen => idle && since >= RESTORE_SETTLE.as_millis() as u64,
                                    Src::Heuristic => false,
                                };
                                if l.status == AgentStatus::Working {
                                    b.restored_at_ms = Some(now);
                                } else if !said && l.status != AgentStatus::Blocked && since >= unsure {
                                    b.interrupt("unsure_after_restart");
                                    continue;
                                }
                                said
                            }
                        };
                        if finished {
                            b.set(Phase::Diffing);
                            self.workflow_diff(r, ni, bi);
                            continue;
                        }
                        b.status = if l.status == AgentStatus::Blocked {
                            "blocked".into()
                        } else {
                            Phase::Working.status().into()
                        };
                    }
                    _ => {}
                }
            }
        }
    }

    /// Write a finished branch's diff off the loop; without a worktree there is none.
    fn workflow_diff(&mut self, r: &mut Run, ni: usize, bi: usize) {
        let step = r.nodes[ni].step_id.clone();
        let b = &mut r.nodes[ni].branches[bi];
        let (Some(dir), Some(base)) = (b.worktree_path.clone(), r.repo.as_ref().map(|x| x.base_commit.clone())) else {
            b.set(Phase::Done);
            return;
        };
        let key = (r.id.clone(), step.clone(), b.i);
        if !self.workflows.diffing.insert(key) {
            return;
        }
        // Made the way a pane's is, private; a pane in a worktree may not have made this one.
        if let (Some(f), Some(c)) = (&self.files, r.folder.as_deref()) {
            f.dir_for(Path::new(c));
        }
        let out = self
            .workflow_outbox(r.folder.as_deref())
            .join(super::plan::diff_name(&r.id, &step, b.i));
        let (run_id, i, trust, tx) = (r.id.clone(), b.i, r.trust, self.internal_tx.clone());
        tokio::task::spawn_blocking(move || {
            let result = write_diff(Path::new(&dir), &base, trust, &out).map(|_| out.display().to_string());
            let _ = tx.send(Internal::WorkflowDiff {
                run: run_id,
                step,
                i,
                result,
            });
        });
    }

    /// A diff is written. A branch without one is still done: its worktree is what counts.
    pub(crate) fn workflow_diffed(&mut self, id: &str, step: &str, i: u32, result: Result<String, String>) {
        self.workflows.diffing.remove(&(id.to_string(), step.to_string(), i));
        let Some(r) = self.workflows.runs.get_mut(id) else {
            return;
        };
        let Some(b) = r
            .node_mut(step)
            .and_then(|n| n.branches.iter_mut().find(|b| b.i == i))
            .filter(|b| b.phase == Phase::Diffing)
        else {
            return;
        };
        match result {
            Ok(path) => b.diff_path = Some(path),
            Err(why) => {
                log!("workflow: run {id}: {step} #{i}: no diff: {why}");
                b.reason = Some("diff_failed".into());
            }
        }
        b.set(Phase::Done);
        self.workflows.dirty = true;
    }

    fn workflow_send_prompt(&mut self, pane: &str, text: &str) -> Result<(), ApiErr> {
        let hid = self.hid(pane)?;
        let mut bytes = b"\x1b[200~".to_vec();
        bytes.extend_from_slice(text.as_bytes());
        bytes.extend_from_slice(b"\x1b[201~\r");
        self.holder.input(&hid, &bytes);
        Ok(())
    }

    /// The agent's line, with the role as the run kept it.
    async fn workflow_launch(&mut self, r: &Run, step: &Step, b: &Branch, pane: &str) -> Result<(), ApiErr> {
        let plugin = b
            .plugin
            .as_deref()
            .ok_or_else(|| err("cli_not_installed", "no CLI for this step"))?;
        let agent = tmuxedo_detect::Agent::lookup(plugin)
            .ok_or_else(|| err("unknown_agent_kind", format!("unknown agent kind {plugin}")))?;
        let mut argv = vec![agent.launch().to_string()];
        if let Some(role) = &step.role {
            let set = snapshot_set(r).ok_or_else(|| err("role_unavailable", "the run's roles can't be read"))?;
            let e = set
                .find(None, &role.id)
                .ok_or_else(|| err("role_unavailable", "the run has no such role"))?;
            let mut own = e.role.clone();
            // A step's list replaces the role's own (docs/design/agent-team-builder.md §2.3).
            if let Some(list) = &step.subagents {
                own.delegates = list.clone();
            }
            let (args, _) = self.role_launch_in(&set, None, agent.id(), &own)?;
            argv.extend(args);
        }
        if let Some(a) = &step.agent {
            argv.extend(a.args.iter().cloned());
        }
        let name = match (&step.title, step.fanout.is_some()) {
            (Some(t), _) => t.clone(),
            (None, true) => format!("{} #{}", step.id, b.i),
            (None, false) => step.id.clone(),
        };
        self.type_agent_line(pane, agent, &argv, name).await
    }

    /// A step's turn: a worktree and a pane per branch, written down before and after.
    async fn workflow_begin_step(&mut self, r: &mut Run, step: &str) {
        let Some(ni) = r.nodes.iter().position(|n| n.step_id == step) else {
            return;
        };
        for bi in 0..r.nodes[ni].branches.len() {
            if r.nodes[ni].branches[bi].phase != Phase::Pending {
                continue;
            }
            r.nodes[ni].branches[bi].set(Phase::Creating);
            self.workflow_save(r);
            let b = r.nodes[ni].branches[bi].clone();
            match self.workflow_open_pane(r, step, &b).await {
                Ok(pane) => {
                    if let Some(rec) = self.state.pane_mut(&pane) {
                        rec.pane.workflow = Some(PaneWorkflow {
                            run_id: r.id.clone(),
                            step_id: step.to_string(),
                            index: b.i,
                        });
                    }
                    self.commit_topology().await;
                    let b = &mut r.nodes[ni].branches[bi];
                    b.pane_id = Some(pane);
                    b.set(Phase::Opened);
                    self.workflow_save(r);
                    self.workflows.dirty = true;
                }
                Err(e) => {
                    log!("workflow: run {}: {step} #{}: {}", r.id, b.i, e.message);
                    r.nodes[ni].branches[bi].fail(&e.code);
                }
            }
        }
    }

    async fn workflow_open_pane(&mut self, r: &mut Run, step: &str, b: &Branch) -> Result<String, ApiErr> {
        let label = format!("{} · {step} #{}", r.name, b.i);
        if let (Some(branch), Some(path), Some(repo)) = (&b.worktree, &b.worktree_path, &r.repo) {
            let v = self
                .worktree_create(
                    &json!({
                        "cwd": repo.root, "branch": branch, "base": repo.base_commit,
                        "path": path, "label": label,
                    }),
                    r.trust,
                )
                .await?;
            return v["root_pane"]["pane_id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| err("internal", "the worktree has no pane"));
        }
        // No worktree: a tab of the run's own workspace, in the run's folder.
        let cwd = b.cwd.clone().or_else(|| r.folder.clone());
        if let Some(ws) = r.workspace_id.clone().filter(|w| self.state.workspace(w).is_some()) {
            let v = self
                .call_now("tab.create", &json!({ "workspace_id": ws, "cwd": cwd, "label": label }))
                .await?;
            return v["root_pane"]["pane_id"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| err("internal", "the tab has no pane"));
        }
        let v = self
            .call_now(
                "workspace.create",
                &json!({ "cwd": cwd, "label": format!("{} · run {}", r.name, r.id) }),
            )
            .await?;
        r.workspace_id = v["workspace"]["workspace_id"].as_str().map(str::to_owned);
        v["root_pane"]["pane_id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| err("internal", "the workspace has no pane"))
    }

    // ── stopping ─────────────────────────────────────────────────────────

    /// End a run early: agents still going get one interrupt, steps not begun are
    /// skipped. Panes and worktrees stay: they hold the work.
    fn workflow_stop(&mut self, r: &mut Run, status: &str) {
        for n in &mut r.nodes {
            for b in &mut n.branches {
                match b.phase {
                    Phase::Pending => b.set(Phase::Skipped),
                    Phase::Creating | Phase::Opened | Phase::Interrupted | Phase::Diffing => b.set(Phase::Cancelled),
                    Phase::Launching | Phase::Prompting | Phase::Working => {
                        if let Some(hid) = b.pane_id.as_deref().and_then(|p| self.hid(p).ok()) {
                            self.holder.input(&hid, b"\x03");
                        }
                        b.set(Phase::Cancelled);
                    }
                    _ => {}
                }
            }
            if n.kind == "agent" {
                n.status = if n.branches.iter().all(|b| b.phase == Phase::Done) {
                    "done".into()
                } else if n.branches.iter().any(|b| b.phase == Phase::Failed) {
                    "failed".into()
                } else if n.branches.iter().any(|b| b.phase == Phase::Cancelled) {
                    "cancelled".into()
                } else {
                    "skipped".into()
                };
            }
        }
        run::finish(r, status);
    }

    async fn workflow_cancel(&mut self, p: &Value) -> ApiResult {
        let id = run_id_param(p)?;
        let Some(mut r) = self.workflows.runs.get(&id).cloned() else {
            return Err(err("workflow_run_not_found", format!("no run {id}")));
        };
        if !r.is_active() {
            return Ok(json!({ "type": "workflow_run", "run": r.view(false) }));
        }
        r.reason = Some("cancelled".into());
        self.workflow_stop(&mut r, "cancelled");
        self.workflow_save(&r);
        let nodes: Vec<Value> = r.nodes.iter().map(|n| node_event(&id, n)).collect();
        let view = r.view(false);
        let end = json!({ "runId": id, "status": r.status, "reason": r.reason });
        self.workflows.runs.insert(id.clone(), r);
        for n in nodes {
            self.send_event("", RUN_STEP_CHANGED, n.clone()).await;
            self.emit(Event::new(RUN_STEP_CHANGED, n));
        }
        self.send_event("", RUN_ENDED, end.clone()).await;
        self.emit(Event::new(RUN_ENDED, end));
        self.needs_sync(MACHINE).await;
        self.workflow_send_frames().await;
        log!("workflow: run {id} cancelled");
        Ok(json!({ "type": "workflow_run", "run": view }))
    }

    // ── what the daemon tells us ─────────────────────────────────────────

    fn workflow_mark(&mut self, pane: &str, f: impl FnOnce(&mut Branch)) {
        let Some((id, step, i)) = self.workflows.of_pane(pane) else {
            return;
        };
        let dir = self.opts.state_dir.clone();
        if let Some(r) = self.workflows.runs.get_mut(&id) {
            if let Some(b) = r.node_mut(&step).and_then(|n| n.branches.iter_mut().find(|b| b.i == i)) {
                f(b);
            }
            let _ = run::save(&dir, r);
        }
        self.workflows.dirty = true;
    }

    /// Tokens and cost a pane's agent reported (crate::usage::otlp_daemon):
    /// added to its branch in a going run, even one that just finished (its
    /// last export comes after). The run, step and branch, if any.
    pub(crate) fn workflow_usage(
        &mut self,
        pane: &str,
        tokens: u64,
        cost: f64,
        metered: bool,
    ) -> Option<(String, String, u32)> {
        let dir = self.opts.state_dir.clone();
        let r = self.workflows.runs.values_mut().filter(|r| r.is_active()).find(|r| {
            r.nodes
                .iter()
                .any(|n| n.branches.iter().any(|b| b.pane_id.as_deref() == Some(pane)))
        })?;
        let (step, b) = r.nodes.iter_mut().find_map(|n| {
            let b = n.branches.iter_mut().find(|b| b.pane_id.as_deref() == Some(pane))?;
            Some((n.step_id.clone(), b))
        })?;
        let u = b.usage.get_or_insert_with(Default::default);
        u.tokens = u.tokens.saturating_add(tokens);
        u.cost_usd += cost;
        u.metered |= metered;
        let at = (r.id.clone(), step, b.i);
        if let Err(why) = run::save(&dir, r) {
            log!("workflow: run {}: {why}", r.id);
        }
        self.workflows.dirty = true;
        Some(at)
    }

    /// At startup: the holder no longer has this pane, so its process is gone
    /// (it comes back as a resume, which isn't the same as a finished turn).
    pub(crate) fn workflow_pane_lost(&mut self, pane: &str) {
        self.workflow_mark(pane, |b| {
            if matches!(b.phase, Phase::Launching | Phase::Prompting | Phase::Working) {
                b.interrupt("process_lost");
            }
        });
    }

    /// The agent's session ended (`SessionEnd`): a turn still open won't complete.
    pub(crate) fn workflow_agent_ended(&mut self, pane: &str) {
        let completion = self.panes.get(pane).and_then(|rt| rt.track.completion_seq);
        self.workflow_mark(pane, |b| {
            let finished = matches!((b.prompt_seq, completion), (Some(s), Some(c)) if c > s);
            if b.phase == Phase::Working && !finished {
                b.fail("agent_exited");
            }
        });
    }

    /// The agent says its turn failed: `limit` is what `stop_on = ["limit"]` names.
    pub(crate) fn workflow_turn_failed(&mut self, pane: &str, error: &str) {
        let limit = error.contains("limit") || error.contains("billing");
        self.workflow_mark(pane, |b| {
            if b.phase == Phase::Working {
                b.fail(if limit { "limit" } else { "turn_failed" });
            }
        });
    }

    // ── needs you ────────────────────────────────────────────────────────

    /// The open items of every run: gates, reviews and interrupted branches.
    pub(crate) fn workflow_items(&self) -> Vec<NeedsYou> {
        let mut out = Vec::new();
        for r in self.workflows.runs.values() {
            let parsed = r.is_active().then(|| workflow::parse(&r.text)).and_then(|p| p.workflow);
            for n in &r.nodes {
                if let Some(id) = &n.review_item_id {
                    let title = format!("{}: {} is ready for review", r.name, n.step_id);
                    let paths: Vec<&String> = n.branches.iter().filter_map(|b| b.diff_path.as_ref()).collect();
                    out.push(core_item(
                        id,
                        "review",
                        &title,
                        json!({ "workflow": { "runId": r.id, "stepId": n.step_id, "name": r.name }, "diffs": paths }),
                        vec![NeedsResponse::new("dismiss", "dismiss", "Dismiss", "none")],
                        n.review_opened_at.clone(),
                    ));
                }
                if !r.is_active() {
                    continue;
                }
                if let (Some(id), Some(wf), "blocked") = (&n.gate_item_id, &parsed, n.status.as_str()) {
                    if let Some(step) = wf.steps.iter().find(|s| s.id == n.step_id) {
                        out.push(gate_item(r, n, step, id));
                    }
                }
                for b in n.branches.iter().filter(|b| b.phase == Phase::Interrupted) {
                    let title = format!("{}: {} #{} may not have finished", r.name, n.step_id, b.i);
                    let detail = json!({
                        "workflow": { "runId": r.id, "stepId": n.step_id, "index": b.i, "name": r.name, "paneId": b.pane_id },
                        "text": interrupted_text(b.reason.as_deref()),
                        "reason": b.reason,
                    });
                    out.push(core_item(
                        &interrupted_id(&r.id, &n.step_id, b.i),
                        "error",
                        &title,
                        detail,
                        vec![
                            NeedsResponse::new("approve", "approve", "Treat as done", "stepup"),
                            NeedsResponse::new("deny", "deny", "Fail this step", "stepup"),
                        ],
                        b.item_opened_at.clone(),
                    ));
                }
            }
        }
        out.retain(|i| {
            let ok = i.is_valid();
            if !ok {
                log!("workflow: item {} can't be sent as it is; left out", i.id);
            }
            ok
        });
        out
    }

    /// An answer to one of this engine's items; `None` when it isn't one.
    pub(crate) async fn workflow_respond(
        &mut self,
        item: &NeedsYou,
        r: &NeedsResponse,
        p: &RespondParams,
    ) -> Option<Result<&'static str, ApiErr>> {
        if !(item.id.starts_with(ITEM_PREFIX) && item.source == "core") {
            return None;
        }
        let outcome = self.workflow_answer(&item.id, r, p);
        if !matches!(outcome, Ok("stale")) {
            self.needs.hint(&item.id, "remote", Some(r.id.clone()));
        }
        self.workflows.dirty = true;
        self.needs_sync(MACHINE).await;
        Some(outcome)
    }

    fn workflow_answer(&mut self, item: &str, r: &NeedsResponse, p: &RespondParams) -> Result<&'static str, ApiErr> {
        let dir = self.opts.state_dir.clone();
        for run in self.workflows.runs.values_mut() {
            let id = run.id.clone();
            let mut hit = None;
            for (ni, n) in run.nodes.iter().enumerate() {
                if n.review_item_id.as_deref() == Some(item) {
                    hit = Some((ni, None, "review"));
                } else if n.gate_item_id.as_deref() == Some(item) {
                    hit = Some((ni, None, "gate"));
                } else if let Some(bi) = n
                    .branches
                    .iter()
                    .position(|b| b.phase == Phase::Interrupted && interrupted_id(&id, &n.step_id, b.i) == item)
                {
                    hit = Some((ni, Some(bi), "interrupted"));
                }
            }
            let Some((ni, bi, what)) = hit else { continue };
            match what {
                "review" => {
                    let n = &mut run.nodes[ni];
                    n.review_item_id = None;
                    n.review_opened_at = None;
                }
                "interrupted" => {
                    let b = &mut run.nodes[ni].branches[bi.unwrap_or(0)];
                    match r.kind.as_str() {
                        // A person's word: the branch's diff is written as if it had finished.
                        "approve" => {
                            b.item_opened_at = None;
                            let has_tree = b.worktree_path.as_deref().is_some_and(|w| Path::new(w).is_dir());
                            b.set(if has_tree { Phase::Diffing } else { Phase::Done });
                        }
                        "deny" => {
                            let why = b.reason.clone().unwrap_or_else(|| "interrupted".into());
                            b.item_opened_at = None;
                            b.fail(&why);
                        }
                        _ => return Err(err("invalid_params", "answered with approve or deny")),
                    }
                }
                _ => {
                    if run.nodes[ni].status != "blocked" {
                        return Ok("stale");
                    }
                    let n = &mut run.nodes[ni];
                    let g = n.gate.get_or_insert_with(|| Gate {
                        mode: "approve".into(),
                        opened_at: None,
                        reply: None,
                        choice: None,
                    });
                    match r.kind.as_str() {
                        "approve" => n.status = "done".into(),
                        "reply" => {
                            let text = p.text.as_deref().map(str::trim).filter(|t| !t.is_empty());
                            let Some(text) = text else {
                                return Err(err("invalid_params", "a reply needs its text"));
                            };
                            g.reply = Some(text.chars().take(MAX_TEXT).collect());
                            n.status = "done".into();
                        }
                        "choose" => {
                            let known = r
                                .options
                                .as_ref()
                                .zip(p.option_id.as_ref())
                                .is_some_and(|(o, c)| o.iter().any(|x| x.id == *c));
                            if !known {
                                return Err(err("invalid_params", "that isn't one of the choices"));
                            }
                            g.choice = p.option_id.clone();
                            n.status = "done".into();
                        }
                        "deny" => {
                            n.status = "failed".into();
                            n.reason = Some("denied".into());
                        }
                        _ => return Err(err("invalid_params", "this gate has no such answer")),
                    }
                    n.gate_item_id = None;
                }
            }
            // On disk before anything acts on it.
            if let Err(why) = run::save(&dir, run) {
                log!("workflow: run {id}: {why}");
            }
            return Ok("accepted");
        }
        Ok("stale")
    }

    /// The outbox a run's diffs go to: the project folder of the run's folder.
    /// No files folder on this machine: beside the run records.
    pub(crate) fn workflow_outbox(&self, folder: Option<&str>) -> PathBuf {
        match (&self.files, folder) {
            (Some(f), Some(c)) => f.outbox_of(Path::new(c)),
            _ => self.opts.state_dir.join("workflows/outbox"),
        }
    }
}

struct Look {
    alive: bool,
    status: AgentStatus,
    source: tmuxedo_protocol::frames::AgentSource,
    has_agent: bool,
    /// Something more than the launch line says an agent is there.
    started: bool,
    seq: u64,
    completion: Option<u64>,
}

/// A run's nodes from the plan's lists: one branch per pane it says will be made.
fn nodes_from_plan(wf: &Workflow, plan: &Value) -> Vec<Node> {
    let panes = plan["panes"].as_array().cloned().unwrap_or_default();
    wf.steps
        .iter()
        .map(|s| {
            let gate = s.kind == StepKind::Gate;
            let branches = panes
                .iter()
                .filter(|p| p["step"] == json!(s.id))
                .map(|p| {
                    let wt = p["worktree"].as_str().map(str::to_owned);
                    let cwd = p["cwd"].as_str().map(str::to_owned);
                    Branch::new(
                        p["branch"].as_u64().unwrap_or(1) as u32,
                        p["plugin"].as_str().map(str::to_owned),
                        wt.clone(),
                        wt.and(cwd.clone()),
                        cwd,
                    )
                })
                .collect();
            Node {
                step_id: s.id.clone(),
                kind: if gate { "gate" } else { "agent" }.into(),
                status: "waiting".into(),
                after: s.after.clone(),
                branches,
                gate: gate.then(|| Gate {
                    mode: s.needs_you.clone().unwrap_or_else(|| "approve".into()),
                    opened_at: None,
                    reply: None,
                    choice: None,
                }),
                gate_item_id: None,
                review_item_id: None,
                review_opened_at: None,
                review_raised: false,
                reason: None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmuxedo_schema::workflow::parse;

    #[test]
    fn inputs_are_checked_against_what_the_team_declares() {
        let text = "schema = 1\nname = \"t\"\ninputs = { task = { type = \"text\" }, n = { type = \"int\", default = 2 } }\n[[step]]\nid = \"bb\"\nagent = { plugin = \"claude\" }\nprompt = \"x\"\n";
        let wf = parse(text).workflow.unwrap();
        let of = |v: Value| v.as_object().unwrap().clone();
        assert_eq!(checked_inputs(&wf, &of(json!({}))).unwrap_err().code, "input_missing");
        let ok = checked_inputs(&wf, &of(json!({"task": "go", "n": "3"}))).unwrap();
        assert_eq!(ok["n"], 3, "from the CLI, a number comes as text");
        assert_eq!(
            checked_inputs(&wf, &of(json!({"task": "x", "n": "many"})))
                .unwrap_err()
                .code,
            "invalid_params"
        );
        assert_eq!(
            checked_inputs(&wf, &of(json!({"task": "x", "typo": 1})))
                .unwrap_err()
                .code,
            "invalid_params"
        );
    }

    #[test]
    fn a_diff_has_what_changed_and_leaves_the_index_alone() {
        let d = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let r = d.path();
        let git = |a: &[&str]| {
            let o = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(a)
                .current_dir(r)
                .output()
                .unwrap();
            assert!(o.status.success(), "{o:?}");
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        git(&["init", "-q"]);
        std::fs::write(r.join("kept"), "old\n").unwrap();
        std::fs::write(r.join(".gitignore"), "ignored\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "one"]);
        let base = git(&["rev-parse", "HEAD"]).trim().to_string();
        std::fs::write(r.join("committed"), "c\n").unwrap();
        git(&["add", "committed"]);
        git(&["commit", "-q", "-m", "two"]);
        std::fs::write(r.join("kept"), "new\n").unwrap();
        std::fs::write(r.join("untracked"), "u\n").unwrap();
        std::fs::write(r.join("ignored"), "i\n").unwrap();
        let status_before = git(&["status", "--porcelain"]);
        let out = elsewhere.path().join("out/x.diff");
        write_diff(r, &base, false, &out).unwrap();
        let diff = std::fs::read_to_string(&out).unwrap();
        for want in ["committed", "+new", "untracked"] {
            assert!(diff.contains(want), "{want} in {diff}");
        }
        assert!(!diff.contains("ignored\n+i"), "{diff}");
        assert_eq!(
            git(&["status", "--porcelain"]),
            status_before,
            "index and tree as they were"
        );
    }
}
