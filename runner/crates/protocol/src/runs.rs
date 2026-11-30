//! A workflow run on the wire (docs/protocol.md "Workflow runs"): the Rust twin
//! of packages/protocol/src/workflow-run.ts. What a pane carries when a run
//! started it, and the durable events a run leaves.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Hello feature: this runner sends `run` frames (a gateway that relays them
/// names it in `welcome`).
pub const FEATURE_RUNS: &str = "runs";

/// A run began: `{runId, name, teamHash, source, nodes[]}`.
pub const RUN_STARTED: &str = "run_started";
/// A step moved: `{runId, stepId, kind, status, reason?, branches[]}`.
pub const RUN_STEP_CHANGED: &str = "run_step_changed";
/// A run ended: `{runId, status, reason?}`.
pub const RUN_ENDED: &str = "run_ended";

/// `Pane.workflow`: which run, step and branch a pane belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PaneWorkflow {
    pub run_id: String,
    pub step_id: String,
    /// The branch, from 1.
    pub index: u32,
}

/// One branch in a `run` frame. Status, never a prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunFrameBranch {
    pub i: u32,
    #[serde(default)]
    pub plugin: Option<String>,
    #[serde(default)]
    pub worktree: Option<String>,
    #[serde(default)]
    pub pane_id: Option<String>,
    pub status: String,
    pub since: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_path: Option<String>,
    /// What the branch's agent used, from its own telemetry (the runner's local
    /// OTLP receiver); absent until the agent reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<RunUsage>,
}

/// Tokens and an estimated cost, as an agent's own telemetry reported them
/// (docs/protocol.md "Workflow runs", "Usage per run step").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RunUsage {
    /// Input, output and cache tokens together.
    pub tokens: u64,
    /// US dollars at list price: an estimate, never a bill.
    pub cost_usd: f64,
    /// The agent's login is an API key (pay per use): its cost counts
    /// against the run's spend cap. A subscription's does not.
    #[serde(default)]
    pub metered: bool,
}

/// The most a spend cap may be, in US dollars.
pub const SPEND_CAP_MAX_USD: f64 = 100_000.0;

impl RunUsage {
    pub fn ok(&self) -> bool {
        self.tokens <= 1_000_000_000_000 && self.cost_usd.is_finite() && (0.0..=1e9).contains(&self.cost_usd)
    }
}

/// A spend cap someone may set: more than nothing, at most [`SPEND_CAP_MAX_USD`].
pub fn spend_cap_ok(v: f64) -> bool {
    v.is_finite() && v > 0.0 && v <= SPEND_CAP_MAX_USD
}

/// One step in a `run` frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunFrameNode {
    pub step_id: String,
    pub kind: String,
    pub status: String,
    #[serde(default)]
    pub after: Vec<String>,
    /// What the team calls the step, when it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The role it runs as.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_item_id: Option<String>,
    pub branches: Vec<RunFrameBranch>,
}

/// `run`: all of one run as it stands; replaces what a client holds for that id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunFrame {
    pub id: String,
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub started_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    /// `library` or `repo`.
    pub source: String,
    /// Where the team's author put each step on the canvas.
    #[serde(default)]
    pub layout: BTreeMap<String, (f64, f64)>,
    pub nodes: Vec<RunFrameNode>,
    /// Every branch's usage added up; absent while none reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<RunUsage>,
    /// The run stops when its metered branches' cost reaches this (US dollars).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_cap_usd: Option<f64>,
}
