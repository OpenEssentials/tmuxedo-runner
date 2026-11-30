//! The checks of docs/design/agent-team-builder.md §3.4: what is wrong with a
//! team given the roles it names, what each plugin can do and, for a dry run,
//! the machine it would run on.
//!
//! [`check`] is a pure function, and the one implementation: the runner links
//! it and web loads it as WebAssembly (crate `tmuxedo-schema-wasm`). The
//! cases both must agree on are in
//! `packages/protocol/fixtures/workflow-checks.json`.
//!
//! The caller resolves what this crate can't know. Which role an id means
//! (the nearest scope wins), the numbers behind a plugin's `limits` (the
//! manifest names a setting, the CLI's config holds the value) and whether a
//! repo role's closure hash has been approved all arrive in the [`Context`].

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};
use tmuxedo_protocol::roles::{parse_role, Role, ROLE_ACCESS, ROLE_ANY_CLI};

use crate::workflow::{Fanout, Severity, Step, StepKind, Workflow, WorkflowProblem, MAX_FANOUT};

/// Memory of one running agent (docs/PLAN.md "Hosted runners").
pub const AGENT_MEMORY_BYTES: u64 = 450 * 1024 * 1024;
/// A team that would use this percentage of a machine's free memory gets a warning.
pub const MEMORY_WARN_PERCENT: u64 = 80;
/// Roles in one context (web's per-account limit, `role_set::MAX_ROLES`).
pub const MAX_CONTEXT_ROLES: usize = tmuxedo_protocol::role_set::MAX_ROLES;

/// One role as the team sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleEntry {
    pub role: Role,
    /// A built-in starter role nobody copied: never written as a helper.
    pub builtin: bool,
    /// It comes from a repository, and its closure hash has not been approved.
    pub unapproved: bool,
    /// Names from `role.secrets` that reach it only through an MCP server.
    /// Every other secret is taken to be bound as agent env.
    pub secrets_via_mcp: Vec<String>,
}

/// What a plugin's `[multi_agent]` says, with its limits resolved to numbers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginCaps {
    /// The name people know it by; the plugin id without one.
    pub name: Option<String>,
    /// `subagents = "native"`.
    pub native: bool,
    pub role_fields: Vec<String>,
    pub hosts: Vec<String>,
    /// The value of the setting that caps threads at once, the root agent's included.
    pub max_concurrency: Option<u64>,
    pub max_depth: Option<u64>,
}

/// One plugin on a machine.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MachinePlugin {
    pub installed: bool,
    pub signed_in: bool,
}

/// The machine of a dry run or a run.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Machine {
    pub name: String,
    pub plugins: BTreeMap<String, MachinePlugin>,
    /// Memory free for agents.
    pub free_bytes: Option<u64>,
}

/// Everything the checks read besides the team.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Context {
    pub roles: BTreeMap<String, RoleEntry>,
    pub caps: BTreeMap<String, PluginCaps>,
    pub machine: Option<Machine>,
    /// Input values for this run, which win over the team's defaults.
    pub inputs: Map<String, Value>,
    /// The team itself comes from a repository and this text is not approved.
    pub unapproved: bool,
}

impl Context {
    /// Read `{roles, caps, machine, inputs, unapproved}`; every part is optional.
    ///
    /// `roles[]` holds `{role, builtin, unapproved, secrets_via_mcp}` with
    /// `role` a role document (`parse_role`). `caps` holds, by plugin id, the
    /// manifest's `{subagents, role_fields, hosts, limits}` plus `name`, with
    /// each limit as a number; a limit that is still a setting's name counts
    /// as unknown. `machine` is `{name, plugins: {id: {installed, signed_in}},
    /// free_bytes}`.
    pub fn from_json(v: &Value) -> Result<Context, Vec<WorkflowProblem>> {
        let mut bad = Vec::new();
        let mut out = Context::default();
        let Some(o) = v.as_object() else {
            return Err(vec![context_problem("", "The check was given no context to read.")]);
        };
        out.unapproved = flag(o, "unapproved");
        out.inputs = o.get("inputs").and_then(Value::as_object).cloned().unwrap_or_default();
        let roles = o
            .get("roles")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if roles.len() > MAX_CONTEXT_ROLES {
            bad.push(context_problem("roles", "The check was given too many roles."));
        } else {
            for (i, entry) in roles.iter().enumerate() {
                let empty = Map::new();
                let e = entry.as_object().unwrap_or(&empty);
                match parse_role(e.get("role").unwrap_or(&Value::Null)) {
                    Ok(role) => {
                        out.roles.insert(
                            role.id.clone(),
                            RoleEntry {
                                role,
                                builtin: flag(e, "builtin"),
                                unapproved: flag(e, "unapproved"),
                                secrets_via_mcp: strings(e.get("secrets_via_mcp")),
                            },
                        );
                    }
                    Err(problems) => {
                        let first = problems.first().map_or("it is not a role", |p| p.message.as_str());
                        bad.push(context_problem(
                            &format!("roles.{i}"),
                            &format!("A role in the library can't be read: {first}"),
                        ));
                    }
                }
            }
        }
        if let Some(caps) = o.get("caps").and_then(Value::as_object) {
            for (id, c) in caps {
                let empty = Map::new();
                let c = c.as_object().unwrap_or(&empty);
                let limits = c.get("limits").and_then(Value::as_object).unwrap_or(&empty);
                out.caps.insert(
                    id.clone(),
                    PluginCaps {
                        name: c.get("name").and_then(Value::as_str).map(str::to_string),
                        native: c.get("subagents").and_then(Value::as_str) == Some("native"),
                        role_fields: strings(c.get("role_fields")),
                        hosts: strings(c.get("hosts")),
                        max_concurrency: limits.get("max_concurrency").and_then(Value::as_u64),
                        max_depth: limits.get("max_depth").and_then(Value::as_u64),
                    },
                );
            }
        }
        if let Some(m) = o.get("machine").and_then(Value::as_object) {
            let mut machine = Machine {
                name: m
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("this machine")
                    .to_string(),
                free_bytes: m.get("free_bytes").and_then(Value::as_u64),
                ..Machine::default()
            };
            if let Some(plugins) = m.get("plugins").and_then(Value::as_object) {
                for (id, p) in plugins {
                    let empty = Map::new();
                    let p = p.as_object().unwrap_or(&empty);
                    machine.plugins.insert(
                        id.clone(),
                        MachinePlugin {
                            installed: flag(p, "installed"),
                            signed_in: flag(p, "signed_in"),
                        },
                    );
                }
            }
            out.machine = Some(machine);
        }
        if bad.is_empty() {
            Ok(out)
        } else {
            Err(bad)
        }
    }

    fn cli_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.caps.get(id).and_then(|c| c.name.as_deref()).unwrap_or(id)
    }
}

fn context_problem(path: &str, message: &str) -> WorkflowProblem {
    let at = if path.is_empty() {
        "context".to_string()
    } else {
        format!("context.{path}")
    };
    WorkflowProblem::new(Severity::Error, "context", at, message)
}

fn flag(o: &Map<String, Value>, key: &str) -> bool {
    o.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn strings(v: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    for x in v.and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]) {
        out.extend(x.as_str().map(str::to_string));
    }
    out
}

fn with_step(mut p: WorkflowProblem, step: &str) -> WorkflowProblem {
    p.step = Some(step.to_string());
    p
}

fn with_fixes(mut p: WorkflowProblem, fixes: &[&str]) -> WorkflowProblem {
    p.fixes = fixes.iter().map(|f| (*f).to_string()).collect();
    p
}

/// The checks. Errors come first; inside a severity, the order of the file.
pub fn check(wf: &Workflow, ctx: &Context) -> Vec<WorkflowProblem> {
    let mut out = Vec::new();
    let looped = after_links(wf, &mut out);
    for (i, step) in wf.steps.iter().enumerate() {
        match step.kind {
            StepKind::Gate => gate(wf, step, i, &mut out),
            StepKind::Agent => agent_step(wf, ctx, step, i, &mut out),
        }
    }
    approvals(wf, ctx, &mut out);
    if let Some(machine) = &ctx.machine {
        machine_checks(wf, ctx, machine, looped, &mut out);
    }
    out.sort_by_key(|p| p.severity);
    out
}

/// `after` names real steps and holds no loop. True if it holds one.
fn after_links(wf: &Workflow, out: &mut Vec<WorkflowProblem>) -> bool {
    let index: BTreeMap<&str, usize> = wf.steps.iter().enumerate().map(|(i, s)| (s.id.as_str(), i)).collect();
    for (i, step) in wf.steps.iter().enumerate() {
        for (j, name) in step.after.iter().enumerate() {
            if !index.contains_key(name.as_str()) {
                out.push(with_step(
                    WorkflowProblem::new(
                        Severity::Error,
                        "after_unknown",
                        format!("step.{i}.after.{j}"),
                        format!("Step \"{}\" waits for \"{name}\", and no step has that id. Pick an existing step or remove it.", step.id),
                    ),
                    &step.id,
                ));
            }
        }
    }
    // Depth first: 0 unseen, 1 on the current path, 2 finished.
    let mut state = vec![0u8; wf.steps.len()];
    let mut path = Vec::new();
    let mut looped = false;
    for start in 0..wf.steps.len() {
        looped |= visit(wf, &index, start, &mut state, &mut path, out);
    }
    looped
}

fn visit(
    wf: &Workflow,
    index: &BTreeMap<&str, usize>,
    at: usize,
    state: &mut [u8],
    path: &mut Vec<usize>,
    out: &mut Vec<WorkflowProblem>,
) -> bool {
    if state[at] != 0 {
        return false;
    }
    state[at] = 1;
    path.push(at);
    let mut looped = false;
    for name in &wf.steps[at].after {
        let Some(&next) = index.get(name.as_str()) else {
            continue;
        };
        if state[next] == 1 {
            let from = path.iter().position(|p| *p == next).unwrap_or(0);
            // `after` points backwards in time: read the loop the way it runs.
            let mut steps: Vec<String> = path[from..].iter().rev().map(|p| wf.steps[*p].id.clone()).collect();
            let mut shown = steps.clone();
            shown.push(wf.steps[at].id.clone());
            let mut p = WorkflowProblem::new(
                Severity::Error,
                "after_cycle",
                format!("step.{at}.after"),
                format!(
                    "These steps wait for each other, so none of them can start: {}. Remove one of the \"after\" links.",
                    shown.join(" → ")
                ),
            );
            p.steps.append(&mut steps);
            out.push(with_step(p, &wf.steps[at].id));
            looped = true;
        } else {
            looped |= visit(wf, index, next, state, path, out);
        }
    }
    path.pop();
    state[at] = 2;
    looped
}

fn gate(wf: &Workflow, step: &Step, i: usize, out: &mut Vec<WorkflowProblem>) {
    let followed = wf.steps.iter().any(|s| s.after.contains(&step.id));
    if !followed {
        out.push(with_step(
            WorkflowProblem::new(
                Severity::Info,
                "gate_last",
                format!("step.{i}"),
                format!(
                    "Nothing comes after gate \"{}\", so answering it only ends the run.",
                    step.id
                ),
            ),
            &step.id,
        ));
    }
}

/// How many branches a step runs, when that can be told yet.
pub fn branch_count(wf: &Workflow, ctx: &Context, step: &Step) -> Option<u64> {
    match &step.fanout {
        None => Some(1),
        Some(Fanout::Count(n)) => Some(*n),
        Some(Fanout::Input(name)) => ctx
            .inputs
            .get(name)
            .and_then(Value::as_u64)
            .or_else(|| wf.inputs.get(name)?.default.as_ref()?.as_u64()),
    }
}

/// One agent a step starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Branch<'a> {
    /// From 1, the `{i}` of a worktree name.
    pub index: u32,
    /// `None`: a role for any CLI, picked when the run starts.
    pub cli: Option<&'a str>,
}

/// The agents a step starts: none for a gate. A fan-out whose number is not
/// known yet counts as one branch per `alternate` entry, and at least one
/// ([`branch_count`] says whether it is known); the same rule as the estimate.
pub fn branches<'a>(wf: &Workflow, ctx: &'a Context, step: &'a Step) -> Vec<Branch<'a>> {
    if step.kind == StepKind::Gate {
        return Vec::new();
    }
    let role = step.role.as_ref().and_then(|r| ctx.roles.get(&r.id));
    let hosts = hosts(wf, ctx, step, role);
    if !step.alternate.is_empty() {
        return hosts
            .iter()
            .enumerate()
            .map(|(i, h)| Branch {
                index: i as u32 + 1,
                cli: h.cli,
            })
            .collect();
    }
    let cli = hosts.first().and_then(|h| h.cli);
    let n = branch_count(wf, ctx, step).unwrap_or(1).clamp(1, MAX_FANOUT) as u32;
    (1..=n).map(|index| Branch { index, cli }).collect()
}

/// One CLI a step runs on: `branch` is set when it alternates.
struct Host<'a> {
    branch: Option<u32>,
    cli: Option<&'a str>,
}

/// Where the step's agents run. A role for any CLI without a choice in the
/// step gives one host with no CLI: it is picked when the run starts.
fn hosts<'a>(wf: &Workflow, ctx: &Context, step: &'a Step, role: Option<&'a RoleEntry>) -> Vec<Host<'a>> {
    if !step.alternate.is_empty() {
        let len = step.alternate.len() as u64;
        let n = branch_count(wf, ctx, step).unwrap_or(len).clamp(1, MAX_FANOUT);
        let mut out = Vec::new();
        for i in 0..n {
            out.push(Host {
                branch: Some(i as u32 + 1),
                cli: Some(step.alternate[(i % len) as usize].as_str()),
            });
        }
        return out;
    }
    let cli = match (&step.agent, role) {
        (Some(a), _) => Some(a.plugin.as_str()),
        (None, Some(e)) if e.role.cli != ROLE_ANY_CLI => Some(e.role.cli.as_str()),
        _ => None,
    };
    vec![Host { branch: None, cli }]
}

fn agent_step(wf: &Workflow, ctx: &Context, step: &Step, i: usize, out: &mut Vec<WorkflowProblem>) {
    let id = step.id.as_str();
    let role = step.role.as_ref().and_then(|r| ctx.roles.get(&r.id));
    if let Some(r) = &step.role {
        if role.is_none() {
            out.push(with_step(
                with_fixes(
                    WorkflowProblem::new(
                        Severity::Error,
                        "role_not_found",
                        format!("step.{i}.role"),
                        format!(
                            "Step \"{id}\" uses role \"{}\", which doesn't exist here. Pick a role.",
                            r.id
                        ),
                    ),
                    &["pick_role"],
                ),
                id,
            ));
        }
    }
    if step.prompt.as_deref().is_none_or(|p| p.trim().is_empty()) {
        out.push(with_step(
            WorkflowProblem::new(
                Severity::Info,
                "prompt_empty",
                format!("step.{i}"),
                format!("Step \"{id}\" has no prompt, so its agent starts and waits for you."),
            ),
            id,
        ));
    }
    if let Some(Fanout::Input(name)) = &step.fanout {
        match wf.inputs.get(name) {
            Some(input) if input.kind == "int" => {}
            _ => out.push(with_step(
                WorkflowProblem::new(
                    Severity::Error,
                    "fanout_input",
                    format!("step.{i}.fanout"),
                    format!("Step \"{id}\" takes its fan-out from input \"{name}\". Add \"{name}\" to the team's inputs as an int."),
                ),
                id,
            )),
        }
    }
    if let Some(n) = branch_count(wf, ctx, step) {
        if !(1..=MAX_FANOUT).contains(&n) {
            out.push(with_step(
                with_fixes(
                    WorkflowProblem::new(
                        Severity::Error,
                        "fanout_range",
                        format!("step.{i}.fanout"),
                        format!("Step \"{id}\" would fan out to {n} branches. Use 1 to {MAX_FANOUT}."),
                    ),
                    &["lower_fanout"],
                ),
                id,
            ));
        }
    }
    if let Some(e) = role {
        if e.role.cli != ROLE_ANY_CLI {
            if !step.alternate.is_empty() {
                out.push(with_step(
                    with_fixes(
                        WorkflowProblem::new(
                            Severity::Error,
                            "alternate_needs_any",
                            format!("step.{i}.alternate"),
                            format!(
                                "Step \"{id}\" alternates CLIs, but role \"{}\" only runs on {}. Use a role for any CLI or remove \"alternate\".",
                                e.role.name,
                                ctx.cli_name(&e.role.cli)
                            ),
                        ),
                        &["use_any_role", "remove_alternate"],
                    ),
                    id,
                ));
            }
            if let Some(a) = step.agent.as_ref().filter(|a| a.plugin != e.role.cli) {
                out.push(with_step(
                    WorkflowProblem::new(
                        Severity::Error,
                        "role_cli_conflict",
                        format!("step.{i}.agent"),
                        format!(
                            "Step \"{id}\" asks for {}, but role \"{}\" only runs on {}. Change one of them.",
                            ctx.cli_name(&a.plugin),
                            e.role.name,
                            ctx.cli_name(&e.role.cli)
                        ),
                    ),
                    id,
                ));
            }
        }
    }

    let hosts = hosts(wf, ctx, step, role);
    if !ctx.caps.is_empty() {
        let mut said = BTreeSet::new();
        for h in &hosts {
            let Some(cli) = h.cli else {
                continue;
            };
            if !ctx.caps.contains_key(cli) && said.insert(cli) {
                out.push(with_step(
                    WorkflowProblem::new(
                        Severity::Warning,
                        "cli_unknown",
                        format!("step.{i}"),
                        format!("Step \"{id}\" runs on \"{cli}\", and no plugin has that id here. Check the spelling, or install the plugin."),
                    ),
                    id,
                ));
            }
        }
    }

    // The helpers: the step's own list, or the role's.
    let mut helpers: Vec<(&str, String)> = Vec::new();
    match (&step.subagents, role) {
        (Some(list), _) => {
            for (j, h) in list.iter().enumerate() {
                helpers.push((h.as_str(), format!("step.{i}.subagents.{j}")));
            }
        }
        (None, Some(e)) => {
            for h in &e.role.delegates {
                helpers.push((h.as_str(), format!("step.{i}.role")));
            }
        }
        (None, None) => {}
    }
    for (name, path) in &helpers {
        let before = out.len();
        match ctx.roles.get(*name) {
            None => out.push(with_step(
                with_fixes(
                    WorkflowProblem::new(
                        Severity::Error,
                        "role_not_found",
                        path.clone(),
                        format!("Step \"{id}\" may call helper \"{name}\", which doesn't exist here. Pick a role or remove the helper."),
                    ),
                    &["pick_role", "remove_helper"],
                ),
                id,
            )),
            Some(helper) => one_helper(ctx, step, role, helper, path, &hosts, out),
        }
        for p in &mut out[before..] {
            p.helper = Some((*name).to_string());
        }
    }
    if !helpers.is_empty() {
        limits(ctx, step, i, role, &helpers, &hosts, out);
    }
}

#[derive(PartialEq)]
enum Hosting {
    Yes,
    OtherCli,
    NoHelpers,
}

fn hosting(ctx: &Context, helper_cli: &str, host: &str) -> Hosting {
    let any = helper_cli == ROLE_ANY_CLI;
    match ctx.caps.get(host) {
        // Not told what it can do: a role fixed to it, or for any CLI, fits.
        None if any || helper_cli == host => Hosting::Yes,
        None => Hosting::OtherCli,
        Some(c) => {
            if !any && !c.hosts.iter().any(|h| h == helper_cli) {
                // A CLI without helpers lists no hosts; its own role still can't be one.
                if helper_cli == host {
                    Hosting::NoHelpers
                } else {
                    Hosting::OtherCli
                }
            } else if c.native {
                Hosting::Yes
            } else {
                Hosting::NoHelpers
            }
        }
    }
}

fn one_helper(
    ctx: &Context,
    step: &Step,
    parent: Option<&RoleEntry>,
    helper: &RoleEntry,
    path: &str,
    hosts: &[Host<'_>],
    out: &mut Vec<WorkflowProblem>,
) {
    let id = step.id.as_str();
    let name = helper.role.name.as_str();
    let cli = helper.role.cli.as_str();
    let mut hosted_somewhere = false;
    let mut seen = BTreeSet::new();
    for h in hosts {
        let Some(host) = h.cli else {
            if cli != ROLE_ANY_CLI {
                out.push(with_step(
                    with_fixes(
                        WorkflowProblem::new(
                            Severity::Warning,
                            "helper_cli_open",
                            path,
                            format!(
                                "Step \"{id}\" can run on any CLI, but helper \"{name}\" only runs on {}. Choose {} for this step, or use a role for any CLI.",
                                ctx.cli_name(cli),
                                ctx.cli_name(cli)
                            ),
                        ),
                        &["choose_cli", "use_any_role", "remove_helper"],
                    ),
                    id,
                ));
            }
            hosted_somewhere = true;
            continue;
        };
        let place = match h.branch {
            Some(b) => format!("Branch #{b} ({}) of step \"{id}\"", ctx.cli_name(host)),
            None => format!("Step \"{id}\" runs on {} and", ctx.cli_name(host)),
        };
        match hosting(ctx, cli, host) {
            Hosting::Yes => {
                hosted_somewhere = true;
                if seen.insert(host) {
                    fields(ctx, step, parent, helper, host, path, out);
                }
            }
            Hosting::OtherCli => {
                let mut p = with_fixes(
                    WorkflowProblem::new(
                        Severity::Error,
                        "helper_cli_mismatch",
                        path,
                        format!(
                            "{place} can't use helper \"{name}\", which only runs on {}. A helper runs inside its parent's CLI, so make it a step of its own, use a role for any CLI, or remove it.",
                            ctx.cli_name(cli)
                        ),
                    ),
                    &["make_step", "use_any_role", "remove_helper"],
                );
                p.branch = h.branch;
                if h.branch.is_some() && step.alternate.iter().any(|a| a == cli) {
                    p.fixes.push(format!("only_alternate:{cli}"));
                }
                out.push(with_step(p, id));
            }
            Hosting::NoHelpers => {
                let mut p = with_fixes(
                    WorkflowProblem::new(
                        Severity::Warning,
                        "helpers_unsupported",
                        path,
                        format!(
                            "{place} can't use helper \"{name}\", because {} doesn't run helpers yet. Make it a step of its own, or remove it.",
                            ctx.cli_name(host)
                        ),
                    ),
                    &["make_step", "remove_helper"],
                );
                p.branch = h.branch;
                out.push(with_step(p, id));
            }
        }
    }
    if !hosted_somewhere {
        return;
    }
    if helper.builtin {
        out.push(with_step(
            with_fixes(
                WorkflowProblem::new(
                    Severity::Warning,
                    "helper_builtin",
                    path,
                    format!("Helper \"{name}\" is a built-in role, and those only start panes. Copy it to your roles to use it as a helper."),
                ),
                &["copy_role"],
            ),
            id,
        ));
    }
    if let Some(parent) = parent {
        let rank = |a: &str| ROLE_ACCESS.iter().position(|x| *x == a);
        if rank(&helper.role.access) > rank(&parent.role.access) {
            out.push(with_step(
                WorkflowProblem::new(
                    Severity::Warning,
                    "helper_access_capped",
                    path,
                    format!(
                        "{name} wants {} but {} is {}, so {name} will be {} here.",
                        helper.role.access, parent.role.name, parent.role.access, parent.role.access
                    ),
                ),
                id,
            ));
        }
    }
    for secret in &helper.role.secrets {
        if !helper.secrets_via_mcp.iter().any(|s| s == secret) {
            let parent_name = parent.map_or("the parent agent", |p| p.role.name.as_str());
            out.push(with_step(
                with_fixes(
                    WorkflowProblem::new(
                        Severity::Warning,
                        "helper_secret_env",
                        path,
                        format!("{secret} will be visible to the whole pane ({parent_name} and every helper). Give it to {name} through an MCP server instead."),
                    ),
                    &["mcp_only"],
                ),
                id,
            ));
        }
    }
}

/// What the host's helper format can't carry for this helper.
fn fields(
    ctx: &Context,
    step: &Step,
    parent: Option<&RoleEntry>,
    helper: &RoleEntry,
    host: &str,
    path: &str,
    out: &mut Vec<WorkflowProblem>,
) {
    let Some(caps) = ctx.caps.get(host) else {
        return;
    };
    let r = &helper.role;
    let access_differs = parent.is_none_or(|p| p.role.access != r.access);
    // Model, tools and access are inherited from the parent; the rest is
    // added to the parent pane (§2.2).
    let used: [(&str, bool, &str, bool); 6] = [
        (
            "instructions",
            !r.instructions.is_empty(),
            "its own instructions",
            false,
        ),
        ("model", r.model.contains_key(host), "its own model", true),
        (
            "tools",
            !r.tools_allow.is_empty() || !r.tools_deny.is_empty(),
            "its own tool limits",
            true,
        ),
        ("access", access_differs, "its own access", true),
        ("mcp", !r.mcp.is_empty(), "its own MCP servers", false),
        ("skills", !r.skills.is_empty(), "its own skills", false),
    ];
    for (field, in_use, what, inherited) in used {
        if !in_use || caps.role_fields.iter().any(|f| f == field) {
            continue;
        }
        let only_some = caps.role_fields.contains(&format!("{field}?"));
        let cli = ctx.cli_name(host);
        let name = &r.name;
        let instead = if inherited {
            "it inherits the parent's"
        } else {
            "it is applied to the parent pane"
        };
        let message = if only_some {
            format!("Only some versions of {cli} can give helper \"{name}\" {what}; on the others {instead}.")
        } else {
            format!("{cli} can't give helper \"{name}\" {what}, so {instead}.")
        };
        out.push(with_step(
            WorkflowProblem::new(Severity::Info, "helper_field_parent", path, message),
            &step.id,
        ));
    }
}

/// How deep a helper's own `delegates` go, itself included.
fn helper_depth(ctx: &Context, id: &str, memo: &mut BTreeMap<String, u64>, on_path: &mut BTreeSet<String>) -> u64 {
    if let Some(d) = memo.get(id) {
        return *d;
    }
    if !on_path.insert(id.to_string()) {
        return 0;
    }
    let mut below = 0;
    if let Some(e) = ctx.roles.get(id) {
        for d in &e.role.delegates {
            below = below.max(helper_depth(ctx, d, memo, on_path));
        }
    }
    on_path.remove(id);
    memo.insert(id.to_string(), below + 1);
    below + 1
}

/// The host's own caps on helpers at once and on helpers of helpers.
fn limits(
    ctx: &Context,
    step: &Step,
    i: usize,
    parent: Option<&RoleEntry>,
    helpers: &[(&str, String)],
    hosts: &[Host<'_>],
    out: &mut Vec<WorkflowProblem>,
) {
    let id = step.id.as_str();
    let wanted = parent
        .and_then(|p| p.role.max_subagents)
        .unwrap_or(helpers.len() as u64);
    let depth = parent.and_then(|p| p.role.max_depth).unwrap_or_else(|| {
        let mut memo = BTreeMap::new();
        let mut deepest = 0;
        for (name, _) in helpers {
            deepest = deepest.max(helper_depth(ctx, name, &mut memo, &mut BTreeSet::new()));
        }
        deepest
    });
    let path = if step.subagents.is_some() {
        format!("step.{i}.subagents")
    } else {
        format!("step.{i}.role")
    };
    let mut seen = BTreeSet::new();
    for cli in hosts.iter().filter_map(|h| h.cli) {
        if !seen.insert(cli) {
            continue;
        }
        let Some(caps) = ctx.caps.get(cli) else {
            continue;
        };
        let name = ctx.cli_name(cli);
        if let Some(cap) = caps.max_concurrency {
            let room = cap.saturating_sub(1);
            if wanted > room {
                out.push(with_step(
                    with_fixes(
                        WorkflowProblem::new(
                            Severity::Warning,
                            "helpers_over_limit",
                            path.clone(),
                            format!("Step \"{id}\" may run {wanted} helpers at once, and {name} is set to run {room} beside its main agent. Lower max helpers to {room}."),
                        ),
                        &["lower_max_subagents"],
                    ),
                    id,
                ));
            }
        }
        if let Some(cap) = caps.max_depth {
            if depth > cap {
                out.push(with_step(
                    with_fixes(
                        WorkflowProblem::new(
                            Severity::Warning,
                            "helper_depth_over_limit",
                            path.clone(),
                            format!("Step \"{id}\" may nest helpers {depth} levels deep, and {name} is set to allow {cap}. Lower max depth to {cap}."),
                        ),
                        &["lower_max_depth"],
                    ),
                    id,
                ));
            }
        }
    }
}

/// Repo roles and teams wait for a person, per closure (§6.2).
fn approvals(wf: &Workflow, ctx: &Context, out: &mut Vec<WorkflowProblem>) {
    if ctx.unapproved {
        out.push(with_fixes(
            WorkflowProblem::new(
                Severity::BlocksRun,
                "not_approved",
                "",
                "This team comes from a repository and this version hasn't been approved. Review and approve it to run it.",
            ),
            &["review_approve"],
        ));
    }
    let mut seen = BTreeSet::new();
    for (i, step) in wf.steps.iter().enumerate() {
        let mut queue: Vec<&str> = Vec::new();
        if let Some(r) = &step.role {
            queue.push(&r.id);
        }
        for h in step.subagents.iter().flatten() {
            queue.push(h);
        }
        let own_role = step.role.as_ref().and_then(|r| ctx.roles.get(&r.id));
        if step.subagents.is_none() {
            for h in own_role.iter().flat_map(|e| &e.role.delegates) {
                queue.push(h);
            }
        }
        while let Some(id) = queue.pop() {
            if !seen.insert(id.to_string()) {
                continue;
            }
            let Some(e) = ctx.roles.get(id) else {
                continue;
            };
            for d in &e.role.delegates {
                queue.push(d);
            }
            if e.unapproved {
                out.push(with_step(
                    with_fixes(
                        WorkflowProblem::new(
                            Severity::BlocksRun,
                            "not_approved",
                            format!("step.{i}"),
                            format!("Role \"{}\" comes from a repository and this version hasn't been approved. Review and approve it to run this team.", e.role.name),
                        ),
                        &["review_approve"],
                    ),
                    &step.id,
                ));
            }
        }
    }
}

/// Dry run and Run only (§3.6): can this machine do it?
fn machine_checks(wf: &Workflow, ctx: &Context, machine: &Machine, looped: bool, out: &mut Vec<WorkflowProblem>) {
    let mut seen = BTreeSet::new();
    for (i, step) in wf.steps.iter().enumerate() {
        if step.kind == StepKind::Gate {
            continue;
        }
        let role = step.role.as_ref().and_then(|r| ctx.roles.get(&r.id));
        for h in hosts(wf, ctx, step, role) {
            let Some(cli) = h.cli else {
                continue;
            };
            if !seen.insert(cli.to_string()) {
                continue;
            }
            let name = ctx.cli_name(cli);
            let there = machine.plugins.get(cli);
            if !there.is_some_and(|p| p.installed) {
                out.push(with_step(
                    with_fixes(
                        WorkflowProblem::new(
                            Severity::Error,
                            "cli_not_installed",
                            format!("step.{i}"),
                            format!(
                                "{name} isn't installed on {}. Install it, or pick another machine.",
                                machine.name
                            ),
                        ),
                        &["install_guide", "pick_machine"],
                    ),
                    &step.id,
                ));
            } else if !there.is_some_and(|p| p.signed_in) {
                out.push(with_step(
                    with_fixes(
                        WorkflowProblem::new(
                            Severity::Warning,
                            "cli_signed_out",
                            format!("step.{i}"),
                            format!(
                                "{name} is signed out on {}. Sign in, or the step will wait for you.",
                                machine.name
                            ),
                        ),
                        &["sign_in"],
                    ),
                    &step.id,
                ));
            }
        }
    }
    let (Some(free), false) = (machine.free_bytes, looped) else {
        return;
    };
    let peak = peak_agents(wf, ctx);
    let need = peak.saturating_mul(AGENT_MEMORY_BYTES);
    let gib = |b: u64| format!("{:.1} GiB", b as f64 / (1024.0 * 1024.0 * 1024.0));
    let level = memory_level(need, free);
    if level == "over" {
        out.push(with_fixes(
            WorkflowProblem::new(
                Severity::Error,
                "memory_over",
                "",
                format!(
                    "This would need about {} for {peak} agents at once, and {} has {} free for agents. Lower the fan-out or pick another machine.",
                    gib(need),
                    machine.name,
                    gib(free)
                ),
            ),
            &["lower_fanout", "pick_machine"],
        ));
    } else if level == "tight" {
        out.push(with_fixes(
            WorkflowProblem::new(
                Severity::Warning,
                "memory_tight",
                "",
                format!(
                    "This would use about {} of the {} free on {} for {peak} agents at once. Lower the fan-out if the machine has other work to do.",
                    gib(need),
                    gib(free),
                    machine.name
                ),
            ),
            &["lower_fanout", "pick_machine"],
        ));
    }
}

/// `ok`, `tight` (at or above [`MEMORY_WARN_PERCENT`]) or `over`.
fn memory_level(need: u64, free: u64) -> &'static str {
    if need > free {
        "over"
    } else if need.saturating_mul(100) >= free.saturating_mul(MEMORY_WARN_PERCENT) {
        "tight"
    } else {
        "ok"
    }
}

/// What the header of a team shows (§3.6), with or without a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Estimate {
    pub peak_agents: u64,
    pub peak_bytes: u64,
    /// Memory free for agents on the chosen machine.
    pub free_bytes: Option<u64>,
}

impl Estimate {
    /// `ok`, `tight`, `over`, or `unknown` with no machine to compare with.
    pub fn level(&self) -> &'static str {
        self.free_bytes
            .map_or("unknown", |free| memory_level(self.peak_bytes, free))
    }

    /// `{peak_agents, per_agent_bytes, peak_bytes, free_bytes, level, cost}`.
    /// `cost` is null: §3.6 shows one only after a run of the same team.
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "peak_agents": self.peak_agents,
            "per_agent_bytes": AGENT_MEMORY_BYTES,
            "peak_bytes": self.peak_bytes,
            "free_bytes": self.free_bytes,
            "level": self.level(),
            "cost": null,
        })
    }
}

/// The estimate of a team. `None` for a loop in `after`, which never runs.
pub fn estimate(wf: &Workflow, ctx: &Context) -> Option<Estimate> {
    let mut scratch = Vec::new();
    if after_links(wf, &mut scratch) {
        return None;
    }
    let peak_agents = peak_agents(wf, ctx);
    Some(Estimate {
        peak_agents,
        peak_bytes: peak_agents.saturating_mul(AGENT_MEMORY_BYTES),
        free_bytes: ctx.machine.as_ref().and_then(|m| m.free_bytes),
    })
}

/// The estimate of §3.6: the branches of the busiest level of the graph, a
/// step's level being the longest chain of `after` before it. Steps of
/// different levels can overlap in a graph with uneven chains, so this is an
/// estimate, as the header says; the watchdog guards the real number at runtime.
fn peak_agents(wf: &Workflow, ctx: &Context) -> u64 {
    let n = wf.steps.len();
    let mut level = vec![0usize; n];
    for _ in 0..n {
        for (i, step) in wf.steps.iter().enumerate() {
            for a in &step.after {
                if let Some(d) = wf.steps.iter().position(|s| s.id == *a) {
                    level[i] = level[i].max(level[d] + 1);
                }
            }
        }
    }
    let mut busy = vec![0u64; n + 1];
    for (i, step) in wf.steps.iter().enumerate() {
        if step.kind == StepKind::Agent {
            let branches = branch_count(wf, ctx, step).unwrap_or(step.alternate.len().max(1) as u64);
            busy[level[i].min(n)] += branches;
        }
    }
    busy.into_iter().max().unwrap_or(0)
}
