//! A workflow run as data (docs/protocol.md "Workflow runs",
//! docs/design/agent-team-builder.md §2.6): the record kept in
//! `<state>/workflows/runs/<id>.json`, what a restart does with it, and the
//! pure rules of the graph. No process and no pane here: crate::workflow::engine
//! does the work.
//!
//! # Why a branch has phases
//!
//! A step's work has side effects nobody can take back: a worktree, an agent
//! started, a prompt an agent may already be acting on. Each phase is written
//! to disk **before** its side effect, so a record says what may have happened:
//!
//! | Phase on disk | After a restart |
//! |---|---|
//! | `pending`, `opened` | Goes on: nothing of the step's work has happened |
//! | `creating` | `interrupted`: a worktree or pane may exist |
//! | `launching` | Keeps waiting for the agent; the line is never typed twice |
//! | `prompting` | `interrupted`: the agent may have the prompt |
//! | `working` | Keeps waiting when its process survived, else `interrupted` |
//! | `diffing` | Done again: writing a diff changes nothing else |
//!
//! `interrupted` is never re-run on its own: a person says "treat as done" or
//! "fail it" through a needs-you item.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tmuxedo_protocol::runs::{RunFrame, RunFrameBranch, RunFrameNode, RunUsage};

use tmuxedo_schema::workflow::{Step, Workflow};

/// Where records live, under the state directory.
pub const RUNS_DIR: &str = "workflows/runs";
/// The last run number given out, under the state directory.
const COUNTER: &str = "workflows/last_run";
const RECORD_VERSION: u64 = 1;
/// Finished runs kept (the oldest go first).
pub const KEEP_FINISHED: usize = 200;
/// Runs going at once on this machine.
pub const MAX_ACTIVE: usize = 16;

/// step → its title and role, as the team says.
type StepLabels = HashMap<String, (Option<String>, Option<String>)>;

pub fn record_path(state_dir: &Path, id: &str) -> PathBuf {
    state_dir.join(RUNS_DIR).join(format!("{id}.json"))
}

/// A run id is a number: it goes into file names and branch names.
pub fn valid_id(id: &str) -> bool {
    (1..=20).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit())
}

/// What the next run would be called, without taking it.
pub fn peek_next(state_dir: &Path) -> u64 {
    let last = std::fs::read_to_string(state_dir.join(COUNTER))
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok())
        .unwrap_or(0);
    // The counter can be behind the records (restored from a backup); never reuse a number.
    let highest = std::fs::read_dir(state_dir.join(RUNS_DIR))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            e.path()
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u64>().ok())
        })
        .max()
        .unwrap_or(0);
    last.max(highest) + 1
}

/// Numbers are given out once, whatever becomes of the run.
pub fn take(state_dir: &Path, id: u64) -> Result<(), String> {
    crate::config::write_private(&state_dir.join(COUNTER), id.to_string().as_bytes())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Pending,
    Creating,
    Opened,
    Launching,
    Prompting,
    Working,
    Diffing,
    Done,
    Failed,
    Interrupted,
    Cancelled,
    Skipped,
}

impl Phase {
    pub fn finished(self) -> bool {
        matches!(self, Phase::Done | Phase::Failed | Phase::Cancelled | Phase::Skipped)
    }

    /// The word clients see (agent-team-builder.md §2.6).
    pub fn status(self) -> &'static str {
        match self {
            Phase::Pending => "waiting",
            Phase::Creating | Phase::Opened | Phase::Launching | Phase::Prompting => "starting",
            Phase::Working | Phase::Diffing => "working",
            Phase::Done => "done",
            Phase::Failed => "failed",
            Phase::Interrupted => "interrupted",
            Phase::Cancelled => "cancelled",
            Phase::Skipped => "skipped",
        }
    }
}

/// One agent of a step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Branch {
    /// From 1.
    pub i: u32,
    pub plugin: Option<String>,
    /// The git branch of its worktree.
    pub worktree: Option<String>,
    pub worktree_path: Option<String>,
    pub cwd: Option<String>,
    pub pane_id: Option<String>,
    pub phase: Phase,
    /// `phase`'s word, or `blocked` while the agent waits for someone.
    pub status: String,
    pub since: String,
    /// When the agent's line was typed (ms), for how long it may take to start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_at_ms: Option<u64>,
    /// The agent's change number when the prompt went. Not kept across a
    /// restart: the numbers start over with the runner.
    #[serde(default, skip)]
    pub prompt_seq: Option<u64>,
    /// The wall clock the branch came back from a restart at (ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_path: Option<String>,
    /// A stable word for why it failed or was interrupted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When the item about an interruption opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_opened_at: Option<String>,
    /// Tokens and cost its agent's telemetry reported (crate::usage::otlp).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<RunUsage>,
}

impl Branch {
    pub fn new(
        i: u32,
        plugin: Option<String>,
        worktree: Option<String>,
        path: Option<String>,
        cwd: Option<String>,
    ) -> Branch {
        Branch {
            i,
            plugin,
            worktree,
            worktree_path: path,
            cwd,
            pane_id: None,
            phase: Phase::Pending,
            status: Phase::Pending.status().into(),
            since: crate::util::iso_now(),
            launched_at_ms: None,
            prompt_seq: None,
            restored_at_ms: None,
            diff_path: None,
            reason: None,
            item_opened_at: None,
            usage: None,
        }
    }

    pub fn set(&mut self, phase: Phase) {
        self.phase = phase;
        self.status = phase.status().into();
        self.since = crate::util::iso_now();
    }

    pub fn fail(&mut self, reason: &str) {
        self.set(Phase::Failed);
        self.reason = Some(reason.to_string());
    }

    /// Waiting for a person: only they can say what becomes of it.
    pub fn interrupt(&mut self, reason: &str) {
        self.set(Phase::Interrupted);
        self.reason = Some(reason.to_string());
        self.item_opened_at = Some(crate::util::iso_now());
    }
}

/// What a person said at a gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Gate {
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// The chosen option of a `choose` gate: `s<node>-<branch>` (see [`choices`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<String>,
}

/// One step of the run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    pub step_id: String,
    /// `agent` or `gate`.
    pub kind: String,
    /// `waiting`, `working`, `blocked`, `done`, `failed`, `skipped` or `cancelled`.
    pub status: String,
    pub after: Vec<String>,
    pub branches: Vec<Branch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<Gate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_item_id: Option<String>,
    /// The `needs_you = "review"` item, while open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_opened_at: Option<String>,
    /// Whether the review item was already raised.
    #[serde(default)]
    pub review_raised: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Where the team's text came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    /// `library` (the caller's own text or file) or `repo`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_key: Option<String>,
    /// Relative to the repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoRef {
    pub root: String,
    pub name: String,
    /// The commit every worktree of the run branches from: `HEAD` at start.
    pub base_commit: String,
}

/// The record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub v: u64,
    pub id: String,
    pub name: String,
    pub source: Source,
    pub team_hash: String,
    /// The team as it was at start; later steps read this, not the file (D-26).
    pub text: String,
    pub inputs: Map<String, Value>,
    /// Every role the team reaches, whole, as it was at start (D-26).
    pub roles: Value,
    pub folder: Option<String>,
    pub repo: Option<RepoRef>,
    pub trust: bool,
    /// The workspace holding the panes that have no worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// `running`, `waiting`, `done`, `failed` or `cancelled`.
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    pub stop_on: Vec<String>,
    pub nodes: Vec<Node>,
    /// Stop when the metered branches' cost reaches this (US dollars): the
    /// start's `spend_cap_usd`, else the team's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_cap_usd: Option<f64>,
}

impl Run {
    pub fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "running" | "waiting")
    }

    /// What clients read: everything but the texts, which `workflow.get` adds on request.
    pub fn view(&self, whole: bool) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(o) = v.as_object_mut() {
            o.remove("v");
            o.remove("trust");
            if !whole {
                o.remove("text");
                o.remove("inputs");
                // Which versions, not the documents.
                let versions: Vec<Value> = self
                    .roles
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|r| json!({ "id": r["id"], "ref": r["ref"], "version": r["version"], "hash": r["hash"] }))
                    .collect();
                o.insert("roles".into(), json!(versions));
            }
            let (layout, steps) = self.shape();
            o.insert("layout".into(), json!(layout));
            for n in o.get_mut("nodes").and_then(Value::as_array_mut).into_iter().flatten() {
                let Some((title, role)) = n["stepId"].as_str().and_then(|s| steps.get(s)) else {
                    continue;
                };
                if let Some(t) = title {
                    n["title"] = json!(t);
                }
                if let Some(r) = role {
                    n["role"] = json!(r);
                }
            }
        }
        v
    }

    /// What the team's text says that a picture of it needs: where the author
    /// put each step, its title and its role. Empty if the text can't be read.
    fn shape(&self) -> (BTreeMap<String, (f64, f64)>, StepLabels) {
        let Some(wf) = tmuxedo_schema::workflow::parse(&self.text).workflow else {
            return Default::default();
        };
        let steps = wf
            .steps
            .iter()
            .map(|s| (s.id.clone(), (s.title.clone(), s.role.as_ref().map(|r| r.id.clone()))))
            .collect();
        (wf.layout, steps)
    }

    /// The `run` frame: status only, never the team's text, a prompt or an input.
    pub fn frame(&self) -> RunFrame {
        let (layout, steps) = self.shape();
        RunFrame {
            id: self.id.clone(),
            name: self.name.clone(),
            status: self.status.clone(),
            reason: self.reason.clone(),
            started_at: self.started_at.clone(),
            ended_at: self.ended_at.clone(),
            source: self.source.kind.clone(),
            layout,
            nodes: self
                .nodes
                .iter()
                .map(|n| {
                    let (title, role) = steps.get(&n.step_id).cloned().unwrap_or_default();
                    RunFrameNode {
                        step_id: n.step_id.clone(),
                        kind: n.kind.clone(),
                        status: n.status.clone(),
                        after: n.after.clone(),
                        title,
                        role,
                        reason: n.reason.clone(),
                        gate_item_id: n.gate_item_id.clone(),
                        review_item_id: n.review_item_id.clone(),
                        branches: n
                            .branches
                            .iter()
                            .map(|b| RunFrameBranch {
                                i: b.i,
                                plugin: b.plugin.clone(),
                                worktree: b.worktree.clone(),
                                pane_id: b.pane_id.clone(),
                                status: b.status.clone(),
                                since: b.since.clone(),
                                reason: b.reason.clone(),
                                diff_path: b.diff_path.clone(),
                                usage: b.usage.clone(),
                            })
                            .collect(),
                    }
                })
                .collect(),
            usage: self.usage(),
            spend_cap_usd: self.spend_cap_usd,
        }
    }

    /// Every branch's usage added up (`metered` when any branch's is); None while none reported.
    pub fn usage(&self) -> Option<RunUsage> {
        let all: Vec<&RunUsage> = self
            .nodes
            .iter()
            .flat_map(|n| n.branches.iter().filter_map(|b| b.usage.as_ref()))
            .collect();
        (!all.is_empty()).then(|| RunUsage {
            tokens: all.iter().fold(0u64, |a, u| a.saturating_add(u.tokens)),
            cost_usd: all.iter().map(|u| u.cost_usd).sum(),
            metered: all.iter().any(|u| u.metered),
        })
    }

    /// What the run's API-key agents cost so far (subscriptions don't count).
    pub fn metered_cost(&self) -> f64 {
        self.nodes
            .iter()
            .flat_map(|n| n.branches.iter().filter_map(|b| b.usage.as_ref()))
            .filter(|u| u.metered)
            .map(|u| u.cost_usd)
            .sum()
    }

    /// The run's cap is reached: it is to stop.
    pub fn over_cap(&self) -> bool {
        self.spend_cap_usd.is_some_and(|cap| self.metered_cost() >= cap)
    }

    /// A line for `workflow.list`.
    pub fn summary(&self) -> Value {
        let steps = self.nodes.len();
        let done = self.nodes.iter().filter(|n| n.status == "done").count();
        let mut v = json!({
            "id": self.id, "name": self.name, "status": self.status, "reason": self.reason,
            "startedAt": self.started_at, "endedAt": self.ended_at,
            "source": self.source.kind, "steps": steps, "stepsDone": done,
        });
        if let Some(u) = self.usage() {
            v["usage"] = json!(u);
        }
        if let Some(c) = self.spend_cap_usd {
            v["spendCapUsd"] = json!(c);
        }
        v
    }

    pub fn node_mut(&mut self, step: &str) -> Option<&mut Node> {
        self.nodes.iter_mut().find(|n| n.step_id == step)
    }

    fn node(&self, step: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.step_id == step)
    }

    /// Whether a failure of this kind ends the run.
    fn stops(&self, node: &Node, why: &str, wf: &Workflow) -> bool {
        let step = wf.steps.iter().find(|s| s.id == node.step_id);
        self.stop_on.iter().any(|w| w == why) || step.is_some_and(|s| s.stop_on.iter().any(|w| w == why))
    }
}

/// `limit` for a failure the plugin calls a limit, `failed` for the rest (what `stop_on` names).
fn stop_word(reason: Option<&str>) -> &'static str {
    if reason == Some("limit") {
        "limit"
    } else {
        "failed"
    }
}

/// A node's word from its branches.
fn node_status(n: &Node) -> String {
    if n.kind == "gate" {
        return n.status.clone();
    }
    if n.branches.iter().all(|b| b.phase == Phase::Pending) {
        return "waiting".into();
    }
    if n.branches.iter().all(|b| b.phase == Phase::Done) {
        return "done".into();
    }
    if n.branches.iter().all(|b| b.phase.finished()) {
        if n.branches.iter().any(|b| b.phase == Phase::Failed) {
            return "failed".into();
        }
        if n.branches.iter().any(|b| b.phase == Phase::Cancelled) {
            return "cancelled".into();
        }
        return "skipped".into();
    }
    if n.branches
        .iter()
        .any(|b| b.phase == Phase::Interrupted || b.status == "blocked")
    {
        return "blocked".into();
    }
    "working".into()
}

/// What a tick has to do next.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Settled {
    /// Agent steps whose turn has come.
    pub start: Vec<String>,
    /// Branches to interrupt (a `stop_on` ended the run while they worked).
    pub stop: bool,
}

/// Bring the nodes and the run's own status up to date from the branches.
/// Pure: side effects are the caller's, from what this answers.
pub fn settle(run: &mut Run, wf: &Workflow) -> Settled {
    let mut out = Settled::default();
    if !run.is_active() {
        return out;
    }
    for n in &mut run.nodes {
        n.status = node_status(n);
    }
    // A failure that stops the run, without waiting for the step's other branches.
    let stopper = run
        .nodes
        .iter()
        .find(|n| {
            // A gate someone refused stops the run whatever the file says.
            n.reason.as_deref() == Some("denied")
                || n.branches
                    .iter()
                    .any(|b| b.phase == Phase::Failed && run.stops(n, stop_word(b.reason.as_deref()), wf))
        })
        .map(|n| n.step_id.clone());
    if let Some(step) = stopper {
        out.stop = true;
        if run.reason.is_none() {
            run.reason = Some(format!("step_failed:{step}"));
        }
        return out;
    }
    // Hand-offs, in the file's order; a step after one that won't finish won't run.
    let snapshot: BTreeMap<String, String> = run
        .nodes
        .iter()
        .map(|n| (n.step_id.clone(), n.status.clone()))
        .collect();
    for n in &mut run.nodes {
        if n.status != "waiting" {
            continue;
        }
        let word = |s: &String| snapshot.get(s).map(String::as_str).unwrap_or("skipped");
        if n.after
            .iter()
            .any(|a| matches!(word(a), "failed" | "skipped" | "cancelled"))
        {
            n.status = "skipped".into();
            for b in &mut n.branches {
                b.set(Phase::Skipped);
            }
            continue;
        }
        if n.after.iter().all(|a| word(a) == "done") {
            if n.kind == "gate" {
                n.status = "blocked".into();
                if let Some(g) = &mut n.gate {
                    g.opened_at = Some(crate::util::iso_now());
                }
            } else {
                out.start.push(n.step_id.clone());
            }
        }
    }
    // A skip above can decide what comes after it: the next tick sees that, and
    // the run isn't over while anything can still move.
    let all_final = run
        .nodes
        .iter()
        .all(|n| matches!(n.status.as_str(), "done" | "failed" | "skipped" | "cancelled"));
    if all_final && out.start.is_empty() {
        let ok = run.nodes.iter().all(|n| n.status == "done");
        finish(run, if ok { "done" } else { "failed" });
    } else if run.nodes.iter().any(|n| n.status == "blocked" && waits_for_person(n)) {
        run.status = "waiting".into();
    } else {
        run.status = "running".into();
    }
    out
}

/// A gate or an interrupted branch: an agent that is `blocked` has its own item.
fn waits_for_person(n: &Node) -> bool {
    n.kind == "gate" || n.branches.iter().any(|b| b.phase == Phase::Interrupted)
}

pub fn finish(run: &mut Run, status: &str) {
    run.status = status.into();
    run.ended_at = Some(crate::util::iso_now());
    for n in &mut run.nodes {
        // A gate nobody answered, and steps that never came.
        if matches!(n.status.as_str(), "waiting" | "blocked") {
            n.status = "skipped".into();
        }
    }
}

/// What a restart does to a record: see the table at the top of this file.
pub fn after_restart(run: &mut Run, now_ms: u64) {
    if !run.is_active() {
        return;
    }
    for n in &mut run.nodes {
        for b in &mut n.branches {
            match b.phase {
                Phase::Creating => b.interrupt("restart_while_creating"),
                Phase::Prompting => b.interrupt("restart_while_prompting"),
                Phase::Working | Phase::Launching => b.restored_at_ms = Some(now_ms),
                _ => {}
            }
        }
    }
}

// ── prompts ─────────────────────────────────────────────────────────────

/// What goes into a terminal as a prompt: a control character could end the
/// bracketed paste and type at the agent's prompt, so only tab and newline stay.
pub fn clean_prompt(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

fn input_text(wf: &Workflow, inputs: &Map<String, Value>, name: &str) -> Option<String> {
    let v = inputs.get(name).or_else(|| wf.inputs.get(name)?.default.as_ref())?;
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn branch_field(b: &Branch, field: &str) -> Option<String> {
    match field {
        "worktree" => b.worktree_path.clone().or_else(|| b.cwd.clone()),
        "branch" => b.worktree.clone(),
        "diff_path" => b.diff_path.clone(),
        "pane" => b.pane_id.clone(),
        _ => None,
    }
}

/// `{step.*.field}`, `{step.<n>.field}`, `{step.field}`; a gate's `{gate.reply}`,
/// `{gate.choice}` and `{gate.worktree}`.
fn step_value(run: &Run, word: &str) -> Option<String> {
    let (step, rest) = word.split_once('.')?;
    let node = run.node(step)?;
    if let Some(g) = &node.gate {
        return match rest {
            "reply" => Some(g.reply.clone().unwrap_or_default()),
            "choice" | "worktree" => {
                let chosen = g.choice.as_deref().and_then(|c| {
                    let (n, i) = c.strip_prefix('s')?.split_once('-')?;
                    let (n, i): (usize, u32) = (n.parse().ok()?, i.parse().ok()?);
                    let from = run.nodes.get(n)?;
                    let b = from.branches.iter().find(|b| b.i == i)?;
                    Some((from.step_id.as_str(), i, b))
                });
                Some(match (rest, chosen) {
                    ("choice", Some((s, i, _))) => format!("{s} #{i}"),
                    ("worktree", Some((_, _, b))) => branch_field(b, "worktree").unwrap_or_default(),
                    _ => String::new(),
                })
            }
            _ => None,
        };
    }
    let (which, field) = match rest.split_once('.') {
        Some((w, f)) => (Some(w), f),
        None => (None, rest),
    };
    let done = || node.branches.iter().filter(|b| b.phase == Phase::Done);
    match which {
        None | Some("*") => {
            if !matches!(field, "worktree" | "branch" | "diff_path" | "pane") {
                return None;
            }
            let all: Vec<String> = done().filter_map(|b| branch_field(b, field)).collect();
            Some(all.join(", "))
        }
        Some(n) => {
            let i: u32 = n.parse().ok()?;
            if !matches!(field, "worktree" | "branch" | "diff_path" | "pane") {
                return None;
            }
            Some(
                node.branches
                    .iter()
                    .find(|b| b.i == i)
                    .and_then(|b| branch_field(b, field))
                    .unwrap_or_default(),
            )
        }
    }
}

/// A step's prompt for one branch. One pass, so a value is never read as a
/// template. What it doesn't know stays as written: a prompt may hold braces
/// of its own (code, JSON).
pub fn expand_prompt(template: &str, run: &Run, wf: &Workflow, index: u32) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let word = &after[..close];
        let value = match word {
            "i" => Some(index.to_string()),
            "run" => Some(run.id.clone()),
            _ => match word.strip_prefix("inputs.") {
                Some(name) => input_text(wf, &run.inputs, name),
                None => step_value(run, word),
            },
        };
        match value {
            Some(v) => {
                out.push_str(&v);
                rest = &after[close + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The `choose` gate's options: the branches of the steps before it. An option's
/// id is the node's place and the branch, short enough for any step's name.
pub fn choices(run: &Run, step: &Step) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for a in &step.after {
        let Some(ni) = run.nodes.iter().position(|n| n.step_id == *a) else {
            continue;
        };
        let n = &run.nodes[ni];
        for b in n.branches.iter().filter(|b| b.phase == Phase::Done) {
            let mut label = if n.branches.len() > 1 {
                format!("{a} #{}", b.i)
            } else {
                a.clone()
            };
            if let Some(w) = &b.worktree {
                label.push_str(&format!(" ({w})"));
            }
            out.push((format!("s{ni}-{}", b.i), label));
        }
    }
    out
}

// ── on disk ─────────────────────────────────────────────────────────────

pub fn save(state_dir: &Path, run: &Run) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(run).map_err(|e| e.to_string())?;
    crate::config::write_private(&record_path(state_dir, &run.id), &bytes)
}

/// Every readable record. One that can't be read is left where it is, and
/// said so in the log: it may be what someone needs to look at.
pub fn load_all(state_dir: &Path) -> BTreeMap<String, Run> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(state_dir.join(RUNS_DIR))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = e.path();
        if path.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let parsed = std::fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice::<Run>(&b).map_err(|e| e.to_string()));
        match parsed {
            Ok(run) if run.v == RECORD_VERSION && valid_id(&run.id) => {
                out.insert(run.id.clone(), run);
            }
            Ok(_) => crate::log!("workflow: {} is from another version; left alone", path.display()),
            Err(why) => crate::log!("workflow: could not read {}: {why}", path.display()),
        }
    }
    out
}

/// The finished runs past [`KEEP_FINISHED`], oldest first, leave the disk and the table.
pub fn trim(state_dir: &Path, runs: &mut BTreeMap<String, Run>) {
    let mut finished: Vec<(u64, String)> = runs
        .values()
        .filter(|r| !r.is_active())
        .filter_map(|r| Some((r.id.parse().ok()?, r.id.clone())))
        .collect();
    if finished.len() <= KEEP_FINISHED {
        return;
    }
    finished.sort();
    for (_, id) in &finished[..finished.len() - KEEP_FINISHED] {
        runs.remove(id);
        let _ = std::fs::remove_file(record_path(state_dir, id));
    }
}

pub fn new_record(
    id: String,
    wf: &Workflow,
    text: &str,
    inputs: Map<String, Value>,
    snapshot: &Value,
    source: Source,
) -> Run {
    Run {
        v: RECORD_VERSION,
        id,
        name: wf.name.clone(),
        source,
        team_hash: snapshot["team"]["hash"].as_str().unwrap_or_default().to_string(),
        text: text.to_string(),
        inputs,
        roles: snapshot["roles"].clone(),
        folder: None,
        repo: None,
        trust: false,
        workspace_id: None,
        status: "running".into(),
        reason: None,
        started_at: crate::util::iso_now(),
        ended_at: None,
        stop_on: wf.stop_on.clone(),
        nodes: Vec::new(),
        spend_cap_usd: wf.spend_cap_usd,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmuxedo_schema::workflow::parse;

    const TEAM: &str = r#"
schema = 1
name = "t"
inputs = { task = { type = "text" } }
[[step]]
id = "build"
fanout = 2
agent = { plugin = "claude" }
prompt = "x"
[[step]]
id = "review"
after = "build"
agent = { plugin = "claude" }
prompt = "Look at {build.*.worktree}; {build.2.branch}; {inputs.task}; {build.nope}; {other}; run {run} #{i}"
[[step]]
id = "ship"
kind = "gate"
after = "review"
needs_you = "reply"
title = "Ship?"
"#;

    fn team() -> Workflow {
        parse(TEAM).workflow.expect("a team")
    }

    fn agent_node(id: &str, after: &[&str], n: u32) -> Node {
        Node {
            step_id: id.into(),
            kind: "agent".into(),
            status: "waiting".into(),
            after: after.iter().map(|s| s.to_string()).collect(),
            branches: (1..=n)
                .map(|i| {
                    Branch::new(
                        i,
                        Some("claude".into()),
                        Some(format!("wf-7-{i}")),
                        Some(format!("/w/wf-7-{i}")),
                        None,
                    )
                })
                .collect(),
            gate: None,
            gate_item_id: None,
            review_item_id: None,
            review_opened_at: None,
            review_raised: false,
            reason: None,
        }
    }

    fn run() -> Run {
        let wf = team();
        let src = Source {
            kind: "library".into(),
            repo_key: None,
            path: None,
            hash: "h".into(),
        };
        let mut r = new_record(
            "7".into(),
            &wf,
            TEAM,
            Map::new(),
            &json!({ "team": { "hash": "h" }, "roles": [] }),
            src,
        );
        r.nodes = vec![agent_node("build", &[], 2), agent_node("review", &["build"], 1), {
            let mut g = agent_node("ship", &["review"], 0);
            g.kind = "gate".into();
            g.gate = Some(Gate {
                mode: "reply".into(),
                opened_at: None,
                reply: None,
                choice: None,
            });
            g
        }];
        r
    }

    fn done(r: &mut Run, step: &str) {
        for b in &mut r.node_mut(step).unwrap().branches {
            b.set(Phase::Done);
        }
    }

    #[test]
    fn usage_adds_up_and_only_metered_cost_counts_against_the_cap() {
        let mut r = run();
        assert_eq!(r.usage(), None, "nothing reported yet");
        assert!(!r.over_cap(), "no cap");
        r.spend_cap_usd = Some(1.0);
        let b = r.node_mut("build").unwrap();
        b.branches[0].usage = Some(RunUsage {
            tokens: 1000,
            cost_usd: 0.75,
            metered: true,
        });
        // A subscription's estimate is no bill: it never stops the run.
        b.branches[1].usage = Some(RunUsage {
            tokens: 500,
            cost_usd: 5.0,
            metered: false,
        });
        assert_eq!(r.metered_cost(), 0.75);
        assert!(!r.over_cap());
        let u = r.usage().unwrap();
        assert_eq!((u.tokens, u.cost_usd, u.metered), (1500, 5.75, true));
        let f = r.frame();
        assert_eq!(f.spend_cap_usd, Some(1.0));
        assert_eq!(f.usage.as_ref().unwrap().tokens, 1500);
        assert_eq!(f.nodes[0].branches[0].usage.as_ref().unwrap().cost_usd, 0.75);
        assert_eq!(r.summary()["usage"]["costUsd"], json!(5.75));
        assert_eq!(r.summary()["spendCapUsd"], json!(1.0));
        r.node_mut("review").unwrap().branches[0].usage = Some(RunUsage {
            tokens: 1,
            cost_usd: 0.25,
            metered: true,
        });
        assert!(r.over_cap(), "0.75 + 0.25 reaches 1.00");
        // The record keeps it across a restart.
        let back: Run = serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn steps_start_in_order_and_a_gate_waits_for_a_person() {
        let wf = team();
        let mut r = run();
        assert_eq!(settle(&mut r, &wf).start, ["build"]);
        r.node_mut("build").unwrap().branches[0].set(Phase::Working);
        r.node_mut("build").unwrap().branches[1].set(Phase::Working);
        assert!(settle(&mut r, &wf).start.is_empty());
        assert_eq!(r.status, "running");
        done(&mut r, "build");
        assert_eq!(settle(&mut r, &wf).start, ["review"]);
        done(&mut r, "review");
        assert!(settle(&mut r, &wf).start.is_empty());
        assert_eq!(r.node_mut("ship").unwrap().status, "blocked");
        assert_eq!(r.status, "waiting");
    }

    #[test]
    fn one_failed_branch_fails_the_step_and_skips_what_comes_after() {
        let wf = team();
        let mut r = run();
        settle(&mut r, &wf);
        r.node_mut("build").unwrap().branches[0].set(Phase::Done);
        r.node_mut("build").unwrap().branches[1].fail("pane_gone");
        let s = settle(&mut r, &wf);
        assert!(!s.stop, "no stop_on here");
        assert_eq!(r.node_mut("review").unwrap().status, "skipped");
        settle(&mut r, &wf);
        assert_eq!(r.node_mut("ship").unwrap().status, "skipped");
        settle(&mut r, &wf);
        assert_eq!(r.status, "failed");
        assert!(r.ended_at.is_some());
    }

    #[test]
    fn stop_on_names_the_kind_of_failure_it_stops_for() {
        let mut wf = team();
        wf.stop_on = vec!["limit".into()];
        let mut r = run();
        r.stop_on = wf.stop_on.clone();
        settle(&mut r, &wf);
        r.node_mut("build").unwrap().branches[0].fail("pane_gone");
        r.node_mut("build").unwrap().branches[1].set(Phase::Done);
        assert!(!settle(&mut r, &wf).stop, "a plain failure isn't a limit");
        let mut r = run();
        r.stop_on = wf.stop_on.clone();
        r.node_mut("build").unwrap().branches[0].fail("limit");
        r.node_mut("build").unwrap().branches[1].set(Phase::Working);
        assert!(settle(&mut r, &wf).stop, "the other branch doesn't hold it up");
        assert_eq!(r.reason.as_deref(), Some("step_failed:build"));
        // A step's own stop_on counts too.
        wf.stop_on.clear();
        wf.steps[0].stop_on = vec!["failed".into()];
        let mut r = run();
        r.node_mut("build").unwrap().branches[0].fail("agent_exited");
        r.node_mut("build").unwrap().branches[1].set(Phase::Done);
        assert!(settle(&mut r, &wf).stop);
    }

    /// The table at the top of this file, phase by phase.
    #[test]
    fn a_restart_never_repeats_what_may_have_happened() {
        let mut r = run();
        let phases = [
            (Phase::Pending, Phase::Pending),
            (Phase::Creating, Phase::Interrupted),
            (Phase::Opened, Phase::Opened),
            (Phase::Launching, Phase::Launching),
            (Phase::Prompting, Phase::Interrupted),
            (Phase::Working, Phase::Working),
            (Phase::Diffing, Phase::Diffing),
            (Phase::Done, Phase::Done),
            (Phase::Failed, Phase::Failed),
        ];
        for (before, after) in phases {
            let b = &mut r.node_mut("build").unwrap().branches[0];
            b.set(before);
            b.prompt_seq = Some(4);
            let bytes = serde_json::to_vec(&r).unwrap();
            let mut back: Run = serde_json::from_slice(&bytes).unwrap();
            after_restart(&mut back, 1000);
            let b = &back.node_mut("build").unwrap().branches[0];
            assert_eq!(b.phase, after, "{before:?}");
            assert_eq!(b.prompt_seq, None, "the agent's numbers start over: {before:?}");
            assert_eq!(
                b.restored_at_ms.is_some(),
                matches!(before, Phase::Working | Phase::Launching),
                "{before:?}"
            );
        }
    }

    #[test]
    fn a_prompt_gets_its_values_once_and_keeps_the_braces_it_does_not_know() {
        let wf = team();
        let mut r = run();
        r.inputs.insert("task".into(), json!("{run} is text here"));
        done(&mut r, "build");
        let p = expand_prompt(&wf.steps[1].prompt.clone().unwrap(), &r, &wf, 1);
        assert_eq!(
            p,
            "Look at /w/wf-7-1, /w/wf-7-2; wf-7-2; {run} is text here; {build.nope}; {other}; run 7 #1"
        );
    }

    #[test]
    fn only_done_branches_are_handed_on() {
        let wf = team();
        let mut r = run();
        r.node_mut("build").unwrap().branches[0].set(Phase::Done);
        r.node_mut("build").unwrap().branches[1].fail("x");
        let p = expand_prompt("{build.*.branch}", &r, &wf, 1);
        assert_eq!(p, "wf-7-1");
    }

    #[test]
    fn a_control_character_can_not_end_the_paste() {
        assert_eq!(clean_prompt("a\u{1b}[201~\rb\tc\nd\u{7}\u{9b}"), "a[201~\nb\tc\nd");
    }

    #[test]
    fn records_round_trip_ids_stay_numbers_and_numbers_are_not_reused() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(peek_next(d.path()), 1);
        let mut r = run();
        save(d.path(), &r).unwrap();
        assert_eq!(peek_next(d.path()), 8, "past the highest record");
        take(d.path(), 20).unwrap();
        assert_eq!(peek_next(d.path()), 21);
        r.nodes[0].branches[0].pane_id = Some("w2:p1".into());
        save(d.path(), &r).unwrap();
        let all = load_all(d.path());
        assert_eq!(all["7"].nodes[0].branches[0].pane_id.as_deref(), Some("w2:p1"));
        std::fs::write(d.path().join(RUNS_DIR).join("8.json"), "{ torn").unwrap();
        assert_eq!(load_all(d.path()).len(), 1, "a torn record is passed over");
        assert!(d.path().join(RUNS_DIR).join("8.json").exists(), "and left there");
        for bad in ["", "../x", "1/2", "a"] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn the_view_leaves_out_the_texts_unless_asked() {
        let mut r = run();
        r.inputs.insert("task".into(), json!("secret plan"));
        r.roles = json!([{ "id": "b", "ref": "r", "version": 1, "hash": "h", "role": { "instructions": "words" } }]);
        let v = r.view(false).to_string();
        assert!(
            !v.contains("secret plan") && !v.contains("words") && !v.contains("\"text\""),
            "{v}"
        );
        assert!(r.view(true).to_string().contains("secret plan"));
    }
}
