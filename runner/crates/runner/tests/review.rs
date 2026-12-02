//! Review and ship's `git.status` / `git.diff` through the gateway, in
//! process (docs/design/away-and-review.md §4.2, §5): a real holder, the
//! runner daemon and a fake gateway, on a temporary repository. The folder
//! comes from the runner's record of the session; a request never names one.

// Unix: this suite drives the runner through Unix sockets, `sh` scripts and
// file modes; the Windows runner is checked by the unit tests that build there.
#![cfg(unix)]

mod common;

use common::{options, start_holder, FakeGateway, H};
use serde_json::json;
use std::path::Path;
use std::process::Command;
use std::time::Duration;
use tmuxedo_runner::daemon;

const S: Duration = Duration::from_secs(10);

fn sh(dir: &Path, args: &[&str]) {
    let mut c = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") {
            c.env_remove(&k);
        }
    }
    let ok = c
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ])
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap()
        .success();
    assert!(ok, "{args:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_reads_a_sessions_repository_through_the_gateway() {
    let dir = common::tempdir();
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("a.txt"), "one\n").unwrap();
    sh(&proj, &["init", "-q", "-b", "agent/work"]);
    sh(&proj, &["add", "-A"]);
    sh(&proj, &["commit", "-q", "-m", "init"]);
    std::fs::write(proj.join("a.txt"), "one\ntwo\n").unwrap();

    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder.clone());
    let sock = o.runner_socket.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    let hello = c.hello(S).await;
    assert!(hello.to_string().contains("\"review\""), "{hello}");
    c.text_t(S, "topology").await;
    c.send(json!({"t":"welcome","machineId":"m1","userId":"u1"})).await;
    c.send(json!({"t":"req","id":"w","method":"workspace.create","params":{"cwd": proj.display().to_string(), "label": "proj"}}))
        .await;
    let w = c.res("w").await;
    let pane = w["result"]["root_pane"]["pane_id"].as_str().unwrap().to_string();
    // The folder is the shell's own once it runs (before its exec, the pane's process is the holder's fork).
    let h = H::attach_to(&sock).await;
    h.ok("pane.send_text", json!({"pane_id": pane, "text": "echo rv-$((2*3))\n"}))
        .await;
    h.wait_text(&pane, "rv-6").await;

    c.send(json!({"t":"req","id":"s","method":"git.status","params":{"pane": pane}}))
        .await;
    let s = c.res("s").await;
    assert_eq!(s["result"]["branch"], "agent/work", "{s}");
    assert_eq!(s["result"]["files"][0]["path"], "a.txt");
    assert_eq!(s["result"]["files"][0]["add"], 1);
    assert!(
        !s.to_string().contains(&*dir.path().to_string_lossy()),
        "no machine path: {s}"
    );

    c.send(json!({"t":"req","id":"d","method":"git.diff","params":{"pane": pane, "path": "a.txt"}}))
        .await;
    let d = c.res("d").await;
    assert!(d["result"]["patch"].as_str().unwrap().contains("+two"), "{d}");

    // A path that escapes, and a session that does not exist.
    c.send(json!({"t":"req","id":"e","method":"git.diff","params":{"pane": pane, "path": "../x"}}))
        .await;
    assert_eq!(c.res("e").await["error"]["code"], "invalid_path");
    c.send(json!({"t":"req","id":"f","method":"git.status","params":{"pane": "w9:p9"}}))
        .await;
    assert_eq!(c.res("f").await["error"]["code"], "not_found");
    c.send(json!({"t":"req","id":"g","method":"git.discard","params":{"pane": pane}}))
        .await;
    // Discard puts the change back, after a checkpoint of it.
    let g = c.res("g").await;
    assert_eq!(g["result"]["type"], "git_discarded", "{g}");
    assert_eq!(g["result"]["files"], 1, "{g}");
    assert_eq!(std::fs::read_to_string(proj.join("a.txt")).unwrap(), "one\n");
    c.send(json!({"t":"req","id":"h","method":"git.status","params":{"pane": pane, "chat": "c1"}}))
        .await;
    assert_eq!(c.res("h").await["error"]["code"], "invalid_params");
    task.abort();
}

/// Owner bug 2026-11-27 (plan git-overlay-repo): the Changes overlay on a
/// pane said "no git repo" for a pane whose shell was in a repository with
/// changes, and listed nothing. The way a person gets there: the pane opens
/// in some other folder and they `cd` into a subfolder of the repository.
/// The overlay must find that repository and list its staged, unstaged and
/// untracked files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlay_on_a_pane_cd_into_a_repo_with_changes_lists_them() {
    let dir = common::tempdir();
    let home = dir.path().join("elsewhere");
    let proj = dir.path().join("proj");
    let sub = proj.join("src");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(proj.join("a.txt"), "one\n").unwrap();
    std::fs::write(sub.join("b.txt"), "bee\n").unwrap();
    sh(&proj, &["init", "-q", "-b", "agent/work"]);
    sh(&proj, &["add", "-A"]);
    sh(&proj, &["commit", "-q", "-m", "init"]);
    // Unstaged, staged and untracked.
    std::fs::write(proj.join("a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(sub.join("b.txt"), "bee\nbuzz\n").unwrap();
    sh(&proj, &["add", "src/b.txt"]);
    std::fs::write(sub.join("new.txt"), "fresh\n").unwrap();

    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder.clone());
    let sock = o.runner_socket.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    let hello = c.hello(S).await;
    assert!(hello.to_string().contains("\"review\""), "{hello}");
    c.text_t(S, "topology").await;
    c.send(json!({"t":"welcome","machineId":"m1","userId":"u1"})).await;
    c.send(json!({"t":"req","id":"w","method":"workspace.create","params":{"cwd": home.display().to_string(), "label": "work"}}))
        .await;
    let w = c.res("w").await;
    let pane = w["result"]["root_pane"]["pane_id"].as_str().unwrap().to_string();

    // The person moves into the repository from the pane's shell.
    let h = H::attach_to(&sock).await;
    let cd = format!("cd '{}' && echo ov-$((3*4))\n", sub.display());
    h.ok("pane.send_text", json!({"pane_id": pane, "text": cd})).await;
    h.wait_text(&pane, "ov-12").await;

    c.send(json!({"t":"req","id":"s","method":"git.status","params":{"pane": pane}}))
        .await;
    let s = c.res("s").await;
    assert!(
        s["error"].is_null(),
        "the overlay must find the repository, not say there is none: {s}"
    );
    assert_eq!(s["result"]["branch"], "agent/work", "{s}");
    let mut paths: Vec<String> = s["result"]["files"]
        .as_array()
        .unwrap_or_else(|| panic!("files listed: {s}"))
        .iter()
        .filter_map(|f| f["path"].as_str().map(str::to_owned))
        .collect();
    paths.sort();
    assert_eq!(paths, ["a.txt", "src/b.txt", "src/new.txt"], "{s}");
    task.abort();
}

/// The same bug for a pane in an agent's linked worktree, whose `.git` is a
/// file pointing at the main repository rather than a folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlay_on_a_pane_in_a_linked_worktree_lists_its_changes() {
    let dir = common::tempdir();
    let home = dir.path().join("elsewhere");
    let proj = dir.path().join("proj");
    let sub = proj.join("src");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(proj.join("a.txt"), "one\n").unwrap();
    std::fs::write(sub.join("b.txt"), "bee\n").unwrap();
    sh(&proj, &["init", "-q", "-b", "agent/work"]);
    sh(&proj, &["add", "-A"]);
    sh(&proj, &["commit", "-q", "-m", "init"]);
    // An agent's linked worktree (a `.git` file, not a folder), changed there.
    let main = proj.clone();
    let proj = dir.path().join("wt");
    let sub = proj.join("src");
    sh(
        &main,
        &["worktree", "add", "-q", "-b", "agent/wt", &proj.display().to_string()],
    );
    std::fs::write(proj.join("a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(sub.join("b.txt"), "bee\nbuzz\n").unwrap();
    sh(&proj, &["add", "src/b.txt"]);
    std::fs::write(sub.join("new.txt"), "fresh\n").unwrap();

    let holder = start_holder(dir.path());
    let gw = FakeGateway::start().await;
    let o = options(dir.path(), &gw.url, holder.clone());
    let sock = o.runner_socket.clone();
    let task = tokio::spawn(daemon::run(o));
    let mut c = gw.accept(S).await.expect("runner dials out");
    let hello = c.hello(S).await;
    assert!(hello.to_string().contains("\"review\""), "{hello}");
    c.text_t(S, "topology").await;
    c.send(json!({"t":"welcome","machineId":"m1","userId":"u1"})).await;
    c.send(json!({"t":"req","id":"w","method":"workspace.create","params":{"cwd": home.display().to_string(), "label": "work"}}))
        .await;
    let w = c.res("w").await;
    let pane = w["result"]["root_pane"]["pane_id"].as_str().unwrap().to_string();

    // The person moves into the repository from the pane's shell.
    let h = H::attach_to(&sock).await;
    let cd = format!("cd '{}' && echo ov-$((3*4))\n", sub.display());
    h.ok("pane.send_text", json!({"pane_id": pane, "text": cd})).await;
    h.wait_text(&pane, "ov-12").await;

    c.send(json!({"t":"req","id":"s","method":"git.status","params":{"pane": pane}}))
        .await;
    let s = c.res("s").await;
    assert!(
        s["error"].is_null(),
        "the overlay must find the repository, not say there is none: {s}"
    );
    assert_eq!(s["result"]["branch"], "agent/wt", "{s}");
    let mut paths: Vec<String> = s["result"]["files"]
        .as_array()
        .unwrap_or_else(|| panic!("files listed: {s}"))
        .iter()
        .filter_map(|f| f["path"].as_str().map(str::to_owned))
        .collect();
    paths.sort();
    assert_eq!(paths, ["a.txt", "src/b.txt", "src/new.txt"], "{s}");
    task.abort();
}
