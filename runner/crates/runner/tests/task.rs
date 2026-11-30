//! Headless command tasks (docs/design/headless-tasks.md): the machine's
//! consent, the command and folder checks, the result, cancel and time-out.
//! Agent tasks are in `chat.rs` (they need the fake agent CLI).

// Unix: this suite drives the runner through Unix sockets, `sh` scripts and
// file modes; the Windows runner is checked by the unit tests that build there.
#![cfg(unix)]
mod common;
use common::H;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

async fn labelled() -> H {
    H::start_with(|o| o.automation_labels = vec!["ci".into(), "linux".into()]).await
}

fn cmd(h: &H, id: &str, script: &str) -> Value {
    let root = h.dir.path().to_string_lossy().into_owned();
    json!({ "task_id": id, "kind": "command", "labels": ["ci"], "cwd": root, "roots": [root],
        "argv": ["/bin/sh", "-c", script], "allowed_commands": ["/bin/sh"] })
}

async fn wait_end(h: &H, id: &str) -> Value {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let t = h.ok("task.get", json!({ "task_id": id })).await["task"].clone();
        if t["status"] != "running" {
            return t;
        }
        assert!(Instant::now() < until, "task never ended: {t}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_task_returns_its_exit_code_and_output() {
    let h = labelled().await;
    h.ok("task.start", cmd(&h, "ok1", "echo all-good")).await;
    h.ok("task.start", cmd(&h, "bad1", "echo went-wrong; exit 7")).await;
    let ok = wait_end(&h, "ok1").await;
    assert_eq!(ok["status"], "done");
    assert_eq!(ok["exit_code"], 0);
    assert!(ok["output"].as_str().unwrap().contains("all-good"), "{ok}");
    assert!(ok["ended_at"].is_string());
    let bad = wait_end(&h, "bad1").await;
    assert_eq!(bad["status"], "failed");
    assert_eq!(bad["reason_code"], "exit_status");
    assert_eq!(bad["exit_code"], 7);
    assert!(bad["output"].as_str().unwrap().contains("went-wrong"));
    let list = h.ok("task.list", json!({})).await;
    assert_eq!(list["tasks"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_is_a_pane_people_see_and_cancel_stops_it() {
    let h = labelled().await;
    let r = h.ok("task.start", cmd(&h, "long", "echo started; sleep 60")).await;
    let pane = r["task"]["pane_id"].as_str().unwrap().to_string();
    h.wait_text(&pane, "started").await;
    let panes = h.ok("pane.list", json!({})).await;
    assert!(panes.to_string().contains(&pane), "the task's pane is listed");
    let c = h.ok("task.cancel", json!({ "task_id": "long" })).await;
    assert_eq!(c["task"]["status"], "cancelled");
    assert!(c["task"]["output"].as_str().unwrap().contains("started"));
    // Cancelling again is harmless.
    assert_eq!(
        h.ok("task.cancel", json!({ "task_id": "long" })).await["task"]["status"],
        "cancelled"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_times_out() {
    let h = labelled().await;
    let mut p = cmd(&h, "slow", "sleep 60");
    p["timeout_ms"] = json!(1000);
    h.ok("task.start", p).await;
    let t = wait_end(&h, "slow").await;
    assert_eq!(t["status"], "timed_out");
    assert_eq!(t["reason_code"], "timeout");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_outside_the_policy_or_the_machines_consent_are_refused() {
    let h = labelled().await;
    let root = h.dir.path().join("root");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::create_dir_all(h.dir.path().join("rootless")).unwrap();
    let root_s = root.to_string_lossy().into_owned();
    let base = json!({ "task_id": "x", "kind": "command", "labels": ["ci"], "cwd": root_s, "roots": [root_s],
        "argv": ["/bin/sh", "-c", "true"], "allowed_commands": ["/bin/sh"] });
    let refused = |patch: Value| {
        let mut p = base.clone();
        for (k, v) in patch.as_object().unwrap() {
            p[k] = v.clone();
        }
        p
    };
    // A label this machine's owner did not give it.
    let e = h.fails("task.start", refused(json!({"labels": ["macos"]}))).await;
    assert_eq!(e["code"], "automation_not_allowed");
    // A program off the list, by relative path, or through a link to another program.
    let e = h.fails("task.start", refused(json!({"argv": ["/bin/ls"]}))).await;
    assert_eq!(e["code"], "command_not_allowed");
    let e = h
        .fails("task.start", refused(json!({"argv": ["sh", "-c", "true"]})))
        .await;
    assert_eq!(e["code"], "command_not_allowed");
    let link = root.join("sh");
    std::os::unix::fs::symlink("/bin/ls", &link).unwrap();
    let e = h
        .fails("task.start", refused(json!({"argv": [link.to_string_lossy()]})))
        .await;
    assert_eq!(e["code"], "command_not_allowed");
    // A work folder outside the roots, by `..` or by a link.
    let up = format!("{root_s}/sub/../../rootless");
    assert_eq!(
        h.fails("task.start", refused(json!({"cwd": up}))).await["code"],
        "cwd_not_allowed"
    );
    let esc = root.join("esc");
    std::os::unix::fs::symlink(h.dir.path().join("rootless"), &esc).unwrap();
    let e = h
        .fails("task.start", refused(json!({"cwd": esc.to_string_lossy()})))
        .await;
    assert_eq!(e["code"], "cwd_not_allowed");
    // Shapes.
    for bad in [
        json!({"kind": "shell"}),
        json!({"task_id": "../x"}),
        json!({"timeout_ms": 5}),
        json!({"argv": []}),
        json!({"secrets": ["not a name"]}),
    ] {
        assert_eq!(
            h.fails("task.start", refused(bad.clone())).await["code"],
            "invalid_params",
            "{bad}"
        );
    }
    assert_eq!(h.ok("task.list", json!({})).await["tasks"], json!([]), "nothing ran");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn observe_only_refuses_tasks_but_lets_them_be_read() {
    let h = H::start_with(|o| {
        o.automation_labels = vec!["ci".into()];
        o.guardrails.observe_only = true;
    })
    .await;
    let root = h.dir.path().to_string_lossy().into_owned();
    let p = json!({ "task_id": "o1", "kind": "command", "labels": ["ci"], "cwd": root, "roots": [root],
        "argv": ["/bin/sh", "-c", "true"], "allowed_commands": ["/bin/sh"] });
    assert_eq!(h.fails("task.start", p).await["code"], "observe_only");
    h.ok("task.list", json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_whose_secrets_do_not_arrive_never_runs() {
    let h = labelled().await;
    let mark = h.dir.path().join("ran");
    let mut p = cmd(&h, "sec1", &format!("touch {}", mark.display()));
    // This machine's policy names no secret: the fetch is refused here.
    p["secrets"] = json!(["GH_TOKEN"]);
    h.ok("task.start", p).await;
    let t = wait_end(&h, "sec1").await;
    assert_eq!(t["status"], "failed");
    assert_eq!(t["reason_code"], "spawn_failed");
    assert!(t["reason"].as_str().unwrap().contains("GH_TOKEN"), "{t}");
    assert!(!mark.exists(), "the command ran without its secrets");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_collects_its_artifacts_with_their_hashes() {
    let h = labelled().await;
    let work = h.dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut p = cmd(
        &h,
        "art1",
        "printf hello > out.txt; head -c 2000 /dev/zero > big.bin; printf abc > b.txt; \
         ln -s out.txt link.txt; echo 0123456789",
    );
    p["cwd"] = json!(work.to_string_lossy());
    p["artifacts"] = json!(["out.txt", "missing.txt", "big.bin", "link.txt", "b.txt"]);
    p["max_artifact_bytes"] = json!(100);
    p["max_output_bytes"] = json!(4);
    h.ok("task.start", p).await;
    let t = wait_end(&h, "art1").await;
    assert_eq!(t["status"], "done", "{t}");
    assert_eq!(t["artifacts_pending"], false);
    assert_eq!(t["output_truncated"], true);
    assert!(t["output"].as_str().unwrap().len() <= 4, "{t}");
    let a = t["artifacts"].as_array().unwrap();
    assert_eq!(a.len(), 5, "{t}");
    assert_eq!(a[0]["path"], "out.txt");
    assert_eq!(a[0]["size"], 5);
    // SHA-256 of "hello".
    assert_eq!(
        a[0]["sha256"],
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    let copy = h
        .dir
        .path()
        .join("files")
        .join(a[0]["project"].as_str().unwrap())
        .join("outbox")
        .join(a[0]["name"].as_str().unwrap());
    assert_eq!(std::fs::read(&copy).unwrap(), b"hello");
    assert_eq!(a[1], json!({ "path": "missing.txt", "refused": "not_found" }));
    assert_eq!(a[2], json!({ "path": "big.bin", "refused": "too_large" }));
    assert_eq!(a[3], json!({ "path": "link.txt", "refused": "file_refused" }));
    assert_eq!(a[4]["size"], 3);

    // A cancelled task collects nothing; bad requests are refused.
    let mut p = cmd(&h, "art2", "sleep 30");
    p["artifacts"] = json!(["out.txt"]);
    p["max_artifact_bytes"] = json!(100);
    h.ok("task.start", p).await;
    let t = h.ok("task.cancel", json!({ "task_id": "art2" })).await["task"].clone();
    assert_eq!(t["status"], "cancelled");
    assert_eq!(t["artifacts"], json!([]));
    for bad in [
        json!({ "artifacts": ["../x"], "max_artifact_bytes": 1 }),
        json!({ "artifacts": ["x"] }),
        json!({ "max_output_bytes": 0 }),
    ] {
        let mut p = cmd(&h, "art3", "true");
        for (k, v) in bad.as_object().unwrap() {
            p[k] = v.clone();
        }
        let e = h.fails("task.start", p).await;
        assert_eq!(e["code"], "invalid_params", "{bad}: {e}");
    }
}

/// A runner restart (SIGKILL, a separate holder) mid-task: the task table
/// comes back from `<state>/tasks.json`, a finished task keeps its result and
/// a running one carries on in the same pane to its own end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_task_survives_a_runner_restart() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command, Stdio};
    const BIN: &str = env!("CARGO_BIN_EXE_tmuxedo-runner");
    struct Killer(Child);
    impl Drop for Killer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = common::tempdir();
    let d = dir.path();
    let work = d.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let cfg = d.join("runner.toml");
    std::fs::write(
        &cfg,
        format!(
            "server = 'http://127.0.0.1:9'\ntoken = '{}'\nauto_update = false\nautomation_labels = ['ci']\n",
            common::TOKEN
        ),
    )
    .unwrap();
    let (hsock, rsock) = (d.join("h.sock"), d.join("runner.sock"));
    let _holder = Killer(
        Command::new(BIN)
            .args(["holder", "--socket"])
            .arg(&hsock)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let until = Instant::now() + Duration::from_secs(15);
    while std::os::unix::net::UnixStream::connect(&hsock).is_err() {
        assert!(Instant::now() < until, "holder did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    let runner = |n: u32| {
        Killer(
            Command::new(BIN)
                .args([
                    "run",
                    "--no-start-holder",
                    "--server",
                    "http://127.0.0.1:9",
                    "--shell",
                    "sh",
                    "-i",
                ])
                .env("AIMUX_RUNNER_TOKEN", common::TOKEN)
                .env("AIMUX_STATE_DIR", d.join("state"))
                .env("AIMUX_HOLDER_SOCKET", &hsock)
                .env("AIMUX_RUNNER_SOCKET", &rsock)
                .env("AIMUX_CONFIG", &cfg)
                .env("HOME", d)
                .stdout(Stdio::null())
                .stderr(std::fs::File::create(d.join(format!("runner{n}.log"))).unwrap())
                .spawn()
                .unwrap(),
        )
    };
    let root = work.to_string_lossy().into_owned();
    let task = |id: &str, script: &str| {
        json!({ "task_id": id, "kind": "command", "labels": ["ci"], "cwd": root, "roots": [root],
            "argv": ["/bin/sh", "-c", script], "allowed_commands": ["/bin/sh"] })
    };

    let r1 = runner(1);
    let h = H::attach_to(&rsock).await;
    h.ok("task.start", task("before", "echo finished-before")).await;
    assert_eq!(wait_end(&h, "before").await["status"], "done");
    let started = h
        .ok("task.start", task("across", "sleep 8; echo still-here; exit 3"))
        .await;
    let pane = started["task"]["pane_id"].clone();
    // Ends while the runner is away: its exit code is kept by the holder.
    h.ok("task.start", task("away", "sleep 1; exit 5")).await;
    let file = d.join("state").join("tasks.json");
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);

    // SIGKILL: nothing is saved on the way out.
    let mut r1 = r1;
    // SAFETY: plain kill(2) on our own child.
    unsafe { libc::kill(r1.0.id() as i32, libc::SIGKILL) };
    let _ = r1.0.wait();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let _r2 = runner(2);
    let h = H::attach_to(&rsock).await;

    let before = h.ok("task.get", json!({ "task_id": "before" })).await["task"].clone();
    assert_eq!(before["status"], "done");
    assert!(
        before["output"].as_str().unwrap_or("").contains("finished-before"),
        "{before}"
    );
    let across = h.ok("task.get", json!({ "task_id": "across" })).await["task"].clone();
    assert_eq!(across["status"], "running", "{across}");
    assert_eq!(across["pane_id"], pane);
    let end = wait_end(&h, "across").await;
    assert_eq!(end["status"], "failed", "{end}");
    assert_eq!(end["reason_code"], "exit_status");
    assert_eq!(end["exit_code"], 3);
    assert!(end["output"].as_str().unwrap_or("").contains("still-here"), "{end}");
    let away = wait_end(&h, "away").await;
    assert_eq!(
        (&away["status"], &away["exit_code"]),
        (&json!("failed"), &json!(5)),
        "{away}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worktree_task_works_on_a_new_branch_and_can_be_taken_over() {
    let h = labelled().await;
    let root = h.dir.path().to_string_lossy().into_owned();
    let repo = h.dir.path().join("app");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |dir: &std::path::Path, args: &[&str]| {
        let out = std::process::Command::new("git")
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
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    // It commits on its branch, then takes a while (one quiet process: a busy loop slows the runner).
    let script = "git -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false \
        commit -q --allow-empty -m task && git rev-parse --abbrev-ref HEAD && \
        exec sleep 20";
    let mut p = json!({ "task_id": "wt1", "kind": "command", "labels": ["ci"], "roots": [root],
        "worktree": { "repo": repo.to_string_lossy() },
        "argv": ["/bin/sh", "-c", script], "allowed_commands": ["/bin/sh"] });
    // cwd and worktree are one or the other.
    let mut both = p.clone();
    both["cwd"] = json!(root);
    assert_eq!(h.fails("task.start", both).await["code"], "invalid_params");
    let started = h.ok("task.start", p.clone()).await["task"].clone();
    let wt = started["worktree"].clone();
    assert_eq!(wt["branch"], "task/wt1");
    assert_eq!(wt["base"], "HEAD");
    assert_eq!(wt["base_commit"], base.as_str());
    assert!(wt["head"].is_null());
    assert_eq!(started["cwd"], wt["path"]);
    let path = std::path::PathBuf::from(wt["path"].as_str().unwrap());
    assert!(path.starts_with(h.dir.path().join("worktrees")), "{path:?}");
    // A person takes it over and hands it back; the result keeps both.
    let t = h.ok("task.takeover", json!({ "task_id": "wt1", "by": "Sam" })).await["task"].clone();
    assert_eq!(t["takeovers"][0]["by"], "Sam");
    assert!(t["takeovers"][0]["until"].is_null());
    let t = h.ok("task.handback", json!({ "task_id": "wt1" })).await["task"].clone();
    assert!(t["takeovers"][0]["until"].is_string());
    // The branch is new each time: the same one again is refused.
    p["task_id"] = json!("wt2");
    p["worktree"]["branch"] = json!("task/wt1");
    assert_eq!(h.fails("task.start", p.clone()).await["code"], "branch_exists");
    p["worktree"] = json!({ "repo": "/" });
    assert_eq!(h.fails("task.start", p).await["code"], "repo_not_allowed");
    let end = wait_end(&h, "wt1").await;
    assert_eq!(end["status"], "done", "{end}");
    assert!(end["output"].as_str().unwrap().contains("task/wt1"), "{end}");
    let head = end["worktree"]["head"].as_str().unwrap().to_string();
    assert_ne!(head, base);
    assert_eq!(git(&repo, &["rev-parse", "task/wt1"]), head);
    assert!(path.is_dir(), "the worktree is kept");
    assert_eq!(end["takeovers"].as_array().unwrap().len(), 1);
    assert_eq!(
        h.fails("task.takeover", json!({ "task_id": "wt1" })).await["code"],
        "task_not_running"
    );
    assert_eq!(
        h.fails("task.handback", json!({ "task_id": "nope" })).await["code"],
        "task_not_found"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_isolated_task_runs_through_the_owners_wrapper_without_a_shell() {
    use std::os::unix::fs::PermissionsExt;
    // A stand-in for `sudo -n -u <user> --`: records its argv, then runs what follows `--`.
    let tools = tempfile::tempdir().unwrap();
    let wrap = tools.path().join("as-task-user");
    let log = tools.path().join("argv.log");
    std::fs::write(
        &wrap,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrap, std::fs::Permissions::from_mode(0o755)).unwrap();
    let w = wrap.to_string_lossy().into_owned();
    let cfg: std::collections::BTreeMap<String, tmuxedo_runner::isolation::ModeConfig> = toml::from_str(&format!(
        "[user]\nwrapper=['{w}','--in','{{cwd}}','--env={{secret}}','--']\n"
    ))
    .unwrap();
    let h = H::start_with(|o| {
        o.automation_labels = vec!["ci".into()];
        o.isolation = tmuxedo_runner::isolation::Isolation::from_config(&cfg);
    })
    .await;
    let mut p = cmd(&h, "iso1", "echo inside; echo \"$0\" >/dev/null");
    p["isolation"] = json!("user");
    let started = h.ok("task.start", p).await;
    assert_eq!(started["task"]["isolation"], "user");
    let t = wait_end(&h, "iso1").await;
    assert_eq!(t["status"], "done", "{t}");
    assert!(t["output"].as_str().unwrap().contains("inside"), "{t}");
    let root = std::fs::canonicalize(h.dir.path())
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let argv: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    // No secrets: the {secret} word is dropped; the task's words arrive as they were, one each.
    assert_eq!(argv[..3], ["--in".to_string(), root, "--".to_string()]);
    assert_eq!(
        argv[3],
        std::fs::canonicalize("/bin/sh").unwrap().to_string_lossy(),
        "the resolved program"
    );
    assert_eq!(argv[4], "-c");
    assert_eq!(argv[5], "echo inside; echo \"$0\" >/dev/null");
    // A mode the owner did not set up is refused.
    let mut p = cmd(&h, "iso2", "true");
    p["isolation"] = json!("container");
    assert_eq!(h.fails("task.start", p).await["code"], "isolation_unavailable");
    let mut p = cmd(&h, "iso3", "true");
    p["isolation"] = json!("root");
    assert_eq!(h.fails("task.start", p).await["code"], "invalid_params");
    // Asked for secrets, but none named in the template: refused before anything runs.
    let cfg2: std::collections::BTreeMap<String, tmuxedo_runner::isolation::ModeConfig> =
        toml::from_str(&format!("[user]\nwrapper=['{w}','--']\n")).unwrap();
    assert!(tmuxedo_runner::isolation::Isolation::from_config(&cfg2)
        .check("user", false, true)
        .is_err());
}
