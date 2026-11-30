//! Teams on the runner. `workflow.plan`, the dry run
//! (docs/design/agent-team-builder.md §3.6, docs/protocol.md "Workflow dry run"),
//! gathers the machine's facts from what the runner already holds in memory and
//! reads from disk; it starts no process but read-only git, and writes nothing.
//! The engine ([`engine`], [`run`]) runs what the same answer lists.

pub mod approval;
pub mod engine;
pub mod plan;
pub mod run;
pub mod snapshot;

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Map, Value};
use tmuxedo_protocol::plugin_set::PluginSet;
use tmuxedo_schema::workflow::{self, fill_lines};
use tmuxedo_schema::workflow_check::{self, Context, Machine, MachinePlugin, PluginCaps, RoleEntry};

use crate::api::ApiResult;
use crate::daemon::Daemon;
use crate::worktree;

/// A machine name in messages: what a caller may pass.
const MAX_MACHINE_NAME: usize = 80;

impl Daemon {
    /// The state of a plugin's login, as far as the runner knows: `None` when
    /// it doesn't track one.
    fn login_state(&self, id: &str) -> Option<crate::claude_auth::AuthState> {
        if id == crate::plugin::DEFAULT_PLUGIN {
            self.auth.as_ref().map(|a| a.state)
        } else {
            self.prt.auth.get(id).map(|a| a.state)
        }
    }

    /// The plugins as the checks see them: what each can do, and how it is
    /// here. Nothing is asked of a CLI: the versions and logins are the ones
    /// the runner already tracks.
    fn plan_plugins(
        &self,
        set: Option<&PluginSet>,
        project: Option<&str>,
    ) -> (BTreeMap<String, PluginCaps>, Vec<Value>) {
        let mut caps = BTreeMap::new();
        let mut checks = Vec::new();
        for id in self.plugins.ids() {
            let Some(p) = self.plugins.get(id) else { continue };
            let m = p.manifest();
            let values = set
                .and_then(|s| {
                    project
                        .and_then(|k| s.projects.get(k))
                        .unwrap_or(&s.machine)
                        .get(id)
                        .map(|e| &e.values)
                })
                .cloned()
                .unwrap_or_default();
            let setting = |key: &str| (!key.is_empty()).then(|| values.get(key)?.as_u64()).flatten();
            let ma = m.multi_agent.as_ref();
            caps.insert(
                id.to_string(),
                PluginCaps {
                    name: Some(m.name.clone()),
                    native: ma.is_some_and(|a| a.native()),
                    role_fields: ma.map(|a| a.role_fields.clone()).unwrap_or_default(),
                    hosts: ma.map(|a| a.hosts.clone()).unwrap_or_default(),
                    max_concurrency: ma.and_then(|a| setting(&a.limits.max_concurrency)),
                    max_depth: ma.and_then(|a| setting(&a.limits.max_depth)),
                },
            );
            let version = self.wire.agent_versions.get(id).cloned().flatten();
            let state = self.login_state(id);
            checks.push(json!({
                "plugin": id,
                "name": m.name,
                "enabled": self.plugins.enabled(id),
                "version": version,
                "auth_state": state.map(|s| s.as_str()),
            }));
        }
        (caps, checks)
    }

    /// The generated directory a plugin's agents would start from.
    fn plan_scope(
        &self,
        plugin: &str,
        set: Option<&PluginSet>,
        roles: Option<&tmuxedo_protocol::role_set::RoleSet>,
        project: Option<&str>,
    ) -> Option<crate::plugin_gen::ScopePreview> {
        let live = self.opts.live.enabled();
        if set.is_none() && roles.is_none() && !live {
            return None;
        }
        let empty = PluginSet {
            v: 1,
            items: vec![],
            machine: Default::default(),
            projects: Default::default(),
        };
        let dir = &self.opts.state_dir;
        let exe = &self.opts.hook_exe;
        let skill = self.skill_instructions(plugin);
        let home = std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(std::path::PathBuf::from);
        let host = crate::addon_gen::AgentHost {
            live_tools: live,
            ..crate::addon_gen::AgentHost::of(plugin, dir, exe, home.as_deref())
        };
        let ctx = crate::plugin_gen::Ctx {
            exe,
            skill_text: skill.as_deref(),
            host: Some(&host),
        };
        let ma = self.plugins.get(plugin).and_then(|p| p.manifest().multi_agent.clone());
        crate::plugin_gen::preview_scope(dir, plugin, set.unwrap_or(&empty), roles, ma.as_ref(), project, &ctx)
    }

    /// The folder a request is about: its own, its workspace's, or the focused one's.
    pub(crate) fn plan_folder(&self, p: &Value) -> Option<String> {
        let given = |k: &str| p.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
        match (given("cwd"), given("workspace_id")) {
            (Some(c), _) => Some(
                worktree::expand_tilde(c, &self.opts.home)
                    .to_string_lossy()
                    .into_owned(),
            ),
            (None, Some(w)) => self.state.workspace(w).map(|w| w.cwd.clone()),
            (None, None) => self.state.focused_workspace().map(|w| w.cwd.clone()),
        }
    }

    /// The roles of the person's library in effect in a folder, by id.
    pub(crate) fn library_roles(&self, folder: Option<&str>) -> BTreeMap<String, tmuxedo_protocol::roles::Role> {
        let Some(set) = crate::role_set::load(&self.opts.state_dir) else {
            return BTreeMap::new();
        };
        let keys = crate::role_set::keys(&set);
        let project = folder.and_then(|c| self.projects.project_for(Path::new(c), &self.delivery.machine, &keys));
        set.effective(project.as_deref())
            .into_iter()
            .map(|e| (e.role.id.clone(), e.role.clone()))
            .collect()
    }

    /// The dry run's answer for a team's text. `run`: the number of a run about
    /// to start, which then takes its panes and worktrees from this answer.
    /// `repo`: a repository's team, whose own roles answer their ids.
    pub(crate) fn plan_answer(
        &self,
        p: &Value,
        text: &str,
        inputs: Map<String, Value>,
        run: Option<&str>,
        unapproved: bool,
        repo: Option<&engine::RepoTrust>,
    ) -> ApiResult {
        let trust = p["trust_repository"].as_bool() == Some(true);
        let given = |k: &str| p.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
        let asked = given("cwd").is_some() || given("workspace_id").is_some();
        // A bad request stands whether or not the team needs a repository.
        let source = self.worktree_source(p, trust);
        let (source, no_repo) = match source {
            Ok(s) => (Some(s), None),
            Err(e) if asked && (e.code == "invalid_request" || e.code == "workspace_not_found") => return Err(e),
            Err(e) => (None, Some(e.message)),
        };
        let folder = self.plan_folder(p);

        let mut parsed = workflow::parse(text);
        let mut problems = std::mem::take(&mut parsed.problems);
        let answer = |wf: Option<&workflow::Workflow>| {
            json!({
                "type": "workflow_plan",
                "name": wf.map(|w| w.name.clone()),
                "run": run,
                "unknown": parsed.unknown,
                "panes": [],
                "worktrees": [],
                "files": [],
                "roles": [],
                "checks": [],
                "memory": null,
                "cost": null,
                "problems": [],
                "can_run": false,
            })
        };
        let Some(wf) = parsed.workflow.as_ref() else {
            fill_lines(&mut problems, text);
            problems.sort_by_key(|x| x.severity);
            let mut a = answer(None);
            a["problems"] = json!(problems.iter().map(|x| x.to_json()).collect::<Vec<_>>());
            return Ok(a);
        };

        let state_dir = &self.opts.state_dir;
        let role_set = crate::role_set::load(state_dir);
        let plugin_set = crate::plugin_set::load(state_dir);
        let keys = role_set.as_ref().map(crate::role_set::keys).unwrap_or_default();
        let project = folder
            .as_deref()
            .and_then(|c| self.projects.project_for(Path::new(c), &self.delivery.machine, &keys));
        let effective = role_set
            .as_ref()
            .map(|s| s.effective(project.as_deref()))
            .unwrap_or_default();
        let effective = engine::RepoTrust::overlay(repo, effective);
        let from_repo = |id: &str| repo.is_some_and(|t| t.closure.roles.iter().any(|r| r == id));
        let repo_unapproved = repo.is_some_and(|t| !t.approved);

        let (caps, mut checks) = self.plan_plugins(plugin_set.as_ref(), project.as_deref());
        let mut facts = BTreeMap::new();
        for c in &mut checks {
            let id = c["plugin"].as_str().unwrap_or_default().to_string();
            let installed = c["enabled"] == json!(true) && c["version"].is_string();
            let state = self.login_state(&id);
            // A CLI whose login isn't tracked can't be called signed out.
            let signed_in = state.map(|s| !matches!(s.as_str(), "missing" | "expired" | "failed"));
            c["installed"] = json!(installed);
            c["signed_in"] = json!(signed_in);
            facts.insert(
                id,
                MachinePlugin {
                    installed,
                    signed_in: signed_in.unwrap_or(true),
                },
            );
        }
        let name = given("machine_name")
            .map(|n| n.chars().take(MAX_MACHINE_NAME).collect::<String>())
            .unwrap_or_else(|| "this machine".to_string());
        // What going runs will still start isn't in use yet, and will be.
        let promised = self
            .workflows
            .runs
            .values()
            .filter(|r| r.is_active())
            .flat_map(|r| &r.nodes)
            .flat_map(|n| &n.branches)
            .filter(|b| b.phase == run::Phase::Pending)
            .count() as u64
            * workflow_check::AGENT_MEMORY_BYTES;
        let free_bytes = self
            .opts
            .workflow_free_bytes
            .or_else(|| self.stats.memory_now().map(|m| m.limit.saturating_sub(m.used)))
            .map(|free| free.saturating_sub(promised));
        // A role for any CLI runs on the default one if it's ready, else the first that is.
        let mut ready = facts.iter().filter(|(_, f)| f.installed).map(|(id, _)| id.as_str());
        let any_cli = if facts.get(crate::plugin::DEFAULT_PLUGIN).is_some_and(|f| f.installed) {
            Some(crate::plugin::DEFAULT_PLUGIN)
        } else {
            ready.next()
        }
        .map(str::to_owned);
        let ctx = Context {
            roles: effective
                .iter()
                .map(|e| {
                    (
                        e.role.id.clone(),
                        RoleEntry {
                            role: e.role.clone(),
                            builtin: e.builtin,
                            unapproved: repo_unapproved && from_repo(&e.role.id),
                            secrets_via_mcp: Vec::new(),
                        },
                    )
                })
                .collect(),
            caps,
            machine: Some(Machine {
                name,
                plugins: facts,
                free_bytes,
            }),
            inputs,
            unapproved,
        };
        problems.append(&mut workflow_check::check(wf, &ctx));
        if let Some(t) = repo.filter(|t| t.approved) {
            problems.extend(t.withheld_problems());
        }

        // The plugins the panes use, once each.
        let mut scopes = BTreeMap::new();
        for step in &wf.steps {
            for b in workflow_check::branches(wf, &ctx, step) {
                let Some(cli) = b.cli.or(any_cli.as_deref()) else {
                    continue;
                };
                if !scopes.contains_key(cli) {
                    if let Some(s) = self.plan_scope(cli, plugin_set.as_ref(), role_set.as_ref(), project.as_deref()) {
                        scopes.insert(cli.to_string(), s);
                    }
                }
            }
        }
        let wants_repo = wf.steps.iter().any(|s| s.worktree.is_some());
        let base_branch = source.as_ref().filter(|_| wants_repo).and_then(|s| {
            let root = worktree::canonical(&s.repo_root);
            worktree::list(&s.repo_root, trust)
                .ok()?
                .into_iter()
                .find(|e| worktree::canonical(&e.path) == root)?
                .branch
        });
        let exists = |branch: &str| {
            source
                .as_ref()
                .is_some_and(|s| worktree::branch_exists(&s.repo_root, branch, trust).unwrap_or(false))
        };
        let repo = source.as_ref().map(|s| plan::Repo {
            name: &s.repo_name,
            root: &s.repo_root,
            base_branch: base_branch.as_deref(),
            branch_exists: &exists,
        });
        let mut built = plan::build(
            wf,
            &ctx,
            &plan::Facts {
                run,
                any_cli: any_cli.as_deref(),
                outbox: &self.workflow_outbox(folder.as_deref()),
                folder: folder.as_deref(),
                repo,
                no_repo: no_repo.as_deref(),
                worktree_dir: &self.opts.worktree_dir,
                state_dir,
                roles: &effective,
                scopes: &scopes,
            },
        );
        problems.append(&mut built.problems);
        fill_lines(&mut problems, text);
        problems.sort_by_key(|x| x.severity);
        let can_run = !problems
            .iter()
            .any(|x| matches!(x.severity.as_str(), "error" | "blocks_run"));
        let estimate = workflow_check::estimate(wf, &ctx);
        let mut a = answer(Some(wf));
        a["panes"] = json!(built.panes);
        a["worktrees"] = json!(built.worktrees);
        a["files"] = json!(built.files);
        a["roles"] = json!(snapshot::versions(wf, &effective));
        for c in &mut checks {
            if let Some(o) = c.as_object_mut() {
                o.remove("enabled");
            }
        }
        // Only the CLIs this team uses, in the order the panes first name them.
        let mut used: Vec<&str> = Vec::new();
        for pane in &built.panes {
            if let Some(id) = pane["plugin"].as_str() {
                if !used.contains(&id) {
                    used.push(id);
                }
            }
        }
        a["checks"] = json!(used
            .iter()
            .map(|id| {
                checks.iter().find(|c| c["plugin"] == json!(id)).cloned().unwrap_or_else(
                    || json!({ "plugin": id, "name": id, "version": null, "auth_state": null, "installed": false, "signed_in": null }),
                )
            })
            .collect::<Vec<_>>());
        a["memory"] = estimate.map_or(Value::Null, |e| e.to_json());
        a["problems"] = json!(problems.iter().map(|x| x.to_json()).collect::<Vec<_>>());
        a["can_run"] = json!(can_run);
        Ok(a)
    }
}
