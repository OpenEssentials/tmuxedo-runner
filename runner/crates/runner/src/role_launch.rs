//! A role as an agent launch (docs/design/agent-team-builder.md §2.2, §2.4):
//! the arguments `agent.start {role}` adds for a pane of its own, the name a
//! builder gives a role offered as a helper (crate::plugin_gen), and the
//! match from a helper back to its role (`children[].roleId`).
//!
//! Everything in a role is text someone wrote, so nothing from it reaches a
//! shell or a flag position: a model is a single word that cannot start
//! with `-`, instructions go into a file named by its hash, and no role ever
//! adds a plugin's dangerous switch or a permission wider than the user's
//! own (the access presets only narrow). What a role can add is the user's
//! own items, for its own pane ([`add_scope`]).

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tmuxedo_protocol::plugin_set::{PluginSet, PluginSetEntry, PluginSetItem};
use tmuxedo_protocol::role_set::{RoleSet, RoleSetEntry};
use tmuxedo_protocol::roles::{Role, ROLE_ANY_CLI, ROLE_INSTRUCTIONS_MAX_BYTES};

use crate::plugin::manifest::MultiAgentSection;

/// The Claude Code plugin the builder writes helpers into; Claude may name a
/// plugin's helper `<plugin>:<agent>`.
pub const CLAUDE_PLUGIN: &str = "tmuxedo-items";
/// The plugin a pane started as a role gets for what its scope's plugin lacks.
pub const ROLE_LAYER_PLUGIN: &str = "tmuxedo-role";
/// Longest helper name a builder writes.
pub const HELPER_NAME_MAX: usize = 32;

/// The name a builder gives the role `id` as a helper: `a-z 0-9 -` (what
/// every CLI's helper format and a file name accept), no leading or trailing
/// `-`, at most [`HELPER_NAME_MAX`]. A valid role id is its own name. None
/// when nothing usable is left.
pub fn helper_name(id: &str) -> Option<String> {
    let mapped: String = id
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .collect();
    let mut out = mapped.trim_start_matches('-').to_string();
    out.truncate(HELPER_NAME_MAX);
    let out = out.trim_end_matches('-').to_string();
    (out.len() >= 2).then_some(out)
}

/// A model name safe as one argument: `A-Z a-z 0-9 . _ : / @ + -`, not
/// starting with `-`, at most 80.
pub fn safe_model(s: &str) -> Option<&str> {
    let ok = |c: char| c.is_ascii_alphanumeric() || "._:/@+-".contains(c);
    let fine = !s.is_empty() && s.len() <= 80 && !s.starts_with('-') && s.chars().all(ok);
    fine.then_some(s)
}

/// The role's model for `plugin`.
pub fn model_for<'a>(role: &'a Role, plugin: &str) -> Option<&'a str> {
    role.model.get(plugin).map(String::as_str)
}

/// Whether a role may run on `plugin` at all (its own pane).
pub fn runs_on(role: &Role, plugin: &str) -> bool {
    role.cli == ROLE_ANY_CLI || role.cli == plugin
}

/// Claude Code helper tools for an access preset when the role lists none:
/// read-only reads, edit adds editing, edit+shell adds the shell, full
/// leaves the list out (the helper has what its parent has).
pub fn claude_tools_for_access(access: &str) -> Option<&'static str> {
    match access {
        "read-only" => Some("Read, Grep, Glob"),
        "edit" => Some("Read, Grep, Glob, Edit, Write"),
        "edit+shell" => Some("Read, Grep, Glob, Edit, Write, Bash"),
        _ => None,
    }
}

/// What `agent.start {role}` adds, and what of the role it could not apply.
#[derive(Debug, Default, PartialEq)]
pub struct PaneLaunch {
    pub args: Vec<String>,
    /// Instructions to write before the launch: (file, text).
    pub file: Option<(PathBuf, String)>,
    pub applied: Vec<&'static str>,
    pub not_applied: Vec<&'static str>,
}

impl PaneLaunch {
    /// `field` was or was not applied, whatever was said about it before.
    fn note(&mut self, done: bool, field: &'static str) {
        self.applied.retain(|f| *f != field);
        self.not_applied.retain(|f| *f != field);
        if done {
            self.applied.push(field);
        } else {
            self.not_applied.push(field);
        }
    }
}

/// The arguments a pane of its own gets from `role` on `plugin`, before the
/// user's own. `dir` is where an instructions file goes (named by the hash
/// of its text). Only narrowing settings are used: read-only is Claude's
/// plan mode and Codex's read-only sandbox; edit is Codex's workspace
/// sandbox; nothing else changes the user's permission prompts.
pub fn pane_launch(plugin: &str, role: &Role, dir: &Path) -> PaneLaunch {
    let mut l = PaneLaunch::default();
    if let Some(m) = model_for(role, plugin) {
        match safe_model(m) {
            Some(m) => {
                l.args.extend(["--model".to_string(), m.to_string()]);
                l.applied.push("model");
            }
            None => l.not_applied.push("model"),
        }
    }
    let instructions = role.instructions.trim_end();
    if !instructions.is_empty() {
        if plugin == "claude" && instructions.len() <= ROLE_INSTRUCTIONS_MAX_BYTES {
            let digest = hex::encode(&Sha256::digest(instructions.as_bytes())[..12]);
            let path = dir.join(format!("{digest}.md"));
            l.args.push("--append-system-prompt-file".into());
            l.args.push(path.to_string_lossy().into_owned());
            l.file = Some((path, format!("{instructions}\n")));
            l.applied.push("instructions");
        } else {
            // Codex shares one developer_instructions with tmuxedo's own (the last wins).
            l.not_applied.push("instructions");
        }
    }
    let access = match (plugin, role.access.as_str()) {
        ("claude", "read-only") => Some(["--permission-mode", "plan"]),
        ("codex", "read-only") => Some(["--sandbox", "read-only"]),
        ("codex", "edit" | "edit+shell") => Some(["--sandbox", "workspace-write"]),
        (_, "full") => None,
        _ => {
            l.not_applied.push("access");
            None
        }
    };
    if let Some(a) = access {
        l.args.extend(a.iter().map(|s| s.to_string()));
        l.applied.push("access");
    }
    if !role.tools_allow.is_empty() || !role.tools_deny.is_empty() {
        l.not_applied.push("tools");
    }
    if !role.mcp.is_empty() {
        l.not_applied.push("mcp");
    }
    if !role.skills.is_empty() {
        l.not_applied.push("skills");
    }
    if !role.secrets.is_empty() {
        l.not_applied.push("secrets");
    }
    // A role never adds what only the plugin's dangerous switch may.
    if crate::plugin_gen::dangerous_arg(plugin, &l.args).is_some() {
        l.args.clear();
        l.file = None;
        l.applied.clear();
        l.not_applied = vec!["model", "instructions", "access"];
    }
    l
}

/// Where a pane started as a role runs, for what the role asks of the scope.
pub struct PaneScope<'a> {
    pub roles: &'a RoleSet,
    pub project: Option<&'a str>,
    pub items: Option<&'a PluginSet>,
    pub multi_agent: Option<&'a MultiAgentSection>,
    /// The runner binary (MCP servers that name a secret start through it).
    pub exe: &'a Path,
}

/// The roles `role` may call, directly or through another, as the scope
/// means each id. Ids the scope does not have are returned apart.
fn delegates_closure<'a>(role: &Role, effective: &[&'a RoleSetEntry]) -> (Vec<&'a RoleSetEntry>, bool) {
    let mut queue: VecDeque<String> = role.delegates.iter().cloned().collect();
    let mut seen: BTreeSet<String> = BTreeSet::from([role.id.clone()]);
    let mut out = vec![];
    let mut unknown = false;
    while let Some(id) = queue.pop_front() {
        if !seen.insert(id.clone()) {
            continue;
        }
        match effective.iter().find(|e| e.role.id == id) {
            Some(e) => {
                queue.extend(e.role.delegates.iter().cloned());
                out.push(*e);
            }
            None => unknown = true,
        }
    }
    (out, unknown)
}

/// The parts of a role that depend on its surroundings, added to `l`:
///
/// - **limits**: the CLI's own settings, where the manifest names them. Its
///   thread cap counts the main agent, so `max_subagents` + 1.
/// - **delegates**: a role of the user's is already offered by the scope; a
///   built-in is written into a layer for this pane. A role with no room for
///   helpers (`max_subagents` or `max_depth` 0) gets none.
/// - **mcp, skills**: the role's and its delegates' (helpers share the
///   pane). What the scope has on stays; an item that is off comes in the
///   layer, so only this pane gets it (agent-team-builder.md §2.2). Codex's
///   skills share one argument that the last one given replaces, so they
///   are not added there.
///
/// Files go under `dir/layers/<hash>`. Only this function's arguments are
/// added; a layer whose arguments a plugin's dangerous check refuses is not used.
pub fn add_scope(l: &mut PaneLaunch, plugin: &str, role: &Role, at: &PaneScope, dir: &Path) -> std::io::Result<()> {
    let empty_set = PluginSet {
        v: 1,
        items: vec![],
        machine: Default::default(),
        projects: Default::default(),
    };
    let ma = at.multi_agent.filter(|m| m.native());
    let mut limit_args = vec![];
    if role.max_subagents.is_some() || role.max_depth.is_some() {
        let keys = ma.map(|m| (m.limits.max_concurrency.as_str(), m.limits.max_depth.as_str()));
        let (threads, depth) = keys.unwrap_or(("", ""));
        let mut pair = |key: &str, n: Option<u64>| {
            let (true, false, Some(n)) = (plugin == "codex", key.is_empty(), n) else {
                return n.is_none();
            };
            limit_args.extend(["-c".to_string(), format!("{key}={n}")]);
            true
        };
        let done_threads = pair(threads, role.max_subagents.map(|n| n + 1));
        let done_depth = pair(depth, role.max_depth);
        l.note(done_threads && done_depth, "limits");
    }

    let effective = at.roles.effective(at.project);
    let no_room = role.max_subagents == Some(0) || role.max_depth == Some(0);
    let (closure, unknown) = if no_room {
        (vec![], false)
    } else {
        delegates_closure(role, &effective)
    };
    let hosted_here: Vec<&RoleSetEntry> = closure
        .iter()
        .copied()
        .filter(|e| ma.is_some_and(|m| m.hosts_role(&e.role.cli)))
        .collect();
    if !role.delegates.is_empty() {
        l.note(!no_room && !unknown && hosted_here.len() == closure.len(), "delegates");
    }
    let layer_roles: Vec<&RoleSetEntry> = hosted_here.iter().copied().filter(|e| e.builtin).collect();

    let set = at.items.unwrap_or(&empty_set);
    let entry = set.entry(plugin, at.project);
    let find = |ids: Option<&Vec<String>>, kind: &str, name: &str| -> Option<&PluginSetItem> {
        ids?.iter()
            .filter_map(|id| set.item(id))
            .find(|i| i.kind == kind && i.name == name)
    };
    let mut layer_items: Vec<String> = vec![];
    for (kind, field, names) in [
        ("mcp", "mcp", gather(role, &hosted_here, |r| &r.mcp)),
        ("skill", "skills", gather(role, &hosted_here, |r| &r.skills)),
    ] {
        if names.is_empty() {
            continue;
        }
        let mut all = true;
        for name in &names {
            if find(entry.map(|e| &e.items), kind, name).is_some() {
                continue;
            }
            let layered = !matches!((plugin, kind), ("codex", "skill")) && matches!(plugin, "claude" | "codex");
            match find(entry.map(|e| &e.role_items), kind, name).filter(|_| layered) {
                Some(i) => layer_items.push(i.id.clone()),
                None => all = false,
            }
        }
        l.note(all, field);
    }

    if layer_roles.is_empty() && layer_items.is_empty() && limit_args.is_empty() {
        return Ok(());
    }
    let mut args = vec![];
    if !layer_roles.is_empty() || !layer_items.is_empty() {
        let ctx = crate::plugin_gen::Ctx {
            exe: at.exe,
            skill_text: None,
            host: None,
        };
        let helpers = crate::plugin_gen::Helpers {
            roles: &layer_roles,
            multi_agent: at.multi_agent,
            role_layer: true,
        };
        let synth = PluginSetEntry {
            items: layer_items,
            ..Default::default()
        };
        let root = dir.join("layers");
        let hash = crate::plugin_gen::write_scope(&root, plugin, set, &synth, &helpers, &ctx)?;
        if let Some(hash) = hash {
            let built = crate::plugin_gen::build_scope(plugin, set, &synth, &helpers, &ctx, &root.join(&hash));
            args = built.argv;
            crate::plugin_gen::prune(&root, &BTreeSet::from([hash]));
        }
    }
    args.extend(limit_args);
    if crate::plugin_gen::dangerous_arg(plugin, &args).is_some() {
        return Ok(());
    }
    args.append(&mut l.args);
    l.args = args;
    Ok(())
}

/// A list field of the role and of the helpers that share its pane, each name once.
fn gather(role: &Role, helpers: &[&RoleSetEntry], field: impl Fn(&Role) -> &Vec<String>) -> Vec<String> {
    let mut out = BTreeSet::new();
    out.extend(field(role).iter().cloned());
    for e in helpers {
        out.extend(field(&e.role).iter().cloned());
    }
    out.into_iter().collect()
}

/// Whether `plugin` (its `[multi_agent]`) can run `e` as a helper: the
/// plugin writes helpers, the role is written for it (or for any CLI), and
/// it is not a built-in nobody copied.
pub fn hosted(ma: Option<&MultiAgentSection>, e: &RoleSetEntry) -> bool {
    !e.builtin && ma.is_some_and(|m| m.hosts_role(&e.role.cli))
}

/// The role a helper named `name` (as its CLI reports it) was built from,
/// among the roles effective in `project`. Claude may prefix a plugin's
/// helper with the plugin's name.
pub fn role_of_helper(
    set: &RoleSet,
    project: Option<&str>,
    plugin: &str,
    ma: Option<&MultiAgentSection>,
    name: &str,
) -> Option<String> {
    let name = name.trim();
    let layer = plugin == "claude" && name.starts_with(&format!("{ROLE_LAYER_PLUGIN}:"));
    let bare = match plugin {
        "claude" => [CLAUDE_PLUGIN, ROLE_LAYER_PLUGIN]
            .iter()
            .find_map(|p| name.strip_prefix(p)?.strip_prefix(':'))
            .unwrap_or(name),
        _ => name,
    };
    set.effective(project)
        .into_iter()
        // A built-in is a helper only in the layer of a pane that delegates to it.
        .filter(|e| hosted(ma, e) || (layer && ma.is_some_and(|m| m.hosts_role(&e.role.cli))))
        .find(|e| helper_name(&e.role.id).as_deref() == Some(bare))
        .map(|e| e.role.id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tmuxedo_protocol::roles::parse_role;

    fn role(v: serde_json::Value) -> Role {
        let mut doc = json!({ "schema": 1, "id": "reviewer", "name": "Reviewer" });
        for (k, x) in v.as_object().unwrap() {
            doc[k] = x.clone();
        }
        parse_role(&doc).unwrap()
    }

    #[test]
    fn helper_names_keep_to_the_safe_charset() {
        assert_eq!(helper_name("reviewer").as_deref(), Some("reviewer"));
        assert_eq!(helper_name("../../etc/passwd").as_deref(), Some("etc-passwd"));
        assert_eq!(helper_name("Re View;rm -rf ~").as_deref(), Some("re-view-rm--rf"));
        assert_eq!(helper_name("a--b").as_deref(), Some("a--b"));
        assert_eq!(helper_name(&"a".repeat(80)).unwrap().len(), HELPER_NAME_MAX);
        assert_eq!(helper_name("$(x)"), None);
        assert_eq!(helper_name("-"), None);
    }

    #[test]
    fn a_model_is_one_safe_word() {
        assert_eq!(safe_model("gpt-5-codex"), Some("gpt-5-codex"));
        assert_eq!(safe_model("claude-opus-4@2025"), Some("claude-opus-4@2025"));
        assert_eq!(safe_model("--dangerously-skip-permissions"), None);
        assert_eq!(safe_model("a b"), None);
        assert_eq!(safe_model("x;y"), None);
        assert_eq!(safe_model("$(id)"), None);
    }

    #[test]
    fn a_pane_gets_model_instructions_and_narrowing_access_only() {
        let dir = Path::new("/state/roles");
        let r = role(
            json!({ "model": { "claude": "opus", "codex": "gpt-5" }, "instructions": "Review.\n",
                             "tools": { "deny": ["Bash"] }, "mcp": ["github"] }),
        );
        let l = pane_launch("claude", &r, dir);
        assert_eq!(
            l.args[..4],
            ["--model", "opus", "--append-system-prompt-file", l.args[3].as_str()]
        );
        assert!(l.args[3].starts_with("/state/roles/") && l.args[3].ends_with(".md"));
        assert_eq!(l.args[4..], ["--permission-mode", "plan"]);
        assert_eq!(l.file.as_ref().unwrap().1, "Review.\n");
        assert_eq!(l.not_applied, ["tools", "mcp"]);
        let l = pane_launch("codex", &r, dir);
        assert_eq!(l.args, ["--model", "gpt-5", "--sandbox", "read-only"]);
        assert!(l.not_applied.contains(&"instructions"));
        let l = pane_launch("cursor", &r, dir);
        assert!(l.args.is_empty() && l.not_applied.contains(&"access"));
    }

    fn caps(plugin: &str) -> Option<MultiAgentSection> {
        crate::plugin::Host::builtin()
            .get(plugin)?
            .manifest()
            .multi_agent
            .clone()
    }

    fn set_of(roles: serde_json::Value, machine: serde_json::Value) -> RoleSet {
        let rows: Vec<serde_json::Value> = roles
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let id = r["id"].as_str().unwrap();
                let builtin = r.get("name").is_none();
                let mut role = r.clone();
                if builtin {
                    role["name"] = json!(id);
                }
                let r#ref = if builtin {
                    format!("builtin:{id}")
                } else {
                    format!("u-{id}")
                };
                let hash = "0".repeat(64);
                json!({ "ref": r#ref, "version": 1, "hash": hash, "builtin": builtin, "role": role })
            })
            .collect();
        tmuxedo_protocol::role_set::parse_role_set(
            &json!({ "v": 1, "roles": rows, "machine": machine, "projects": {} }),
        )
        .unwrap()
    }

    /// `github` and `checklist` are off here (`roleItems`); `docs` and `on-skill` are on.
    fn items() -> PluginSet {
        let mcp = |command: &str| json!({ "transport": "stdio", "command": [command, "--stdio"] });
        let entry = json!({ "items": ["i-docs", "i-on"], "roleItems": ["i-gh", "i-chk"] });
        tmuxedo_protocol::plugin_set::parse_plugin_set(&json!({
            "v": 1,
            "items": [
                { "id": "i-gh", "kind": "mcp", "name": "github", "version": 1, "definition": mcp("gh-mcp") },
                { "id": "i-docs", "kind": "mcp", "name": "docs", "version": 1, "definition": mcp("docs-mcp") },
                { "id": "i-chk", "kind": "skill", "name": "checklist", "version": 1, "definition": { "description": "d", "body": "b" } },
                { "id": "i-on", "kind": "skill", "name": "on-skill", "version": 1, "definition": { "description": "d", "body": "b" } },
            ],
            "machine": { "claude": entry, "codex": entry, "cursor": entry },
            "projects": {},
        }))
        .unwrap()
    }

    fn launch(plugin: &str, r: &Role, roles: &RoleSet, dir: &Path) -> PaneLaunch {
        let mut l = pane_launch(plugin, r, dir);
        let set = items();
        let ma = caps(plugin);
        let at = PaneScope {
            roles,
            project: None,
            items: Some(&set),
            multi_agent: ma.as_ref(),
            exe: Path::new("/bin/tmuxedo"),
        };
        add_scope(&mut l, plugin, r, &at, dir).unwrap();
        l
    }

    #[test]
    fn a_pane_gets_its_builtin_delegates_in_a_layer_of_its_own() {
        let d = tempfile::tempdir().unwrap();
        let roles = set_of(
            json!([{ "id": "explorer", "purpose": "Finds things." }, { "id": "mate", "name": "Mate", "access": "full" }]),
            json!(["builtin:explorer", "u-mate"]),
        );
        let r = role(json!({ "access": "full", "delegates": ["explorer", "mate"] }));
        let l = launch("claude", &r, &roles, d.path());
        assert_eq!(l.applied, ["delegates"]);
        assert!(l.not_applied.is_empty(), "{:?}", l.not_applied);
        assert_eq!(l.args[0], "--plugin-dir");
        let plugin = Path::new(&l.args[1]);
        assert!(plugin.starts_with(d.path().join("layers")));
        let manifest = std::fs::read_to_string(plugin.join(".claude-plugin/plugin.json")).unwrap();
        assert!(manifest.contains(ROLE_LAYER_PLUGIN));
        assert!(plugin.join("agents/explorer.md").is_file());
        // The user's own role is the scope's to offer.
        assert!(!plugin.join("agents/mate.md").exists());
        let again = launch("claude", &r, &roles, d.path());
        assert_eq!(again.args, l.args, "the same layer twice");

        let ma = caps("claude");
        let kid = |n: &str| role_of_helper(&roles, None, "claude", ma.as_ref(), n);
        assert_eq!(kid("tmuxedo-role:explorer").as_deref(), Some("explorer"));
        assert_eq!(
            kid("explorer"),
            None,
            "not from the layer: a user's own file of that name"
        );
    }

    #[test]
    fn delegates_that_cannot_be_helpers_are_reported() {
        let d = tempfile::tempdir().unwrap();
        let roles = set_of(
            json!([{ "id": "other", "name": "Other", "cli": "codex" }, { "id": "explorer" }]),
            json!(["u-other", "builtin:explorer"]),
        );
        for delegates in [json!(["nobody"]), json!(["other"])] {
            let l = launch(
                "claude",
                &role(json!({ "access": "full", "delegates": delegates })),
                &roles,
                d.path(),
            );
            assert_eq!(l.not_applied, ["delegates"]);
        }
        // No room for helpers: none are written, whatever it may delegate to.
        let r = role(json!({ "access": "full", "delegates": ["explorer"], "limits": { "max_subagents": 0 } }));
        let l = launch("claude", &r, &roles, d.path());
        assert!(!l.args.contains(&"--plugin-dir".to_string()));
        assert_eq!(l.not_applied, ["limits", "delegates"]);
    }

    #[test]
    fn limits_are_codexs_settings_and_count_the_main_agent() {
        let d = tempfile::tempdir().unwrap();
        let roles = set_of(json!([]), json!([]));
        let r = role(json!({ "access": "full", "limits": { "max_subagents": 3, "max_depth": 2 } }));
        let l = launch("codex", &r, &roles, d.path());
        assert_eq!(
            l.args,
            [
                "-c",
                "agents.max_concurrent_threads_per_session=4",
                "-c",
                "agents.max_depth=2"
            ]
        );
        assert_eq!(l.applied, ["limits"]);
        for plugin in ["claude", "cursor"] {
            let l = launch(plugin, &r, &roles, d.path());
            assert!(l.args.is_empty(), "{plugin}");
            assert_eq!(l.not_applied, ["limits"], "{plugin}");
        }
    }

    #[test]
    fn only_a_pane_of_the_role_gets_an_item_that_is_off() {
        let d = tempfile::tempdir().unwrap();
        let roles = set_of(
            json!([{ "id": "helper", "name": "Helper", "access": "full", "mcp": ["github"] }]),
            json!(["u-helper"]),
        );
        let r = role(
            json!({ "access": "full", "delegates": ["helper"], "mcp": ["docs"], "skills": ["checklist", "on-skill"] }),
        );
        // Claude: the helper's server and the off skill come in the layer; what is on stays the scope's.
        let l = launch("claude", &r, &roles, d.path());
        assert_eq!(l.not_applied, Vec::<&str>::new());
        let at = l.args.iter().position(|a| a == "--mcp-config").unwrap();
        let mcp = std::fs::read_to_string(&l.args[at + 1]).unwrap();
        assert!(mcp.contains("github") && !mcp.contains("docs-mcp"), "{mcp}");
        let at = l.args.iter().position(|a| a == "--plugin-dir").unwrap();
        let plugin = Path::new(&l.args[at + 1]);
        assert!(plugin.join("skills/checklist/SKILL.md").is_file());
        assert!(!plugin.join("skills/on-skill").exists());
        // Codex: the server, but a skill would replace the scope's instructions.
        let l = launch("codex", &r, &roles, d.path());
        assert!(l.args.iter().any(|a| a.starts_with("mcp_servers.github.command=")));
        assert!(!l.args.iter().any(|a| a.starts_with("developer_instructions")));
        assert_eq!(l.not_applied, ["skills"]);
        // Cursor has no item layer: said, not pretended.
        let l = launch("cursor", &r, &roles, d.path());
        assert!(l.args.is_empty());
        assert!(l.not_applied.contains(&"mcp") && l.not_applied.contains(&"skills"));
        // A name the set does not offer here.
        let r = role(json!({ "access": "full", "mcp": ["nope"] }));
        assert_eq!(launch("claude", &r, &roles, d.path()).not_applied, ["mcp"]);
    }

    #[test]
    fn a_role_never_widens_permissions() {
        let dir = Path::new("/s");
        for access in ["full", "edit+shell", "edit"] {
            let r = role(json!({ "access": access, "model": { "claude": "-p", "codex": "--yolo" } }));
            for plugin in ["claude", "codex", "cursor"] {
                let l = pane_launch(plugin, &r, dir);
                assert!(
                    crate::plugin_gen::dangerous_arg(plugin, &l.args).is_none(),
                    "{plugin} {access}"
                );
                assert!(!l
                    .args
                    .iter()
                    .any(|a| a.contains("bypass") || a.contains("danger") || a == "--yolo"));
                assert!(
                    !l.args.contains(&"--model".to_string()),
                    "a flag-shaped model is not used"
                );
            }
        }
        assert!(pane_launch("claude", &role(json!({ "access": "full" })), dir)
            .args
            .is_empty());
    }
}
