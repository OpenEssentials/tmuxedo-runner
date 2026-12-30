//! `workflow.plan` through a real daemon and a fake CLI: what it answers, that
//! the answer is what the runner then creates, and that it changes nothing.

// Unix: this suite drives the runner through Unix sockets, `sh` scripts and
// file modes; the Windows runner is checked by the unit tests that build there.
#![cfg(unix)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use common::{subscribe, tempdir, H};
use serde_json::{json, Value};
use tmuxedo_protocol::plugin_set::PluginSet;
use tmuxedo_protocol::role_set::parse_role_set;
use tmuxedo_runner::plugin::AgentPlugin;
use tmuxedo_runner::plugin_gen;

const FAKE: &str = r#"#!/bin/sh
echo "$0 $*" >> "$(dirname "$0")/calls"
[ "$1" = "--version" ] && echo "2.1.289 (Claude Code)"
exit 0
"#;

/// A fake `claude` on a PATH with no real agent CLI on it.
fn fake_bin() -> &'static Path {
    static D: OnceLock<PathBuf> = OnceLock::new();
    D.get_or_init(|| {
        // It edits PATH too, once: first, so it can't undo this.
        common::hermetic_disk();
        let d = std::env::temp_dir().join(format!("tmuxedo-workflow-plan-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let bin = d.join("claude");
        std::fs::write(&bin, FAKE).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: set once, before this test binary starts a daemon.
        unsafe {
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", d.display()));
            std::env::remove_var("ANTHROPIC_API_KEY");
        }
        d
    })
}

/// Held while a daemon starts, which runs the fake: the test that counts the
/// fake's calls holds it so no other test's start-up is counted.
static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn start() -> H {
    fake_bin();
    let _quiet = STARTING.lock().await;
    H::start().await
}

fn git(repo: &Path, args: &[&str]) -> String {
    let o = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn repo(h: &H) -> PathBuf {
    let r = h.dir.path().join("repo");
    std::fs::create_dir_all(&r).unwrap();
    git(&r, &["init", "-q"]);
    std::fs::write(r.join("README"), "hi\n").unwrap();
    git(&r, &["add", "README"]);
    git(&r, &["commit", "-q", "-m", "init"]);
    r
}

fn role_set() -> Value {
    let role = |id: &str, cli: &str, delegates: Value| {
        json!({
            "ref": format!("r-{id}"), "version": 4, "hash": "a".repeat(64),
            "role": { "schema": 1, "id": id, "name": id, "purpose": "p", "instructions": "be careful", "cli": cli, "delegates": delegates },
        })
    };
    json!({
        "v": 1,
        "roles": [role("builder", "any", json!(["tester"])), role("tester", "any", json!([])), role("judge", "claude", json!([]))],
        "machine": ["r-builder", "r-tester", "r-judge"],
        "projects": {},
    })
}

fn write_roles(h: &H) {
    std::fs::create_dir_all(h.dir.path().join("state")).unwrap();
    std::fs::write(h.dir.path().join("state/roles.json"), role_set().to_string()).unwrap();
}

const TEAM: &str = r#"
schema = 1
name = "Fan-out then judge"
inputs = { task = { type = "text" }, n = { type = "int", default = 2 } }

[[step]]
id = "build"
fanout = "{inputs.n}"
worktree = "wf-{run}-{i}"
role = "builder"
alternate = ["claude", "cursor"]
prompt = "{inputs.task}"

[[step]]
id = "judge"
after = "build"
role = "judge"
prompt = "Pick one"

[[step]]
id = "ship"
kind = "gate"
after = "judge"
needs_you = "approve"
title = "Ship?"
"#;

fn codes(a: &Value) -> Vec<String> {
    a["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["code"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_lists_panes_worktrees_files_memory_and_checks() {
    let h = start().await;
    let r = repo(&h);
    write_roles(&h);
    let a = h
        .ok(
            "workflow.plan",
            json!({"text": TEAM, "cwd": r.to_string_lossy(), "inputs": {"task": "fix it", "n": 3}, "machine_name": "laptop"}),
        )
        .await;
    assert_eq!(a["type"], "workflow_plan");
    assert_eq!(a["name"], "Fan-out then judge");
    assert_eq!(a["run"], Value::Null);

    // Three branches and a judge; a gate is no pane.
    let panes = a["panes"].as_array().unwrap();
    assert_eq!(panes.len(), 4, "{a}");
    assert_eq!(panes[0]["plugin"], "claude");
    assert_eq!(panes[1]["plugin"], "cursor");
    assert_eq!(panes[2]["plugin"], "claude");
    assert_eq!(panes[0]["branch"], 1);
    assert_eq!(panes[0]["role"]["version"], 4);
    assert_eq!(panes[0]["helpers"], json!(["tester"]));
    assert_eq!(panes[3]["step"], "judge");
    assert_eq!(panes[3]["branch"], Value::Null);
    assert_eq!(panes[3]["cwd"], r.to_string_lossy().as_ref());

    let wt = a["worktrees"].as_array().unwrap();
    assert_eq!(wt.len(), 3);
    assert_eq!(wt[0]["branch"], "wf-{run}-1");
    assert_eq!(
        wt[2]["path"],
        h.dir
            .path()
            .join("worktrees/repo/wf-{run}-3")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(wt[0]["base_branch"], "main");
    assert_eq!(panes[1]["cwd"], wt[1]["path"]);

    let kinds = |k: &str| a["files"].as_array().unwrap().iter().filter(|f| f["kind"] == k).count();
    assert_eq!(kinds("role_instructions"), 1, "one text, one file: {a}");
    assert_eq!(kinds("outbox"), 3);
    assert_eq!(kinds("run_record"), 1);
    assert!(
        kinds("generated") >= 3,
        "the helper of the claude scope and its two files: {a}"
    );
    assert!(a["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["path"].as_str().unwrap().ends_with("plugin/agents/tester.md")));

    // The memory and the versions the run would keep.
    assert_eq!(a["memory"]["peak_agents"], 3);
    assert_eq!(a["memory"]["peak_bytes"], 3 * 450 * 1024 * 1024);
    assert!(a["memory"]["free_bytes"].is_u64(), "{a}");
    assert_eq!(a["cost"], Value::Null);
    let ids: Vec<&str> = a["roles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["builder", "judge", "tester"]);

    // Claude is there with no login (macOS keeps it in the Keychain, which the
    // runner does not read: signed in there); Cursor isn't there, in the
    // machine's name.
    let login_read = !cfg!(target_os = "macos");
    let checks = a["checks"].as_array().unwrap();
    let claude = checks.iter().find(|c| c["plugin"] == "claude").unwrap();
    assert_eq!(claude["installed"], true, "{claude}");
    assert_eq!(claude["version"], "2.1.289");
    assert_eq!(claude["signed_in"], !login_read, "{claude}");
    let cursor = checks.iter().find(|c| c["plugin"] == "cursor").unwrap();
    assert_eq!(cursor["installed"], false);
    let c = codes(&a);
    assert!(c.contains(&"cli_not_installed".to_string()), "{c:?}");
    assert_eq!(c.contains(&"cli_signed_out".to_string()), login_read, "{c:?}");
    let not_there = a["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "cli_not_installed")
        .unwrap();
    assert!(
        not_there["message"].as_str().unwrap().contains("on laptop"),
        "{not_there}"
    );
    assert_eq!(a["can_run"], false);
    // The inputs are not repeated back.
    assert!(!a.to_string().contains("fix it"));
}

async fn topology(h: &H, r: &Path) -> Value {
    json!([
        h.ok("workspace.list", json!({})).await,
        h.ok("pane.list", json!({})).await,
        h.ok("worktree.list", json!({"cwd": r.to_string_lossy()})).await,
    ])
}

/// Everything under `dir`: path → mode, bytes, and when it was last written.
fn tree(dir: &Path, out: &mut BTreeMap<PathBuf, (u32, Vec<u8>, std::time::SystemTime)>) {
    use std::os::unix::fs::MetadataExt;
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let m = std::fs::symlink_metadata(e.path()).unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        // The daemon's own sockets and running state move by themselves.
        if m.file_type().is_socket() || name.ends_with(".log") {
            continue;
        }
        let body = if m.is_file() {
            std::fs::read(e.path()).unwrap()
        } else {
            vec![]
        };
        out.insert(e.path(), (m.mode(), body, m.modified().unwrap()));
        if m.is_dir() {
            tree(&e.path(), out);
        }
    }
}
use std::os::unix::fs::FileTypeExt;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dry_run_changes_nothing_on_the_machine() {
    let h = start().await;
    let r = repo(&h);
    write_roles(&h);
    h.ok("workspace.create", json!({"cwd": r.to_string_lossy()})).await;
    let mut lines = subscribe(
        &h.sock,
        json!([{"type": "workspace.created"}, {"type": "worktree.created"}, {"type": "pane.created"}]),
    )
    .await;

    let _quiet = STARTING.lock().await;
    let calls = fake_bin().join("calls");
    let before_calls = std::fs::read_to_string(&calls).unwrap_or_default();
    let topo = topology(&h, &r).await;
    let refs = git(&r, &["for-each-ref"]);
    let wts = git(&r, &["worktree", "list", "--porcelain"]);
    let status = git(&r, &["status", "--porcelain"]);
    let mut before = BTreeMap::new();
    tree(h.dir.path(), &mut before);

    // Once for each shape of answer: all of them must be silent.
    for p in [
        json!({"text": TEAM, "cwd": r.to_string_lossy(), "inputs": {"task": "x", "n": 3}}),
        json!({"text": TEAM, "workspace_id": "w2"}),
        json!({"text": "this is not toml ["}),
        json!({"text": TEAM, "cwd": "/"}),
    ] {
        h.ok("workflow.plan", p).await;
    }

    let mut after = BTreeMap::new();
    tree(h.dir.path(), &mut after);
    let moved: Vec<&PathBuf> = before
        .iter()
        .filter(|(k, v)| after.get(*k) != Some(*v))
        .map(|(k, _)| k)
        .chain(after.keys().filter(|k| !before.contains_key(*k)))
        .collect();
    assert!(moved.is_empty(), "a dry run touched {moved:?}");
    assert_eq!(topology(&h, &r).await, topo);
    assert_eq!(git(&r, &["for-each-ref"]), refs);
    assert_eq!(git(&r, &["worktree", "list", "--porcelain"]), wts);
    assert_eq!(git(&r, &["status", "--porcelain"]), status);
    assert_eq!(
        std::fs::read_to_string(&calls).unwrap_or_default(),
        before_calls,
        "no CLI was run"
    );
    // Nothing was announced: the first event is the workspace made after it.
    h.ok("workspace.create", json!({"cwd": "/"})).await;
    let ev = common::next_json(&mut lines).await;
    assert_eq!(ev["event"], "workspace_created", "{ev}");
    assert_eq!(ev["data"]["workspace"]["workspace_id"], "w3", "{ev}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_plan_names_the_worktree_the_runner_then_creates() {
    let h = start().await;
    let r = repo(&h);
    let team = "schema = 1\nname = \"t\"\n[[step]]\nid = \"bb\"\nworktree = \"feat/One_{i}\"\nagent = { plugin = \"claude\" }\nprompt = \"x\"\n";
    let a = h
        .ok("workflow.plan", json!({"text": team, "cwd": r.to_string_lossy()}))
        .await;
    let want = &a["worktrees"][0];
    assert_eq!(want["branch"], "feat/One_1", "{a}");
    let made = h
        .ok(
            "worktree.create",
            json!({"cwd": r.to_string_lossy(), "branch": want["branch"]}),
        )
        .await;
    assert_eq!(made["worktree"]["path"], want["path"]);
    assert_eq!(made["worktree"]["branch"], want["branch"]);
    // Now it is taken, and the plan says so.
    let a = h
        .ok("workflow.plan", json!({"text": team, "cwd": r.to_string_lossy()}))
        .await;
    assert!(codes(&a).contains(&"branch_exists".to_string()), "{a}");
    assert_eq!(a["can_run"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_can_not_be_planned_is_a_problem_and_what_is_malformed_is_refused() {
    let h = start().await;
    let r = repo(&h);
    assert_eq!(h.fails("workflow.plan", json!({})).await["code"], "invalid_params");
    assert_eq!(
        h.fails("workflow.plan", json!({"text": TEAM, "inputs": 1})).await["code"],
        "invalid_params"
    );
    assert_eq!(
        h.fails("workflow.plan", json!({"text": TEAM, "cwd": "relative"})).await["code"],
        "invalid_request"
    );
    assert_eq!(
        h.fails("workflow.plan", json!({"text": TEAM, "workspace_id": "w99"}))
            .await["code"],
        "workspace_not_found"
    );
    // A file with an error of its own: no plan, and it says why.
    let a = h.ok("workflow.plan", json!({"text": "name = 1"})).await;
    assert_eq!(a["name"], Value::Null);
    assert_eq!(a["memory"], Value::Null);
    assert_eq!(a["can_run"], false);
    assert!(!codes(&a).is_empty());
    // Worktrees with no repository under them.
    let a = h.ok("workflow.plan", json!({"text": TEAM, "cwd": "/"})).await;
    assert!(codes(&a).contains(&"not_git_repo".to_string()), "{a}");
    assert!(a["worktrees"].as_array().unwrap().is_empty());
    // No worktrees: no repository needed.
    let plain = "schema = 1\nname = \"t\"\n[[step]]\nid = \"bb\"\nagent = { plugin = \"claude\" }\nprompt = \"x\"\n";
    let a = h.ok("workflow.plan", json!({"text": plain, "cwd": "/"})).await;
    assert!(!codes(&a).contains(&"not_git_repo".to_string()), "{a}");
    assert_eq!(a["panes"][0]["cwd"], "/");
    // A loop has no estimate, and a pin this machine doesn't have is an error.
    let looped = "schema = 1\nname = \"t\"\n[[step]]\nid = \"aa\"\nafter = \"bb\"\nagent = { plugin = \"claude\" }\nprompt = \"x\"\n[[step]]\nid = \"bb\"\nafter = \"aa\"\nagent = { plugin = \"claude\" }\nprompt = \"x\"\n";
    let a = h.ok("workflow.plan", json!({"text": looped})).await;
    assert_eq!(a["memory"], Value::Null);
    write_roles(&h);
    let pinned = "schema = 1\nname = \"t\"\n[[step]]\nid = \"bb\"\nrole = \"judge@3\"\nprompt = \"x\"\n";
    let a = h
        .ok("workflow.plan", json!({"text": pinned, "cwd": r.to_string_lossy()}))
        .await;
    assert!(codes(&a).contains(&"role_version_missing".to_string()), "{a}");
}

/// The preview's directory and files are what the builder then writes.
#[test]
fn the_preview_of_a_scope_is_what_the_builder_writes() {
    fake_bin();
    let d = tempdir();
    let set = PluginSet {
        v: 1,
        items: vec![],
        machine: Default::default(),
        projects: Default::default(),
    };
    let roles = parse_role_set(&role_set()).unwrap();
    let exe = Path::new("/nonexistent/tmuxedo-runner");
    let ctx = plugin_gen::Ctx {
        exe,
        skill_text: None,
        host: None,
    };
    let ma = tmuxedo_runner::plugin::claude().manifest().multi_agent.clone();
    let preview = plugin_gen::preview_scope(d.path(), "claude", &set, Some(&roles), ma.as_ref(), None, &ctx).unwrap();
    assert!(!d.path().join("plugins").exists(), "the preview wrote nothing");
    assert!(plugin_gen::rebuild_with(d.path(), "claude", &set, Some(&roles), ma.as_ref(), "m", &ctx).unwrap());
    assert!(preview.dir.is_dir(), "{}", preview.dir.display());
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                walk(root, &e.path(), out);
            } else {
                out.push(e.path().strip_prefix(root).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    let mut real = Vec::new();
    walk(&preview.dir, &preview.dir, &mut real);
    real.sort();
    assert_eq!(preview.files, real);
    assert!(preview.files.contains(&"plugin/agents/tester.md".to_string()));
}
