//! What a run of a team would create (docs/design/agent-team-builder.md §3.6):
//! panes, worktrees and files, worked out from the team and facts the caller
//! gathered. No git, no process, no write: [`build`] only reads whether a path
//! exists. The engine will take its panes and worktrees from this function, so
//! the dry run and the run cannot disagree.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tmuxedo_protocol::role_set::RoleSetEntry;
use tmuxedo_schema::workflow::{Severity, Step, StepKind, Workflow, WorkflowProblem};
use tmuxedo_schema::workflow_check::{branch_count, branches, Context};

use crate::plugin_gen::ScopePreview;
use crate::{role_launch, worktree};

/// How a dry run writes a run number it doesn't have yet.
pub const RUN_PLACEHOLDER: &str = "{run}";
/// Stands in for [`RUN_PLACEHOLDER`] while a name is checked and cut to a slug.
const RUN_TOKEN: &str = "zrunz";

/// The repository the worktrees branch from.
pub struct Repo<'a> {
    pub name: &'a str,
    pub root: &'a Path,
    /// What `HEAD` is on, for "branches from main".
    pub base_branch: Option<&'a str>,
    /// Whether a branch exists (read only).
    pub branch_exists: &'a dyn Fn(&str) -> bool,
}

/// What the plan reads besides the team.
pub struct Facts<'a> {
    /// The run number, once there is one; a dry run has none.
    pub run: Option<&'a str>,
    /// Who runs a role written for any CLI: picked now, so the plan names it.
    pub any_cli: Option<&'a str>,
    /// Where a run's diffs go (`docs/protocol.md` "Workflow runs").
    pub outbox: &'a Path,
    /// The folder a pane without a worktree runs in.
    pub folder: Option<&'a str>,
    pub repo: Option<Repo<'a>>,
    /// Why there is no repository to use, as a sentence.
    pub no_repo: Option<&'a str>,
    pub worktree_dir: &'a Path,
    pub state_dir: &'a Path,
    /// The roles effective in the folder.
    pub roles: &'a [&'a RoleSetEntry],
    /// The generated directory of each plugin the plan uses.
    pub scopes: &'a BTreeMap<String, ScopePreview>,
}

/// A branch's diff in the outbox. One flat name: the files list and its
/// retention read the outbox's top level only.
pub fn diff_name(run: &str, step: &str, index: u32) -> String {
    format!("wf-{run}-{step}-{index}.diff")
}

/// The answer's lists.
#[derive(Debug, Default)]
pub struct Plan {
    pub panes: Vec<Value>,
    pub worktrees: Vec<Value>,
    pub files: Vec<Value>,
    pub problems: Vec<WorkflowProblem>,
}

fn problem(sev: Severity, code: &'static str, i: usize, step: &Step, message: String) -> WorkflowProblem {
    let mut p = WorkflowProblem::new(sev, code, format!("step.{i}"), message);
    p.step = Some(step.id.clone());
    p
}

fn run_label<'a>(f: &Facts<'a>) -> &'a str {
    f.run.unwrap_or(RUN_PLACEHOLDER)
}

/// A worktree name with its placeholders filled. `Err` names what can't be.
/// A dry run's `{run}` comes back as [`RUN_TOKEN`].
fn expand(template: &str, index: u32, wf: &Workflow, ctx: &Context, run: Option<&str>) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            return Err(rest[open..].to_string());
        };
        let word = &after[..close];
        match word {
            "i" => out.push_str(&index.to_string()),
            "run" => out.push_str(run.unwrap_or(RUN_TOKEN)),
            _ => {
                let value = word.strip_prefix("inputs.").and_then(|name| {
                    ctx.inputs
                        .get(name)
                        .or_else(|| wf.inputs.get(name)?.default.as_ref())
                        .and_then(|v| match v {
                            Value::String(s) => Some(s.clone()),
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        })
                });
                match value {
                    Some(v) => out.push_str(&v),
                    None => return Err(format!("{{{word}}}")),
                }
            }
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The helpers a step's agent may call.
fn helpers_of(step: &Step, ctx: &Context) -> Vec<String> {
    match &step.subagents {
        Some(list) => list.clone(),
        None => step
            .role
            .as_ref()
            .and_then(|r| ctx.roles.get(&r.id))
            .map(|e| e.role.delegates.clone())
            .unwrap_or_default(),
    }
}

/// Everything [`Plan`] says about one team. The team's own checks are
/// `tmuxedo_schema::workflow_check::check`; these are the ones that need paths.
pub fn build(wf: &Workflow, ctx: &Context, f: &Facts) -> Plan {
    let mut plan = Plan::default();
    let mut files: BTreeMap<String, Value> = BTreeMap::new();
    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
    let roles_dir = f.state_dir.join("roles");
    let run = run_label(f);
    files.insert(
        format!("run:{run}"),
        json!({
            "kind": "run_record",
            "path": super::run::record_path(f.state_dir, run),
            "when": "at_start",
            "exists": false,
        }),
    );
    let mut no_repo_said = false;
    for (i, step) in wf.steps.iter().enumerate() {
        if step.kind == StepKind::Gate {
            continue;
        }
        let entry = step
            .role
            .as_ref()
            .and_then(|r| f.roles.iter().copied().find(|e| e.role.id == r.id));
        if let (Some(r), Some(e)) = (&step.role, entry) {
            if let Some(v) = r.version.filter(|v| *v != e.version) {
                plan.problems.push(problem(
                    Severity::Error,
                    "role_version_missing",
                    i,
                    step,
                    format!(
                        "Step \"{}\" asks for {} v{v}, and this machine has v{}. Use the current version or pin that one.",
                        step.id, e.role.name, e.version
                    ),
                ));
            }
        }
        if step.fanout.is_some() && branch_count(wf, ctx, step).is_none() {
            plan.problems.push(problem(
                Severity::Warning,
                "fanout_unknown",
                i,
                step,
                format!(
                    "Step \"{}\" takes its number of branches from an input with no value yet. Fill it in to see them all.",
                    step.id
                ),
            ));
        }
        if let Some(w) = step.done_when.as_deref().filter(|w| *w != "turn.completed") {
            let shown: String = w.chars().take(40).collect();
            plan.problems.push(problem(
                Severity::Error,
                "done_when_unknown",
                i,
                step,
                format!(
                    "Step \"{}\" says done_when = \"{shown}\", and turn.completed is the only one that exists.",
                    step.id
                ),
            ));
        }
        let list = branches(wf, ctx, step);
        if step.worktree.is_none() && list.len() > 1 {
            plan.problems.push(problem(
                Severity::Warning,
                "shared_folder",
                i,
                step,
                format!(
                    "The {} branches of step \"{}\" would all work in one folder. Give the step a worktree name such as wf-{{run}}-{{i}}.",
                    list.len(),
                    step.id
                ),
            ));
        }
        let helpers = helpers_of(step, ctx);
        for b in &list {
            let cli = b.cli.or(f.any_cli);
            let mut pane = json!({
                "step": step.id,
                "branch": step.fanout.as_ref().map(|_| b.index),
                "plugin": cli,
                "role": entry.map(|e| json!({ "id": e.role.id, "ref": e.r#ref, "version": e.version, "hash": e.hash })),
                "helpers": helpers,
                "worktree": null,
                "cwd": f.folder,
            });
            if let Some(t) = &step.title {
                pane["title"] = json!(t);
            }
            if let (Some(e), Some(cli)) = (entry, cli) {
                let l = role_launch::pane_launch(cli, &e.role, &roles_dir);
                pane["not_applied"] = json!(l.not_applied);
                if let Some((path, _)) = l.file {
                    files.insert(
                        path.to_string_lossy().into_owned(),
                        json!({
                            "kind": "role_instructions",
                            "path": path,
                            "plugin": cli,
                            "when": "at_start",
                            "exists": path.exists(),
                        }),
                    );
                }
            }
            if let Some(cli) = cli {
                if let Some(s) = f.scopes.get(cli) {
                    for rel in &s.files {
                        let path = s.dir.join(rel);
                        files.entry(path.to_string_lossy().into_owned()).or_insert_with(|| {
                            json!({
                                "kind": "generated",
                                "path": path,
                                "plugin": cli,
                                "when": "at_start",
                                "exists": path.exists(),
                            })
                        });
                    }
                }
            }
            if let Some(template) = &step.worktree {
                match (&f.repo, expand(template, b.index, wf, ctx, f.run)) {
                    (None, _) => {
                        if !no_repo_said {
                            no_repo_said = true;
                            let why = f.no_repo.unwrap_or("No folder was given.");
                            plan.problems.push(problem(
                                Severity::Error,
                                "not_git_repo",
                                i,
                                step,
                                format!("Step \"{}\" needs a Git repository for its worktrees. {why}", step.id),
                            ));
                        }
                    }
                    (Some(_), Err(what)) => plan.problems.push(problem(
                        Severity::Error,
                        "worktree_name_unknown",
                        i,
                        step,
                        format!(
                            "The worktree name of step \"{}\" uses {what}, which has no value. Fill in the input or change the name.",
                            step.id
                        ),
                    )),
                    (Some(repo), Ok(name)) => {
                        if !worktree::valid_ref_name(&name) {
                            plan.problems.push(problem(
                                Severity::Error,
                                "worktree_name_bad",
                                i,
                                step,
                                format!(
                                    "The worktree name of step \"{}\" isn't a usable branch name. Use letters, digits, ., _, - and /.",
                                    step.id
                                ),
                            ));
                        } else {
                            let path = worktree::default_checkout_path(f.worktree_dir, repo.name, &name);
                            let placeholder = name.contains(RUN_TOKEN);
                            let shown = name.replace(RUN_TOKEN, RUN_PLACEHOLDER);
                            let shown_path = PathBuf::from(path.to_string_lossy().replace(RUN_TOKEN, RUN_PLACEHOLDER));
                            if !paths.insert(path.clone()) {
                                plan.problems.push(problem(
                                    Severity::Error,
                                    "worktree_collision",
                                    i,
                                    step,
                                    format!(
                                        "Two agents would use the same worktree, {shown}, the second in step \"{}\". Put {{i}} in the name.",
                                        step.id
                                    ),
                                ));
                            } else {
                                // A name still waiting for its run number can't be taken yet.
                                let taken = !placeholder && (repo.branch_exists)(&name);
                                let there = !placeholder && path.exists();
                                if taken || there {
                                    plan.problems.push(problem(
                                        Severity::Error,
                                        if taken { "branch_exists" } else { "worktree_exists" },
                                        i,
                                        step,
                                        format!(
                                            "{shown} already exists, so step \"{}\" can't start there. Change the worktree name.",
                                            step.id
                                        ),
                                    ));
                                }
                                plan.worktrees.push(json!({
                                    "step": step.id,
                                    "branch_index": b.index,
                                    "branch": shown,
                                    "path": shown_path,
                                    "repo": repo.root,
                                    "base": "HEAD",
                                    "base_branch": repo.base_branch,
                                }));
                            }
                            pane["worktree"] = json!(shown);
                            pane["cwd"] = json!(shown_path);
                            let name = diff_name(run, &step.id, b.index);
                            files.insert(
                                format!("outbox:{name}"),
                                json!({
                                    "kind": "outbox",
                                    "path": f.outbox.join(&name),
                                    "when": "after_step",
                                    "exists": false,
                                }),
                            );
                        }
                    }
                }
            }
            plan.panes.push(pane);
        }
    }
    plan.files = files.into_values().collect();
    plan
}

#[cfg(test)]
mod tests {
    use super::*;
    use tmuxedo_schema::workflow::parse;

    const TEAM: &str = r#"
schema = 1
name = "t"
inputs = { n = { type = "int", default = 2 }, tag = { type = "text" } }
[[step]]
id = "build"
fanout = "{inputs.n}"
worktree = "wf-{run}-{i}"
agent = { plugin = "claude" }
prompt = "x"
"#;

    fn team(text: &str) -> Workflow {
        let p = parse(text);
        p.workflow.unwrap_or_else(|| panic!("{:?}", p.problems))
    }

    fn run_plan(text: &str, run: Option<&str>, ctx: &Context) -> Plan {
        let wf = team(text);
        let no = |_: &str| false;
        let scopes = BTreeMap::new();
        build(
            &wf,
            ctx,
            &Facts {
                run,
                any_cli: None,
                outbox: Path::new("/nonexistent/outbox"),
                folder: Some("/r"),
                repo: Some(Repo {
                    name: "repo",
                    root: Path::new("/r"),
                    base_branch: Some("main"),
                    branch_exists: &no,
                }),
                no_repo: None,
                worktree_dir: Path::new("/nonexistent/wt"),
                state_dir: Path::new("/nonexistent/state"),
                roles: &[],
                scopes: &scopes,
            },
        )
    }

    #[test]
    fn a_dry_run_shows_where_the_run_number_goes_and_a_run_fills_it_in() {
        let ctx = Context::default();
        let dry = run_plan(TEAM, None, &ctx);
        assert_eq!(dry.worktrees[1]["branch"], "wf-{run}-2");
        assert_eq!(dry.worktrees[1]["path"], "/nonexistent/wt/repo/wf-{run}-2");
        assert!(dry.problems.is_empty(), "{:?}", dry.problems);
        let real = run_plan(TEAM, Some("12"), &ctx);
        assert_eq!(real.worktrees[1]["branch"], "wf-12-2");
        assert_eq!(real.worktrees[1]["path"], "/nonexistent/wt/repo/wf-12-2");
        assert_eq!(real.panes[1]["cwd"], "/nonexistent/wt/repo/wf-12-2");
    }

    #[test]
    fn an_input_changes_the_number_of_panes_and_is_never_written_into_a_bad_branch() {
        let mut ctx = Context::default();
        ctx.inputs.insert("n".into(), json!(3));
        assert_eq!(run_plan(TEAM, None, &ctx).panes.len(), 3);
        let bad = TEAM.replace("wf-{run}-{i}", "x{inputs.tag}{i}");
        ctx.inputs.insert("tag".into(), json!("../../etc"));
        let p = run_plan(&bad, None, &ctx);
        assert!(p.worktrees.is_empty());
        assert_eq!(p.problems[0].code, "worktree_name_bad");
        assert!(!p.problems[0].message.contains("etc"));
    }

    #[test]
    fn a_name_with_no_value_or_no_number_of_its_own_is_a_problem() {
        let ctx = Context::default();
        let unknown = TEAM.replace("wf-{run}-{i}", "x{inputs.tag}{i}");
        assert_eq!(run_plan(&unknown, None, &ctx).problems[0].code, "worktree_name_unknown");
        let same = TEAM.replace("wf-{run}-{i}", "wf-{run}");
        let p = run_plan(&same, None, &ctx);
        assert_eq!(p.problems[0].code, "worktree_collision");
        assert_eq!(p.worktrees.len(), 1);
    }

    #[test]
    fn a_way_of_being_done_that_does_not_exist_is_an_error() {
        let team = TEAM.replace("prompt = \"x\"", "prompt = \"x\"\ndone_when = \"tests.green\"");
        assert_eq!(
            run_plan(&team, None, &Context::default()).problems[0].code,
            "done_when_unknown"
        );
        let fine = TEAM.replace("prompt = \"x\"", "prompt = \"x\"\ndone_when = \"turn.completed\"");
        assert!(run_plan(&fine, None, &Context::default()).problems.is_empty());
    }

    #[test]
    fn a_run_names_the_files_it_will_write() {
        let p = run_plan(TEAM, Some("12"), &Context::default());
        let paths: Vec<&str> = p.files.iter().map(|f| f["path"].as_str().unwrap()).collect();
        assert!(paths.contains(&"/nonexistent/outbox/wf-12-build-2.diff"), "{paths:?}");
        assert!(
            paths.contains(&"/nonexistent/state/workflows/runs/12.json"),
            "{paths:?}"
        );
    }

    #[test]
    fn a_fan_out_without_worktrees_says_so() {
        let shared = TEAM.replace("worktree = \"wf-{run}-{i}\"\n", "");
        let p = run_plan(&shared, None, &Context::default());
        assert_eq!(p.problems[0].code, "shared_folder");
        assert_eq!(p.panes[0]["cwd"], "/r");
    }
}
