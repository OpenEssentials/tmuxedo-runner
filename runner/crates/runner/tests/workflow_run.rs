//! The workflow engine through a real daemon, a real holder and the scripted CLI
//! e2e uses (a copy of e2e/runner-box/fake-claude): a whole run with hand-offs, what the
//! dry run said against what got made, gates and answers, `stop_on`, cancelling,
//! repo approval by hash, and restarts: the runner SIGKILLed mid-step, with a
//! gate open and with a prompt whose delivery it can't know, and the holder
//! lost too. Nothing that may have reached an agent runs twice.

// Unix: this suite drives the runner through Unix sockets, `sh` scripts and
// file modes; the Windows runner is checked by the unit tests that build there.
#![cfg(unix)]

mod common;

use common::{options, start_holder, FakeGateway, H, TOKEN};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tmuxedo_runner::daemon::{self, RunOptions};

const BIN: &str = env!("CARGO_BIN_EXE_tmuxedo-runner");
const S: Duration = Duration::from_secs(40);

/// A PATH with the fake on it and no real agent CLI, and a HOME of its own (the fake writes transcripts).
fn fake_env() -> &'static (PathBuf, PathBuf) {
    static D: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();
    D.get_or_init(|| {
        common::hermetic_disk();
        let d = std::env::temp_dir().join(format!("tmuxedo-workflow-run-{}", std::process::id()));
        let (bin, home) = (d.join("bin"), d.join("home"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        // Copies of e2e/runner-box's fakes: this crate builds without e2e/ (the runner image, the public mirror).
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workflow-fakes/fake-claude");
        let codex = script.with_file_name("fake-codex");
        // Copies: the repository keeps them without the execute bit (the e2e image sets it).
        for (from, name) in [(&script, "claude"), (&codex, "codex")] {
            std::fs::copy(from, bin.join(name)).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // What the fake Codex looks for before it says it's installed, signed in and hook-driven.
        std::fs::write(home.join(".e2e-agents"), "").unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex/auth.json"), "{}").unwrap();
        // SAFETY: set once, before this test binary starts a daemon.
        unsafe {
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin.display()));
            std::env::set_var("HOME", &home);
            std::env::set_var("FAKE_HOOKS", "1");
            std::env::remove_var("ANTHROPIC_API_KEY");
            std::env::remove_var("CLAUDE_CONFIG_DIR");
        }
        (bin, home)
    })
}

fn git(repo: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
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

fn make_repo(dir: &Path) -> PathBuf {
    let r = dir.join("repo");
    std::fs::create_dir_all(&r).unwrap();
    git(&r, &["init", "-q"]);
    std::fs::write(r.join("README"), "hi\n").unwrap();
    git(&r, &["add", "README"]);
    git(&r, &["commit", "-q", "-m", "init"]);
    r
}

fn write_roles(state: &Path, version: u64, text: &str) {
    let role = |id: &str, cli: &str| {
        json!({
            "ref": format!("r-{id}"), "version": version, "hash": "a".repeat(64),
            "role": { "schema": 1, "id": id, "name": id, "purpose": "p", "instructions": text, "cli": cli },
        })
    };
    let set = json!({
        "v": 1, "roles": [role("builder", "claude"), role("judge", "claude")],
        "machine": ["r-builder", "r-judge"], "projects": {},
    });
    std::fs::create_dir_all(state).unwrap();
    std::fs::write(state.join("roles.json"), set.to_string()).unwrap();
}

/// How often a phrase is in what the agents of one test (those working under
/// `dir`) were told and said, from their transcripts. Claude's folder for a
/// session is its cwd with every other character a dash.
fn transcripts(home: &Path, dir: &Path, needle: &str) -> usize {
    let dashed: String = dir
        .display()
        .to_string()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let mut all = String::new();
    for project in std::fs::read_dir(home.join(".claude/projects"))
        .into_iter()
        .flatten()
        .flatten()
    {
        if !project.file_name().to_string_lossy().starts_with(&dashed) {
            continue;
        }
        for f in std::fs::read_dir(project.path()).into_iter().flatten().flatten() {
            all.push_str(&std::fs::read_to_string(f.path()).unwrap_or_default());
        }
    }
    all.matches(needle).count()
}

async fn get(h: &H, id: &str) -> Value {
    h.ok("workflow.get", json!({"run_id": id})).await["run"].clone()
}

/// Wait until the run's record says what `pred` wants.
async fn until(h: &H, id: &str, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
    let end = Instant::now() + common::patience(S);
    loop {
        let r = get(h, id).await;
        if pred(&r) {
            return r;
        }
        assert!(Instant::now() < end, "{what}: {r:#}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn node<'a>(r: &'a Value, step: &str) -> &'a Value {
    r["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["stepId"] == step)
        .unwrap_or_else(|| panic!("no step {step}"))
}

fn phase(r: &Value, step: &str, i: usize) -> String {
    node(r, step)["branches"][i]["phase"].as_str().unwrap().to_string()
}

fn pane(r: &Value, step: &str, i: usize) -> String {
    node(r, step)["branches"][i]["paneId"].as_str().unwrap().to_string()
}

async fn working(h: &H, id: &str, step: &str, i: usize) -> Value {
    until(h, id, "the branch to be working", |r| phase(r, step, i) == "working").await
}

/// A gateway that relays needs-you items, as web's does.
async fn relay_needs(c: &mut common::Conn) {
    c.send(json!({"t": "welcome", "machineId": "m1", "userId": "u1", "lastEventSeq": 0, "features": ["ui", "needs", "runs"]}))
        .await;
}

/// A rig with a gateway, so items can be answered as people answer them.
struct Rig {
    h: H,
    c: common::Conn,
    _task: tokio::task::JoinHandle<Result<daemon::ExitReason, String>>,
    dir: tempfile::TempDir,
    repo: PathBuf,
    n: u32,
}

impl Rig {
    async fn start_with(f: impl FnOnce(&mut RunOptions)) -> Rig {
        fake_env();
        let dir = common::tempdir();
        let holder = start_holder(dir.path());
        let gw = Box::leak(Box::new(FakeGateway::start().await));
        let mut o = options(dir.path(), &gw.url, holder);
        f(&mut o);
        let sock = o.runner_socket.clone();
        let task = tokio::spawn(daemon::run(o));
        let mut c = gw.accept(S).await.expect("the runner connects");
        c.hello(S).await;
        relay_needs(&mut c).await;
        let h = H::attach_to(&sock).await;
        let repo = make_repo(dir.path());
        Rig {
            h,
            c,
            _task: task,
            dir,
            repo,
            n: 0,
        }
    }

    async fn start() -> Rig {
        Self::start_with(|_| {}).await
    }

    fn cwd(&self) -> String {
        self.repo.display().to_string()
    }

    async fn run(&self, team: &str, inputs: Value) -> Value {
        self.h
            .ok(
                "workflow.start",
                json!({"text": team, "inputs": inputs, "cwd": self.cwd()}),
            )
            .await
    }

    /// The item with this id, from the `needs` frames.
    async fn item(&mut self, pred: impl Fn(&Value) -> bool) -> Value {
        let f = self
            .c
            .text(S, |v| {
                v["t"] == "needs" && v["items"].as_array().is_some_and(|l| l.iter().any(&pred))
            })
            .await;
        f["items"].as_array().unwrap().iter().find(|i| pred(i)).unwrap().clone()
    }

    async fn answer(&mut self, params: Value) -> Value {
        self.n += 1;
        let id = format!("a{}", self.n);
        self.c
            .send(json!({"t": "req", "id": id, "method": "needs.respond", "params": params}))
            .await;
        self.c.res(&id).await
    }
}

const WHOLE: &str = r#"
schema = 1
name = "Fan-out then judge"
inputs = { task = { type = "text" }, n = { type = "int", default = 2 } }

[[step]]
id = "build"
fanout = "{inputs.n}"
worktree = "wf-{run}-{i}"
role = "builder"
prompt = "busy"
needs_you = "review"

[[step]]
id = "judge"
after = "build"
role = "judge"
prompt = "say TREES {build.*.worktree} DIFFS {build.*.diff_path} TASK {inputs.task}"

[[step]]
id = "ship"
kind = "gate"
after = "judge"
needs_you = "approve"
title = "Ship it?"

[[step]]
id = "last"
after = "ship"
agent = { plugin = "claude" }
prompt = "say SHIPPED run {run}"
"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_whole_run_makes_what_the_plan_said_and_hands_on_paths() {
    let mut r = Rig::start().await;
    let (_, home) = fake_env();
    let state = r.dir.path().join("state");
    write_roles(&state, 4, "first words");
    let h = &r.h;

    // The dry run, then the run.
    let inputs = json!({"task": "fix \u{1b}[201~it", "n": 2});
    let plan = h
        .ok(
            "workflow.plan",
            json!({"text": WHOLE, "inputs": inputs, "cwd": r.cwd()}),
        )
        .await;
    assert_eq!(plan["can_run"], true, "{plan:#}");
    let started = r.run(WHOLE, inputs.clone()).await;
    let id = started["run"]["id"].as_str().unwrap().to_string();
    assert_eq!(started["type"], "workflow_started");
    assert!(
        !started.to_string().contains("first words"),
        "no role text in the answer"
    );

    // The plan said `{run}`; the run's answer is the same with the number in.
    let fill = |v: &Value| Value::from(v.to_string()).as_str().unwrap().replace("{run}", &id);
    assert_eq!(fill(&plan["worktrees"]), started["worktrees"].to_string());
    assert_eq!(fill(&plan["panes"]), started["panes"].to_string());
    let plan_files: Vec<String> = plan["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap().replace("{run}", &id))
        .collect();
    let record = state.join("workflows/runs").join(format!("{id}.json"));
    assert!(plan_files.contains(&record.display().to_string()), "{plan_files:?}");
    assert!(record.is_file(), "the record the plan named");

    // What exists now is what it listed.
    let run = working(h, &id, "build", 1).await;
    working(h, &id, "build", 0).await;
    for (i, w) in started["worktrees"].as_array().unwrap().iter().enumerate() {
        let branch = w["branch"].as_str().unwrap();
        assert_eq!(branch, format!("wf-{id}-{}", i + 1));
        let path = Path::new(w["path"].as_str().unwrap());
        assert!(path.is_dir(), "{w}");
        assert_eq!(git(path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(), branch);
        let p = h.ok("pane.get", json!({"pane_id": pane(&run, "build", i)})).await;
        assert_eq!(p["pane"]["cwd"], w["path"]);
        // The pane carries the run, on the API and in the topology.
        assert_eq!(
            p["pane"]["workflow"],
            json!({"runId": id, "stepId": "build", "index": i + 1})
        );
    }
    let topo =
        r.c.text(S, |v| {
            v["t"] == "topology"
                && v["panes"]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|p| p["workflow"]["stepId"] == "build"))
        })
        .await;
    assert!(!topo.to_string().contains("first words"));

    // A role edited mid-run changes nothing in it, including a step not begun (D-26).
    write_roles(&state, 5, "second words");

    // Work happens; the diffs say so, and only when each branch finishes.
    let trees: Vec<PathBuf> = started["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| PathBuf::from(w["path"].as_str().unwrap()))
        .collect();
    std::fs::write(trees[0].join("one.txt"), "first branch\n").unwrap();
    std::fs::write(trees[1].join("two.txt"), "second branch\n").unwrap();
    assert_eq!(node(&run, "judge")["status"], "waiting");
    for i in 0..2 {
        h.ok(
            "pane.send_text",
            json!({"pane_id": pane(&run, "build", i), "text": "done\n"}),
        )
        .await;
    }
    let run = until(h, &id, "build to finish", |r| node(r, "build")["status"] == "done").await;
    for i in 0..2 {
        let diff = node(&run, "build")["branches"][i]["diffPath"].as_str().unwrap();
        assert!(plan_files.iter().any(|f| f == diff), "{diff} in {plan_files:?}");
        let text = std::fs::read_to_string(diff).unwrap();
        assert!(
            text.contains(if i == 0 { "first branch" } else { "second branch" }),
            "{text}"
        );
    }
    assert_eq!(
        transcripts(home, r.dir.path(), "keep working"),
        2,
        "each branch got its prompt once"
    );

    // needs_you = "review": an item, and the run goes on.
    let review = r
        .item(|i| i["id"].as_str().is_some_and(|s| s.ends_with("-build-review")))
        .await;
    assert_eq!(review["kind"], "review");
    let id2 = review["id"].clone();
    assert_eq!(
        r.answer(json!({"itemId": id2, "responseId": "dismiss"})).await["result"]["outcome"],
        "accepted"
    );

    // The judge gets paths, not contents, and its role as it was at start.
    let h = &r.h;
    let run = until(h, &id, "the judge to finish", |r| node(r, "judge")["status"] == "done").await;
    assert_eq!(
        transcripts(home, r.dir.path(), "TREES"),
        2,
        "said back by the fake: once told, once answered"
    );
    let told = |s: &str| transcripts(home, r.dir.path(), s);
    assert!(told(trees[0].to_str().unwrap()) >= 1 && told(trees[1].to_str().unwrap()) >= 1);
    assert!(told(&format!("wf-{id}-build-1.diff")) >= 1);
    assert_eq!(told("first branch"), 0, "paths only");
    assert_eq!(told("\u{1b}"), 0);
    assert!(told("fix [201~it") >= 1, "a value can't end the paste");
    let judge_pane = pane(&run, "judge", 0);
    let shown = h.ok("pane.get", json!({"pane_id": judge_pane})).await;
    assert_eq!(shown["pane"]["cwd"], r.cwd());
    let kept = std::fs::read_dir(state.join("roles"))
        .unwrap()
        .flatten()
        .find(|e| std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains("second words")));
    assert!(kept.is_none(), "nothing of the later version reached a pane");
    assert_eq!(run["status"], "waiting", "at the gate");
    assert_eq!(run["roles"][0]["version"], 4);
    assert_eq!(told("SHIPPED"), 0, "not past the gate");

    // The gate: a person's answer, over the gateway only.
    let gate = r.item(|i| i["title"] == "Ship it?").await;
    assert_eq!(gate["responses"][0]["requires"], "stepup");
    let e =
        r.h.fails("needs.respond", json!({"itemId": gate["id"], "responseId": "approve"}))
            .await;
    assert_eq!(e["code"], "not_supported", "an agent on the socket can't answer");
    assert_eq!(
        r.answer(json!({"itemId": gate["id"], "responseId": "approve", "by": "test"}))
            .await["result"]["outcome"],
        "accepted"
    );
    assert_eq!(
        r.answer(json!({"itemId": gate["id"], "responseId": "approve"})).await["result"]["outcome"],
        "stale",
        "once"
    );
    let h = &r.h;
    let run = until(h, &id, "the run to end", |r| r["status"] == "done").await;
    assert!(run["endedAt"].is_string());
    assert!(transcripts(home, r.dir.path(), &format!("SHIPPED run {id}")) >= 1);

    // The durable events hold ids and words, never a prompt or an input.
    let ev = r.c.text(S, |v| v["t"] == "event" && v["type"] == "run_ended").await;
    assert_eq!(ev["data"]["status"], "done");
    // The run frame ends as `workflow.get` does: same statuses and panes, and no words of the team's.
    let frame =
        r.c.text(S, |v| {
            v["t"] == "run" && v["id"] == id.as_str() && v["status"] == "done"
        })
        .await;
    let got = h.ok("workflow.get", json!({"run_id": id})).await;
    assert_eq!(frame["nodes"][0]["stepId"], got["run"]["nodes"][0]["stepId"]);
    for (f, g) in frame["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .zip(got["run"]["nodes"].as_array().unwrap())
    {
        assert_eq!(f["status"], g["status"]);
        assert_eq!(f["branches"][0]["paneId"], g["branches"][0]["paneId"]);
        assert_eq!(f["title"], g["title"]);
    }
    assert!(frame.get("text").is_none() && frame.get("inputs").is_none(), "{frame}");
    assert!(!frame.to_string().contains("first words"), "{frame}");
    let log = std::fs::read_to_string(state.join("events.jsonl")).unwrap_or_default();
    assert!(!log.contains("fix ") && !log.contains("first words"), "{log}");
    assert!(log.contains("run_started") && log.contains("run_step_changed"), "{log}");
    let l = h.ok("workflow.list", json!({})).await;
    assert_eq!(l["runs"][0]["id"], id.as_str());
    assert_eq!(l["runs"][0]["stepsDone"], 4);
}

/// `alternate`: another CLI through its own plugin and hooks, one whose agent asks
/// for a permission on the way. The ask is the agent's own item; the run waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branches_alternate_clis_and_a_blocked_agent_holds_its_step() {
    let mut r = Rig::start().await;
    let team = "schema = 1\nname = \"mix\"\n[[step]]\nid = \"build\"\nfanout = 2\nalternate = [\"claude\", \"codex\"]\nworktree = \"m{run}-{i}\"\nprompt = \"go on\"\n";
    let a = r.run(team, json!({})).await;
    let id = a["run"]["id"].as_str().unwrap().to_string();
    assert_eq!(a["panes"][0]["plugin"], "claude");
    assert_eq!(a["panes"][1]["plugin"], "codex");
    for (i, plugin) in [(0, "claude"), (1, "codex")] {
        let run = until(&r.h, &id, "the agent to ask", |r| {
            node(r, "build")["branches"][i]["status"] == "blocked"
        })
        .await;
        assert_eq!(node(&run, "build")["status"], "blocked");
        assert_eq!(run["status"], "running", "the agent's own item, not the run's");
        let p = r.h.ok("pane.get", json!({"pane_id": pane(&run, "build", i)})).await;
        assert_eq!(p["pane"]["agent"], plugin, "{p}");
    }
    let run = get(&r.h, &id).await;
    for i in 0..2 {
        let want = pane(&run, "build", i);
        let item = r
            .item(|x| x["paneId"] == want.as_str() && x["kind"] == "permission")
            .await;
        let reply = r
            .answer(json!({"itemId": item["id"], "paneId": want, "responseId": "approve"}))
            .await;
        assert_eq!(reply["result"]["outcome"], "accepted", "{reply}");
    }
    let run = until(&r.h, &id, "both to finish", |r| r["status"] == "done").await;
    assert_eq!(phase(&run, "build", 1), "done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_can_not_run_is_refused_before_anything_exists() {
    fake_env();
    let h = H::start_with(|o| o.workflow_free_bytes = Some(1024 * 1024 * 1024)).await;
    let r = make_repo(h.dir.path());
    let cwd = r.display().to_string();
    let start = |team: &str, inputs: Value| json!({"text": team, "inputs": inputs, "cwd": cwd});
    // Over memory: the estimate says it, and nothing is made.
    let big = WHOLE
        .replace("role = \"builder\"", "agent = { plugin = \"claude\" }")
        .replace("role = \"judge\"", "agent = { plugin = \"claude\" }");
    let e = h
        .fails("workflow.start", start(&big, json!({"task": "x", "n": 8})))
        .await;
    assert_eq!(e["code"], "memory_over", "{e}");
    assert!(e["message"].as_str().unwrap().contains("GiB"), "{e}");
    assert!(git(&r, &["branch", "--list", "wf-*"]).trim().is_empty());
    assert_eq!(h.ok("workflow.list", json!({})).await["runs"], json!([]));
    assert_eq!(
        h.fails("workflow.start", start(&big, json!({"n": 1}))).await["code"],
        "input_missing"
    );
    assert_eq!(
        h.fails("workflow.start", start(&big, json!({"task": "x", "n": "many"})))
            .await["code"],
        "invalid_params"
    );
    // A role it doesn't have.
    assert_eq!(
        h.fails("workflow.start", start(WHOLE, json!({"task": "x", "n": 1})))
            .await["code"],
        "role_not_found",
    );
    // A branch that already exists.
    let one = "schema = 1\nname = \"t\"\n[[step]]\nid = \"bb\"\nworktree = \"taken\"\nagent = { plugin = \"claude\" }\nprompt = \"x\"\n";
    git(&r, &["branch", "taken"]);
    assert_eq!(
        h.fails("workflow.start", start(one, json!({}))).await["code"],
        "branch_exists"
    );
    let unknown = one.replace("worktree = \"taken\"\n", "done_when = \"green\"\n");
    assert_eq!(
        h.fails("workflow.start", start(&unknown, json!({}))).await["code"],
        "done_when_unknown"
    );
    assert_eq!(
        h.fails("workflow.start", start("name = 1", json!({}))).await["code"],
        "workflow_invalid"
    );
    // Observe-only: nothing new runs, whoever asks.
    let h2 = H::start_with(|o| o.guardrails.observe_only = true).await;
    let e = h2.fails("workflow.start", json!({"text": one})).await;
    assert_eq!(e["code"], "observe_only");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_on_ends_the_run_and_interrupts_what_is_still_going() {
    let r = Rig::start().await;
    let h = &r.h;
    let team = |top: &str| {
        format!(
            "schema = 1\nname = \"t\"\n{top}\n[[step]]\nid = \"build\"\nfanout = 2\nworktree = \"s{{run}}-{{i}}\"\nagent = {{ plugin = \"claude\" }}\nprompt = \"busy\"\n[[step]]\nid = \"after\"\nafter = \"build\"\nagent = {{ plugin = \"claude\" }}\nprompt = \"say NEVER\"\n"
        )
    };
    // A limit, with stop_on = ["limit"]: the run stops; the other branch gets an interrupt.
    let a = r.run(&team("stop_on = [\"limit\"]"), json!({})).await;
    let id = a["run"]["id"].as_str().unwrap().to_string();
    let run = working(h, &id, "build", 0).await;
    working(h, &id, "build", 1).await;
    let (p0, p1) = (pane(&run, "build", 0), pane(&run, "build", 1));
    h.raw(
        "hook.event",
        json!({"paneId": p0, "plugin": "claude", "event": {"hook_event_name": "StopFailure", "error_type": "rate_limit"}}),
    )
    .await;
    let run = until(h, &id, "the stop", |r| r["status"] == "failed").await;
    assert_eq!(node(&run, "build")["branches"][0]["reason"], "limit");
    assert_eq!(phase(&run, "build", 1), "cancelled");
    assert_eq!(node(&run, "after")["status"], "skipped");
    assert_eq!(run["reason"], "step_failed:build");
    // Its worktree and pane stay: they hold the work.
    assert!(h.raw("pane.get", json!({"pane_id": p1})).await["result"]["pane"].is_object());
    let (_, home) = fake_env();
    assert_eq!(transcripts(home, r.dir.path(), "NEVER"), 0);

    // An agent that goes away mid-turn, no stop_on: the step fails, what follows is skipped.
    let b = r.run(&team(""), json!({})).await;
    let id = b["run"]["id"].as_str().unwrap().to_string();
    let run = working(h, &id, "build", 0).await;
    working(h, &id, "build", 1).await;
    h.ok(
        "pane.send_text",
        json!({"pane_id": pane(&run, "build", 0), "text": "bye\n"}),
    )
    .await;
    let run = until(h, &id, "the failure", |r| phase(r, "build", 0) == "failed").await;
    assert_eq!(node(&run, "build")["branches"][0]["reason"], "agent_exited");
    assert_eq!(
        phase(&run, "build", 1),
        "working",
        "without stop_on the other carries on"
    );
    h.ok(
        "pane.send_text",
        json!({"pane_id": pane(&run, "build", 1), "text": "done\n"}),
    )
    .await;
    let run = until(h, &id, "the end", |r| r["status"] == "failed").await;
    assert_eq!(node(&run, "after")["status"], "skipped");

    // A pane someone closes.
    let c = r.run(&team(""), json!({})).await;
    let id = c["run"]["id"].as_str().unwrap().to_string();
    let run = working(h, &id, "build", 0).await;
    h.ok("pane.close", json!({"pane_id": pane(&run, "build", 0)})).await;
    let run = until(h, &id, "the failure", |r| phase(r, "build", 0) == "failed").await;
    assert_eq!(node(&run, "build")["branches"][0]["reason"], "pane_gone");

    // Cancel: one interrupt, nothing further starts, and it's final.
    let run = working(h, &id, "build", 1).await;
    let done = h.ok("workflow.cancel", json!({"run_id": id})).await;
    assert_eq!(done["run"]["status"], "cancelled");
    assert_eq!(phase(&done["run"], "build", 1), "cancelled");
    assert_eq!(node(&done["run"], "after")["status"], "skipped");
    h.wait_alive(&pane(&run, "build", 1)).await;
    let again = h.ok("workflow.cancel", json!({"run_id": id})).await;
    assert_eq!(again["run"]["status"], "cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gates_take_a_reply_a_choice_and_a_no() {
    let mut r = Rig::start().await;
    let (_, home) = fake_env();
    let team = r#"
schema = 1
name = "g"
[[step]]
id = "build"
fanout = 2
worktree = "g{run}-{i}"
agent = { plugin = "claude" }
prompt = "say built"
[[step]]
id = "pick"
kind = "gate"
after = "build"
needs_you = "choose"
title = "Which?"
[[step]]
id = "why"
kind = "gate"
after = "pick"
needs_you = "reply"
title = "Why?"
[[step]]
id = "use"
after = "why"
agent = { plugin = "claude" }
prompt = "say CHOSE {pick.choice} AT {pick.worktree} BECAUSE {why.reply}"
[[step]]
id = "final"
kind = "gate"
after = "use"
title = "Merge?"
needs_you = "approve"
[[step]]
id = "never"
after = "final"
agent = { plugin = "claude" }
prompt = "say NOTREACHED"
"#;
    let a = r.run(team, json!({})).await;
    let id = a["run"]["id"].as_str().unwrap().to_string();
    let pick = r.item(|i| i["title"] == "Which?").await;
    let opts = pick["responses"][0]["options"].as_array().unwrap().clone();
    assert_eq!(opts.len(), 2, "{pick}");
    assert_eq!(opts[1]["id"], "s0-2");
    assert!(opts[1]["label"].as_str().unwrap().contains(&format!("g{id}-2")));
    let e = r
        .answer(json!({"itemId": pick["id"], "responseId": "choose", "optionId": "nope"}))
        .await;
    assert_eq!(e["error"]["code"], "invalid_params", "{e}");
    let ok = r
        .answer(json!({"itemId": pick["id"], "responseId": "choose", "optionId": "s0-2"}))
        .await;
    assert_eq!(ok["result"]["outcome"], "accepted");
    let why = r.item(|i| i["title"] == "Why?").await;
    let e = r.answer(json!({"itemId": why["id"], "responseId": "reply"})).await;
    assert_eq!(e["error"]["code"], "invalid_params");
    r.answer(json!({"itemId": why["id"], "responseId": "reply", "text": "it is {inputs.nope} simple"}))
        .await;
    let merge = r.item(|i| i["title"] == "Merge?").await;
    assert!(transcripts(home, r.dir.path(), "CHOSE build #2 AT ") >= 1);
    assert!(
        transcripts(
            home,
            r.dir.path(),
            &format!("g{id}-2 BECAUSE it is {{inputs.nope}} simple")
        ) >= 1,
        "a reply is text, not a template"
    );
    r.answer(json!({"itemId": merge["id"], "responseId": "deny"})).await;
    let run = until(&r.h, &id, "the refusal", |r| r["status"] == "failed").await;
    assert_eq!(node(&run, "final")["reason"], "denied");
    assert_eq!(node(&run, "never")["status"], "skipped");
    assert_eq!(transcripts(home, r.dir.path(), "NOTREACHED"), 0);
    // Nothing is left open for a run that ended.
    let open = r.h.ok("needs.list", json!({})).await;
    assert!(!open.to_string().contains("Merge?"), "{open}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repo_team_needs_approval_of_its_exact_hash() {
    let h = {
        fake_env();
        H::start().await
    };
    let r = make_repo(h.dir.path());
    let cwd = r.display().to_string();
    let dir = r.join(".tmuxedo/workflows");
    std::fs::create_dir_all(&dir).unwrap();
    let team = "schema = 1\nname = \"from the repo\"\n[[step]]\nid = \"bb\"\nagent = { plugin = \"claude\" }\nprompt = \"say REPO\"\n";
    std::fs::write(dir.join("ship.toml"), team).unwrap();
    let rel = ".tmuxedo/workflows/ship.toml";
    let by_path = json!({"path": rel, "cwd": cwd});
    let by_name = json!({"name": "ship", "cwd": cwd});

    // Not approved: refused however it's named, and the dry run says why.
    for p in [&by_path, &by_name, &json!({"path": r.join(rel).display().to_string()})] {
        assert_eq!(
            h.fails("workflow.start", p.clone()).await["code"],
            "workflow_not_approved",
            "{p}"
        );
    }
    let plan = h.ok("workflow.plan", by_path.clone()).await;
    assert_eq!(plan["can_run"], false);
    assert!(plan.to_string().contains("not_approved"), "{plan}");
    assert_eq!(h.ok("workflow.list", json!({})).await["runs"], json!([]));

    // What a review reads.
    let list = h.ok("workflow.repo_list", json!({"cwd": cwd})).await;
    let f = &list["files"][0];
    assert_eq!((f["path"].as_str(), f["approved"].as_bool()), (Some(rel), Some(false)));
    assert_eq!(f["text"], team);
    let hash = f["hash"].as_str().unwrap().to_string();
    assert!(f.get("previous").is_none());

    // An approval names the version reviewed; another is refused.
    let wrong = h
        .fails(
            "workflow.approve",
            json!({"cwd": cwd, "path": rel, "hash": "0".repeat(64), "grants": []}),
        )
        .await;
    assert_eq!(wrong["code"], "hash_changed");
    // An agent can't approve: the same call from inside a pane.
    let (bin, _) = fake_env();
    let tool = bin.join("tmuxedo");
    // Tests share this folder and run at once: another may link it first.
    let _ = std::os::unix::fs::symlink(BIN, &tool);
    let out = h.dir.path().join("from-pane.txt");
    let line = format!(
        "'{}' api workflow.approve '{}' > '{}' 2>&1\n",
        tool.display(),
        json!({"cwd": cwd, "path": rel, "hash": hash, "grants": []}),
        out.display()
    );
    // Typed again until it answers: a line sent while the pane's shell is
    // still starting can be lost, and the call is refused each time, so
    // repeating it is harmless.
    let end = Instant::now() + common::patience(S);
    let mut sent = Instant::now() - Duration::from_secs(10);
    while std::fs::read_to_string(&out).map_or(true, |t| t.trim().is_empty()) {
        assert!(Instant::now() < end, "the pane's call never answered");
        if sent.elapsed() >= Duration::from_secs(3) {
            h.ok("pane.send_text", json!({"pane_id": "w1:p1", "text": line})).await;
            sent = Instant::now();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let said = std::fs::read_to_string(&out).unwrap();
    assert!(said.contains("not_supported"), "{said}");
    assert_eq!(
        h.fails("workflow.start", by_path.clone()).await["code"],
        "workflow_not_approved"
    );

    // A person approves that version, from a terminal outside the panes (the CLI), and it runs.
    let cli = |args: &[&str]| {
        let o = Command::new(&tool)
            .args(args)
            .env("TMUXEDO_SOCKET_PATH", &h.sock)
            .current_dir(&r)
            .output()
            .unwrap();
        (
            o.status.success(),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    };
    let (ok, _, why) = cli(&["workflow", "run", "ship"]);
    assert!(!ok && why.contains("workflow_not_approved"), "{why}");
    let (ok, out, why) = cli(&["workflow", "repo"]);
    assert!(ok && out.contains(&hash), "{out} {why}");
    let (ok, out, why) = cli(&["workflow", "approve", rel, "--hash", &hash]);
    assert!(ok && out.contains("workflow_approved"), "{out} {why}");
    let list = h.ok("workflow.repo_list", json!({"cwd": cwd})).await;
    assert_eq!(list["files"][0]["approved"], true);
    let plan = h.ok("workflow.plan", by_name.clone()).await;
    assert_eq!(plan["can_run"], true, "{plan:#}");
    assert_eq!(plan["source"]["kind"], "repo");
    let a = h.ok("workflow.start", by_path.clone()).await;
    let id = a["run"]["id"].as_str().unwrap().to_string();
    assert_eq!(a["run"]["source"]["hash"], hash.as_str());
    until(&h, &id, "the run to finish", |r| r["status"] == "done").await;

    // The rest of the CLI: a run from a file named here, listed, shown, its plan.
    let (ok, out, why) = cli(&["workflow", "plan", "ship", "--cwd", cwd.as_str()]);
    assert!(ok && out.contains("\"can_run\": true"), "{out} {why}");
    let (ok, out, why) = cli(&["workflow", "run", rel]);
    assert!(ok && out.contains("workflow_started"), "{out} {why}");
    let started: Value = serde_json::from_str(&out).unwrap();
    let second = started["run"]["id"].as_str().unwrap().to_string();
    until(&h, &second, "the CLI's run to finish", |r| r["status"] == "done").await;
    let (ok, out, _) = cli(&["workflow", "list"]);
    assert!(ok && out.contains(&format!("\"id\": \"{second}\"")), "{out}");
    let (ok, out, _) = cli(&["workflow", "show", &second]);
    assert!(ok && out.contains("workflow_run") && !out.contains("say REPO"), "{out}");
    let (ok, out, _) = cli(&["workflow", "show", &second, "--text"]);
    assert!(ok && out.contains("say REPO"), "{out}");
    let (ok, out, _) = cli(&["workflow", "cancel", &second]);
    assert!(ok && out.contains("\"done\""), "an ended run stays what it was: {out}");

    // One changed byte: no approval, and the review shows what it was.
    let changed = team.replace("say REPO", "say REPO2");
    std::fs::write(dir.join("ship.toml"), &changed).unwrap();
    assert_eq!(
        h.fails("workflow.start", by_path.clone()).await["code"],
        "workflow_not_approved"
    );
    assert_eq!(h.ok("workflow.plan", by_path.clone()).await["can_run"], false);
    let list = h.ok("workflow.repo_list", json!({"cwd": cwd})).await;
    let f = &list["files"][0];
    assert_eq!(f["approved"], false);
    assert_eq!(f["previous"]["hash"], hash.as_str());
    assert_eq!(f["previous"]["text"], team);
    // The old hash can't be approved against the new file.
    assert_eq!(
        h.fails(
            "workflow.approve",
            json!({"cwd": cwd, "path": rel, "hash": hash, "grants": []})
        )
        .await["code"],
        "hash_changed"
    );
    // Back to the bytes approved: approved.
    std::fs::write(dir.join("ship.toml"), team).unwrap();
    assert_eq!(h.ok("workflow.plan", by_path.clone()).await["can_run"], true);

    // A symlink out of the repository is no team file.
    let outside = h.dir.path().join("outside.toml");
    std::fs::write(&outside, team).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("link.toml")).unwrap();
    let e = h
        .fails(
            "workflow.start",
            json!({"path": ".tmuxedo/workflows/link.toml", "cwd": cwd}),
        )
        .await;
    assert_eq!(e["code"], "invalid_request", "{e}");
    assert_eq!(
        h.fails(
            "workflow.approve",
            json!({"cwd": cwd, "path": "../outside.toml", "hash": hash, "grants": []})
        )
        .await["code"],
        "invalid_request"
    );
    // Text handed over by a caller is the caller's own: it isn't held back.
    let own = h.ok("workflow.start", json!({"text": changed, "cwd": cwd})).await;
    assert_eq!(own["run"]["source"]["kind"], "library");
    // Your own file wins a name over a repository's.
    assert_eq!(
        h.fails("workflow.start", json!({"name": "../x", "cwd": cwd})).await["code"],
        "invalid_params"
    );
    assert_eq!(
        h.fails("workflow.start", json!({"name": "absent", "cwd": cwd})).await["code"],
        "workflow_not_found"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repo_team_with_its_own_roles_is_approved_as_a_closure_with_explicit_grants() {
    let h = {
        fake_env();
        H::start().await
    };
    let r = make_repo(h.dir.path());
    let cwd = r.display().to_string();
    std::fs::create_dir_all(r.join(".tmuxedo/teams")).unwrap();
    std::fs::create_dir_all(r.join(".tmuxedo/roles")).unwrap();
    let team =
        "schema = 1\nname = \"checked\"\n[[step]]\nid = \"check\"\nrole = \"checker\"\nprompt = \"say CHECKED\"\n";
    std::fs::write(r.join(".tmuxedo/teams/checked.toml"), team).unwrap();
    let role = "schema = 1\nid = \"checker\"\nname = \"Checker\"\ncli = \"claude\"\nsecrets = [\"GH_TOKEN\", \"NPM_TOKEN\"]\ninstructions = \"Check it.\"\n";
    std::fs::write(r.join(".tmuxedo/roles/checker.toml"), role).unwrap();
    std::fs::write(
        r.join(".tmuxedo/roles/broken.toml"),
        "id = \"broken\"\nname = \"B\"\nshell = 1\n",
    )
    .unwrap();
    let rel = ".tmuxedo/teams/checked.toml";
    let by_name = json!({"name": "checked", "cwd": cwd});

    // The review: the team, the role it reaches, the secrets that role asks for.
    let list = h.ok("workflow.repo_list", json!({"cwd": cwd})).await;
    let f = &list["files"][0];
    assert_eq!(
        (f["path"].as_str(), f["approved"].as_bool()),
        (Some(rel), Some(false)),
        "{list:#}"
    );
    assert_eq!(f["roles"][0]["id"], "checker");
    assert_eq!(f["roles"][0]["text"], role);
    assert_eq!(f["roles"][0]["role"]["secrets"], json!(["GH_TOKEN", "NPM_TOKEN"]));
    assert_eq!(
        f["secrets"],
        json!([{"name": "GH_TOKEN", "roles": ["checker"]}, {"name": "NPM_TOKEN", "roles": ["checker"]}])
    );
    assert_ne!(f["hash"], f["fileHash"], "the closure is more than the file");
    assert_eq!(list["role_problems"][0]["path"], ".tmuxedo/roles/broken.toml");
    let hash = f["hash"].as_str().unwrap().to_string();
    assert_eq!(
        h.fails("workflow.start", by_name.clone()).await["code"],
        "workflow_not_approved"
    );
    let plan = h.ok("workflow.plan", by_name.clone()).await;
    assert!(
        plan.to_string()
            .contains("Role \\\"Checker\\\" comes from a repository"),
        "{plan:#}"
    );

    // Approving says which secrets, always; only those asked can be granted.
    let at = |grants: Value| json!({"cwd": cwd, "path": rel, "hash": hash, "grants": grants});
    let no_grants = h
        .fails("workflow.approve", json!({"cwd": cwd, "path": rel, "hash": hash}))
        .await;
    assert_eq!(no_grants["code"], "invalid_params");
    assert_eq!(
        h.fails("workflow.approve", at(json!(["AWS_KEY"]))).await["code"],
        "secret_not_asked"
    );
    let ok = h.ok("workflow.approve", at(json!(["GH_TOKEN"]))).await;
    assert_eq!(ok["grants"], json!(["GH_TOKEN"]));
    let list = h.ok("workflow.repo_list", json!({"cwd": cwd})).await;
    assert_eq!(
        (list["files"][0]["approved"].as_bool(), &list["files"][0]["grants"]),
        (Some(true), &json!(["GH_TOKEN"]))
    );

    // The secret not granted is withheld: the dry run says so, and the run's role hasn't it.
    let plan = h.ok("workflow.plan", by_name.clone()).await;
    assert_eq!(plan["can_run"], true, "{plan:#}");
    let warn = plan["problems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["code"] == "secret_not_granted")
        .cloned();
    assert!(
        warn.as_ref()
            .is_some_and(|w| w["message"].as_str().unwrap().contains("NPM_TOKEN")),
        "{plan:#}"
    );
    let a = h.ok("workflow.start", by_name.clone()).await;
    let id = a["run"]["id"].as_str().unwrap().to_string();
    assert_eq!(a["run"]["source"]["hash"], hash.as_str());
    assert_eq!(a["run"]["roles"][0]["ref"], "repo:checker");
    let whole = h.ok("workflow.get", json!({"run_id": id, "include_text": true})).await;
    assert_eq!(
        whole["run"]["roles"][0]["role"]["secrets"],
        json!(["GH_TOKEN"]),
        "{whole:#}"
    );
    until(&h, &id, "the run to finish", |r| r["status"] == "done").await;

    // A changed role is a changed closure: approval again, with the old text to compare.
    let role2 = role.replace("Check it.", "Check it, then push.");
    std::fs::write(r.join(".tmuxedo/roles/checker.toml"), &role2).unwrap();
    assert_eq!(
        h.fails("workflow.start", by_name.clone()).await["code"],
        "workflow_not_approved"
    );
    let list = h.ok("workflow.repo_list", json!({"cwd": cwd})).await;
    let f = &list["files"][0];
    assert_eq!(f["approved"], false);
    assert_ne!(f["hash"], hash.as_str());
    assert_eq!(f["fileHash"], list["files"][0]["fileHash"], "the team file is the same");
    assert_eq!(f["previous"]["roles"][".tmuxedo/roles/checker.toml"], role);
    assert_eq!(f["previous"]["grants"], json!(["GH_TOKEN"]));
    assert_eq!(h.fails("workflow.approve", at(json!([]))).await["code"], "hash_changed");
    // Approved again with nothing granted: the role runs with no secret.
    let hash2 = f["hash"].as_str().unwrap().to_string();
    h.ok(
        "workflow.approve",
        json!({"cwd": cwd, "path": rel, "hash": hash2, "grants": []}),
    )
    .await;
    let a = h.ok("workflow.start", by_name.clone()).await;
    let id = a["run"]["id"].as_str().unwrap().to_string();
    let whole = h.ok("workflow.get", json!({"run_id": id, "include_text": true})).await;
    assert!(whole["run"]["roles"][0]["role"].get("secrets").is_none(), "{whole:#}");
    until(&h, &id, "the second run to finish", |r| r["status"] == "done").await;
}

// ── restarts ─────────────────────────────────────────────────────────────

struct Killer(Child);
impl Drop for Killer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn sigkill(k: &mut Killer) {
    // SAFETY: plain kill(2) on our own child.
    unsafe { libc::kill(k.0.id() as i32, libc::SIGKILL) };
    let _ = k.0.wait();
}

/// A holder and a runner, each its own process, as on a machine.
struct Procs {
    d: PathBuf,
    home: PathBuf,
    gw: FakeGateway,
    path: String,
    runs: u32,
    unsure_ms: Option<u64>,
}

impl Procs {
    async fn new(d: &Path) -> Procs {
        fake_env();
        let home = d.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            d.join("runner.toml"),
            format!("server = 'http://127.0.0.1:9'\ntoken = '{TOKEN}'\nauto_update = false\n"),
        )
        .unwrap();
        Procs {
            d: d.to_path_buf(),
            home,
            gw: FakeGateway::start().await,
            path: std::env::var("PATH").unwrap_or_default(),
            runs: 0,
            unsure_ms: None,
        }
    }

    fn holder(&mut self) -> Killer {
        self.runs += 1;
        let sock = self.d.join("h.sock");
        let _ = std::fs::remove_file(&sock);
        let child = Command::new(BIN)
            .args(["holder", "--socket"])
            .arg(&sock)
            .env("HOME", &self.home)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(self.d.join(format!("holder{}.log", self.runs))).unwrap())
            .spawn()
            .unwrap();
        let until = Instant::now() + common::patience(S);
        while std::os::unix::net::UnixStream::connect(&sock).is_err() {
            assert!(Instant::now() < until, "holder did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
        Killer(child)
    }

    async fn runner(&mut self) -> (Killer, common::Conn, H) {
        self.runs += 1;
        let mut cmd = Command::new(BIN);
        if let Some(ms) = self.unsure_ms {
            cmd.env("TMUXEDO_WORKFLOW_UNSURE_MS", ms.to_string());
        }
        let child = cmd
            .args([
                "run",
                "--no-start-holder",
                "--server",
                &self.gw.url,
                "--shell",
                "sh",
                "-i",
            ])
            .env("AIMUX_RUNNER_TOKEN", TOKEN)
            .env("AIMUX_STATE_DIR", self.d.join("state"))
            .env("AIMUX_HOLDER_SOCKET", self.d.join("h.sock"))
            .env("AIMUX_RUNNER_SOCKET", self.d.join("r.sock"))
            .env("AIMUX_CONFIG", self.d.join("runner.toml"))
            .env("HOME", &self.home)
            .env("PATH", &self.path)
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(self.d.join(format!("runner{}.log", self.runs))).unwrap())
            .spawn()
            .unwrap();
        let mut c = self.gw.accept(S).await.expect("the runner connects");
        c.hello(S).await;
        relay_needs(&mut c).await;
        let h = H::attach_to(&self.d.join("r.sock")).await;
        (Killer(child), c, h)
    }
}

const TWO: &str = r#"
schema = 1
name = "two"
[[step]]
id = "one"
worktree = "r{run}-1"
agent = { plugin = "claude" }
prompt = "busy"
[[step]]
id = "gate"
kind = "gate"
after = "one"
needs_you = "approve"
title = "Go on?"
[[step]]
id = "two"
after = "gate"
agent = { plugin = "claude" }
prompt = "say SECOND"
"#;

async fn answer(c: &mut common::Conn, id: &str, params: Value) -> Value {
    c.send(json!({"t": "req", "id": id, "method": "needs.respond", "params": params}))
        .await;
    c.res(id).await
}

async fn open_item(c: &mut common::Conn, pred: impl Fn(&Value) -> bool) -> Value {
    let f = c
        .text(S, |v| {
            v["t"] == "needs" && v["items"].as_array().is_some_and(|l| l.iter().any(&pred))
        })
        .await;
    f["items"].as_array().unwrap().iter().find(|i| pred(i)).unwrap().clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_survives_the_runner_being_killed_and_repeats_nothing() {
    let dir = common::tempdir();
    let d = dir.path();
    let mut p = Procs::new(d).await;
    let repo = make_repo(d);
    let cwd = repo.display().to_string();
    let mut hold = p.holder();
    let (mut r1, _c1, h) = p.runner().await;

    // Its screen shows Claude's spinner: after the restart the hook that said "working" is gone
    // and the screen is all the runner has. A quiet screen would read as idle, and protocol.md
    // "Workflow runs" counts an idle screen as done 10 s after the restart, so on a slow machine
    // the check below would land either side of that line (nightly verify 11-25, task #3511).
    let team = TWO.replace("prompt = \"busy\"", "prompt = \"busy, spinning\"");
    let a = h.ok("workflow.start", json!({"text": team, "cwd": cwd})).await;
    let id = a["run"]["id"].as_str().unwrap().to_string();
    let run = working(&h, &id, "one", 0).await;
    let the_pane = pane(&run, "one", 0);
    let pid = h.ok("pane.process_info", json!({"pane_id": the_pane})).await["process_info"]["shell_pid"].clone();
    // The fake agent writes its transcript a moment after the pane is working.
    let by = Instant::now() + common::patience(S);
    while transcripts(&p.home, d, "keep working") == 0 && Instant::now() < by {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(transcripts(&p.home, d, "keep working"), 1);
    let tree = PathBuf::from(node(&run, "one")["branches"][0]["worktreePath"].as_str().unwrap());
    let record: Value =
        serde_json::from_slice(&std::fs::read(d.join("state/workflows/runs").join(format!("{id}.json"))).unwrap())
            .unwrap();
    assert_eq!(record["roles"], json!([]));
    assert_eq!(record["text"], team, "the run keeps the team as it was");

    // Killed mid-step. The agent is still at it, in the holder.
    sigkill(&mut r1);
    drop(h);
    let (r2, mut c2, h) = p.runner().await;
    let mut r2 = r2;
    let run = get(&h, &id).await;
    assert_eq!(run["status"], "running");
    assert_eq!(phase(&run, "one", 0), "working");
    assert_eq!(pane(&run, "one", 0), the_pane);
    let again = h.ok("pane.process_info", json!({"pane_id": the_pane})).await;
    assert_eq!(again["process_info"]["shell_pid"], pid, "the same process");
    let shown = h.ok("pane.get", json!({"pane_id": the_pane})).await;
    assert_eq!(
        shown["pane"]["workflow"]["runId"],
        id.as_str(),
        "the pane's meta came back"
    );
    // Some ticks later, past the 10 s an idle screen would need: no second prompt, no second
    // worktree, not finished by mistake. The screen says working, so no timing decides this.
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(transcripts(&p.home, d, "keep working"), 1, "not prompted again");
    assert_eq!(
        phase(&get(&h, &id).await, "one", 0),
        "working",
        "a screen still working isn't done"
    );
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 2);

    // The turn ends: the step hands on to the gate.
    std::fs::write(tree.join("made.txt"), "work\n").unwrap();
    h.ok("pane.send_text", json!({"pane_id": the_pane, "text": "done\n"}))
        .await;
    let run = until(&h, &id, "the gate", |r| node(r, "gate")["status"] == "blocked").await;
    let diff = node(&run, "one")["branches"][0]["diffPath"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(std::fs::read_to_string(&diff).unwrap().contains("made.txt"));
    let item = open_item(&mut c2, |i| i["title"] == "Go on?").await;

    // Killed at the gate: the question comes back with the same id, and is answered once.
    sigkill(&mut r2);
    drop(h);
    let (_r3, mut c3, h) = p.runner().await;
    let back = open_item(&mut c3, |i| i["title"] == "Go on?").await;
    assert_eq!(back["id"], item["id"]);
    assert_eq!(
        back["createdAt"], item["createdAt"],
        "the same question, as old as it was"
    );
    assert_eq!(get(&h, &id).await["status"], "waiting");
    let a = answer(&mut c3, "g1", json!({"itemId": back["id"], "responseId": "approve"})).await;
    assert_eq!(a["result"]["outcome"], "accepted", "{a}");
    let run = until(&h, &id, "the end", |r| r["status"] == "done").await;
    assert_eq!(phase(&run, "two", 0), "done");
    assert_eq!(transcripts(&p.home, d, "keep working"), 1);
    assert_eq!(
        transcripts(&p.home, d, "\"say SECOND\""),
        0,
        "said to the fake as a line, not a phrase of it"
    );
    assert_eq!(transcripts(&p.home, d, "SECOND"), 2, "told once and said back once");
    drop(hold.0.kill());
}

/// The narrow window: the runner died with a prompt on its way, and the record
/// says so. Done by hand, as the window is too short to hit: the kill is real,
/// the record is what the runner writes just before it sends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_prompt_that_may_have_gone_is_never_sent_twice() {
    let dir = common::tempdir();
    let d = dir.path();
    let mut p = Procs::new(d).await;
    let repo = make_repo(d);
    let cwd = repo.display().to_string();
    let mut hold = p.holder();
    let (mut r1, _c1, h) = p.runner().await;
    let a = h.ok("workflow.start", json!({"text": TWO, "cwd": cwd})).await;
    let id = a["run"]["id"].as_str().unwrap().to_string();
    let run = working(&h, &id, "one", 0).await;
    let the_pane = pane(&run, "one", 0);
    sigkill(&mut r1);
    drop(h);
    let file = d.join("state/workflows/runs").join(format!("{id}.json"));
    let mut rec: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    rec["nodes"][0]["branches"][0]["phase"] = json!("prompting");
    std::fs::write(&file, rec.to_string()).unwrap();

    let (_r2, mut c2, h) = p.runner().await;
    let run = get(&h, &id).await;
    assert_eq!(phase(&run, "one", 0), "interrupted");
    assert_eq!(node(&run, "one")["branches"][0]["reason"], "restart_while_prompting");
    assert_eq!(run["status"], "waiting");
    let item = open_item(&mut c2, |i| {
        i["id"].as_str().is_some_and(|s| s.ends_with("-interrupted"))
    })
    .await;
    assert!(
        item["detail"]["text"].as_str().unwrap().contains("won't send it again"),
        "{item}"
    );
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        transcripts(&p.home, d, "keep working"),
        1,
        "it stays waiting, and nothing goes"
    );
    assert_eq!(node(&get(&h, &id).await, "gate")["status"], "waiting");
    // The record's word is kept across another restart too; a person decides.
    let a = answer(&mut c2, "i1", json!({"itemId": item["id"], "responseId": "approve"})).await;
    assert_eq!(a["result"]["outcome"], "accepted", "{a}");
    let run = until(&h, &id, "the gate", |r| node(r, "gate")["status"] == "blocked").await;
    assert_eq!(phase(&run, "one", 0), "done");
    assert!(
        node(&run, "one")["branches"][0]["diffPath"].is_string(),
        "it gets its diff"
    );
    assert_eq!(pane(&run, "one", 0), the_pane);
    assert_eq!(transcripts(&p.home, d, "keep working"), 1);

    // "Fail it" instead, on another run.
    let (r3, c3, h) = {
        drop(h);
        (_r2, c2, H::attach_to(&d.join("r.sock")).await)
    };
    let mut r3 = r3;
    let b = h
        .ok(
            "workflow.start",
            json!({"text": TWO.replace("r{run}", "b{run}"), "cwd": cwd}),
        )
        .await;
    let idb = b["run"]["id"].as_str().unwrap().to_string();
    working(&h, &idb, "one", 0).await;
    sigkill(&mut r3);
    drop(h);
    drop(c3);
    let file = d.join("state/workflows/runs").join(format!("{idb}.json"));
    let mut rec: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    rec["nodes"][0]["branches"][0]["phase"] = json!("creating");
    std::fs::write(&file, rec.to_string()).unwrap();
    let (_r4, mut c4, h) = p.runner().await;
    let want = format!("wf-{idb}-one-1-interrupted");
    let item = open_item(&mut c4, |i| i["id"] == want.as_str()).await;
    let a = answer(&mut c4, "i2", json!({"itemId": item["id"], "responseId": "deny"})).await;
    assert_eq!(a["result"]["outcome"], "accepted", "{a}");
    let run = until(&h, &idb, "the end", |r| r["status"] == "failed").await;
    assert_eq!(node(&run, "one")["branches"][0]["reason"], "restart_while_creating");
    assert_eq!(node(&run, "two")["status"], "skipped");
    drop(hold.0.kill());
}

/// The holder goes too: the pane comes back as a resume, which says nothing
/// about the turn it was in. A person decides; the prompt isn't sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lost_process_is_for_a_person_to_judge() {
    let dir = common::tempdir();
    let d = dir.path();
    let mut p = Procs::new(d).await;
    let repo = make_repo(d);
    let cwd = repo.display().to_string();
    let mut hold = p.holder();
    let (mut r1, _c1, h) = p.runner().await;
    let a = h.ok("workflow.start", json!({"text": TWO, "cwd": cwd})).await;
    let id = a["run"]["id"].as_str().unwrap().to_string();
    working(&h, &id, "one", 0).await;
    sigkill(&mut r1);
    sigkill(&mut hold);
    drop(h);
    let _hold2 = p.holder();
    let (_r2, mut c2, h) = p.runner().await;
    let run = get(&h, &id).await;
    assert_eq!(phase(&run, "one", 0), "interrupted", "{run:#}");
    assert_eq!(node(&run, "one")["branches"][0]["reason"], "process_lost");
    open_item(&mut c2, |i| {
        i["id"].as_str().is_some_and(|s| s.ends_with("-interrupted"))
    })
    .await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(transcripts(&p.home, d, "keep working"), 1);
}

/// An agent that finished while the runner was down leaves no word of it, and a
/// quiet screen could mean either. After a while, a person is asked; if the
/// agent speaks first, the question goes away.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn when_it_can_not_tell_it_asks_and_the_agents_own_word_settles_it() {
    let dir = common::tempdir();
    let d = dir.path();
    let mut p = Procs::new(d).await;
    p.unsure_ms = Some(500);
    let repo = make_repo(d);
    let _hold = p.holder();
    let (mut r1, _c1, h) = p.runner().await;
    let a = h
        .ok(
            "workflow.start",
            json!({"text": TWO, "cwd": repo.display().to_string()}),
        )
        .await;
    let id = a["run"]["id"].as_str().unwrap().to_string();
    let run = working(&h, &id, "one", 0).await;
    let the_pane = pane(&run, "one", 0);
    sigkill(&mut r1);
    drop(h);
    let (_r2, mut c2, h) = p.runner().await;
    let run = until(&h, &id, "the question", |r| phase(r, "one", 0) == "interrupted").await;
    assert_eq!(node(&run, "one")["branches"][0]["reason"], "unsure_after_restart");
    let item = open_item(&mut c2, |i| {
        i["id"].as_str().is_some_and(|s| s.ends_with("-interrupted"))
    })
    .await;
    assert!(
        item["detail"]["text"].as_str().unwrap().contains("can't tell"),
        "{item}"
    );
    // The turn ends: the agent's own word settles it.
    h.ok("pane.send_text", json!({"pane_id": the_pane, "text": "done\n"}))
        .await;
    let run = until(&h, &id, "the gate", |r| node(r, "gate")["status"] == "blocked").await;
    assert_eq!(phase(&run, "one", 0), "done");
    let open = h.ok("needs.list", json!({})).await;
    assert!(!open.to_string().contains("-interrupted"), "{open}");
}
