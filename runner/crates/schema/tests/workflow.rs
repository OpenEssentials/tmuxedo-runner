//! Workflow files against packages/protocol/fixtures: the checks of
//! agent-team-builder.md §3.4 (workflow-checks.json) and the format-preserving
//! round trip (workflows/). Web runs the same cases through the WebAssembly
//! build: web/tests/plugins/workflow-wasm.test.ts.

use std::path::PathBuf;

use serde_json::{json, Value};
use tmuxedo_schema::workflow::{parse, Severity, MAX_WORKFLOW_BYTES};
use tmuxedo_schema::workflow_check::{branches, check, estimate, Context, AGENT_MEMORY_BYTES};
use tmuxedo_schema::workflow_edit::edit;
use tmuxedo_schema::{edit_workflow_text, validate_workflow_text};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../packages/protocol/fixtures")
}

fn cases() -> Value {
    serde_json::from_str(&std::fs::read_to_string(fixtures().join("workflow-checks.json")).unwrap()).unwrap()
}

/// The case's context: the shared one, with the case's keys over it.
fn context_of(fx: &Value, case: &Value) -> Value {
    let mut ctx = fx["context"].clone();
    if let Some(over) = case.get("context").and_then(Value::as_object) {
        for (k, v) in over {
            ctx[k] = v.clone();
        }
    }
    ctx
}

/// `severity code path #branch`, sorted.
fn found(problems: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for p in problems.as_array().unwrap() {
        let mut line = format!(
            "{} {} {}",
            p["severity"].as_str().unwrap(),
            p["code"].as_str().unwrap(),
            p["path"].as_str().unwrap()
        );
        if let Some(b) = p.get("branch") {
            line.push_str(&format!(" #{b}"));
        }
        out.push(line.trim().to_string());
    }
    out.sort();
    out
}

fn wanted(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

/// A message is a sentence a person can act on: never a code, never empty.
fn assert_plain_sentence(name: &str, message: &str) {
    let first = message.chars().next().unwrap_or(' ');
    assert!(first.is_uppercase() || first == '"', "{name}: starts oddly: {message}");
    assert!(message.ends_with('.'), "{name}: no full stop: {message}");
    assert!(message.split_whitespace().count() >= 4, "{name}: too short: {message}");
    assert!(
        !message.contains('_')
            || message.contains("GH_TOKEN")
            || message.contains("needs_you")
            || message.contains("stop_on"),
        "{name}: reads like code: {message}"
    );
}

#[test]
fn every_case_finds_what_it_should() {
    let fx = cases();
    let mut failed = Vec::new();
    for case in fx["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let ctx = context_of(&fx, case).to_string();
        let got = validate_workflow_text(case["toml"].as_str().unwrap(), &ctx);
        if found(&got["problems"]) != wanted(&case["problems"]) {
            failed.push(format!(
                "{name}: got {:?}, wanted {:?}",
                found(&got["problems"]),
                wanted(&case["problems"])
            ));
        }
        let refused = case.get("refused").is_some();
        if got["workflow"].is_null() != refused {
            failed.push(format!("{name}: refused should be {refused}"));
        }
        if let Some(u) = case.get("unknown") {
            if &got["unknown"] != u {
                failed.push(format!("{name}: unknown {}", got["unknown"]));
            }
        }
        for p in got["problems"].as_array().unwrap() {
            assert_plain_sentence(name, p["message"].as_str().unwrap());
        }
    }
    assert!(failed.is_empty(), "\n{}", failed.join("\n"));
}

#[test]
fn the_fixture_covers_every_check_of_the_design() {
    let fx = cases();
    let mut all = String::new();
    for case in fx["cases"].as_array().unwrap() {
        all.push_str(&case["problems"].to_string());
    }
    for code in [
        "helper_cli_mismatch",
        "after_cycle",
        "helpers_over_limit",
        "helper_depth_over_limit",
        "helper_access_capped",
        "helper_secret_env",
        "helper_field_parent",
        "not_approved",
        "gate_last",
        "prompt_empty",
        "cli_not_installed",
        "cli_signed_out",
        "memory_over",
        "memory_tight",
    ] {
        assert!(all.contains(code), "no case for {code}");
    }
    assert!(all.contains("#2"), "no case for one branch only");
}

fn problems_of(toml: &str, ctx: Value) -> Vec<tmuxedo_schema::workflow::WorkflowProblem> {
    let wf = parse(toml).workflow.unwrap();
    check(&wf, &Context::from_json(&ctx).unwrap())
}

#[test]
fn the_messages_of_section_3_4_say_what_it_says() {
    let fx = cases();
    let ctx = fx["context"].clone();
    let by = |name: &str| {
        fx["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()["toml"]
            .as_str()
            .unwrap()
            .to_string()
    };

    let p = problems_of(&by("only-the-affected-branches"), ctx.clone());
    assert_eq!(p[0].step.as_deref(), Some("aa"));
    assert_eq!(p[0].branch, Some(2));
    assert!(
        p[0].message
            .starts_with("Branch #2 (Codex) of step \"aa\" can't use helper \"Tester\""),
        "{}",
        p[0].message
    );
    assert_eq!(
        p[0].fixes,
        ["make_step", "use_any_role", "remove_helper", "only_alternate:claude"]
    );

    let p = problems_of(&by("a-helper-that-wants-more-than-its-parent"), ctx.clone());
    assert_eq!(
        p[0].message,
        "Editor wants edit+shell but Judge is read-only, so Editor will be read-only here."
    );
    assert!(p[0].fixes.is_empty(), "the cap has no fix, only an explanation");

    let p = problems_of(&by("a-helper-s-secret-in-the-agent-env"), ctx.clone());
    assert!(
        p[0].message
            .starts_with("GH_TOKEN will be visible to the whole pane (Judge and every helper)."),
        "{}",
        p[0].message
    );
    assert_eq!(p[0].fixes, ["mcp_only"]);

    let p = problems_of(&by("a-longer-cycle"), ctx.clone());
    assert_eq!(p[0].steps.len(), 3, "the whole loop is highlighted");
    assert!(p[0].message.contains(" → "), "{}", p[0].message);

    let p = problems_of(
        &by("machine-too-small"),
        json!({ "machine": { "name": "laptop", "plugins": { "claude": { "installed": true, "signed_in": true } }, "free_bytes": 1_073_741_824u64 } }),
    );
    assert!(p[0].message.contains("3 agents"), "{}", p[0].message);
    assert!(p[0].message.contains("laptop"), "{}", p[0].message);
    assert_eq!(p[0].severity, Severity::Error);

    let p = problems_of(&by("a-field-the-cli-can-t-carry"), ctx);
    assert_eq!(
        p[0].message,
        "Codex can't give helper \"Taught\" its own instructions, so it is applied to the parent pane."
    );
}

#[test]
fn errors_come_first_and_problems_point_at_their_line() {
    let toml = "name = \"T\"\n\n[[step]]\nid = \"aa\"\nprompt = \"\"\nrole = \"nobody\"\nsubagents = []\n";
    let got = validate_workflow_text(toml, "{}");
    let list = got["problems"].as_array().unwrap();
    assert_eq!(list[0]["code"], "role_not_found");
    assert_eq!(list[0]["line"], 6);
    assert_eq!(list[1]["code"], "prompt_empty");
    assert_eq!(list[1]["severity"], "info");

    let bad = "name = \"T\"\n\n[[step]]\nid = \"aa\"\nkind = \"loop\"\nagent = { plugin = \"claude\" }\n";
    let got = validate_workflow_text(bad, "{}");
    assert_eq!(got["problems"][0]["line"], 5);

    let broken = "name = \"T\"\nid = \n";
    let got = validate_workflow_text(broken, "{}");
    assert_eq!(got["problems"][0]["code"], "toml");
    assert_eq!(got["problems"][0]["line"], 2);
    assert!(got["workflow"].is_null());
}

#[test]
fn the_normal_form_is_what_clients_read() {
    let toml = "name = \"T\"\ninputs = { n = { type = \"int\", default = 2 } }\n[[step]]\nid = \"aa\"\nrole = \"judge@4\"\nfanout = \"{inputs.n}\"\nsubagents = [\"explorer\"]\n[[step]]\nid = \"bb\"\nafter = \"aa\"\nkind = \"gate\"\nneeds_you = \"choose\"\ntitle = \"Which?\"\n[layout]\naa = [1, 2.5]\n";
    let got = validate_workflow_text(toml, "{}");
    assert_eq!(
        got["workflow"],
        json!({
            "schema": 1,
            "name": "T",
            "inputs": { "n": { "type": "int", "default": 2 } },
            "steps": [
                { "id": "aa", "kind": "agent", "after": [], "role": { "id": "judge", "version": 4 }, "fanout": { "input": "n" }, "subagents": ["explorer"] },
                { "id": "bb", "kind": "gate", "after": ["aa"], "needs_you": "choose", "title": "Which?" }
            ],
            "layout": { "aa": [1.0, 2.5] }
        })
    );
}

#[test]
fn a_context_that_can_not_be_read_is_a_problem_not_a_pass() {
    let got = validate_workflow_text("name = \"T\"\n", "not json");
    assert_eq!(got["problems"][0]["code"], "context");
    let got = validate_workflow_text("name = \"T\"\n", r#"{"roles":[{"role":{"id":"X"}}]}"#);
    assert_eq!(got["problems"][0]["code"], "context");
    assert_eq!(got["problems"][0]["path"], "context.roles.0");
}

#[test]
fn hostile_files_cost_a_bounded_amount_of_work() {
    let huge = "#".repeat(MAX_WORKFLOW_BYTES + 1);
    assert_eq!(validate_workflow_text(&huge, "{}")["problems"][0]["code"], "too_large");
    let deep = format!("name = \"T\"\nx = {}1{}\n", "[".repeat(5000), "]".repeat(5000));
    assert_eq!(validate_workflow_text(&deep, "{}")["problems"][0]["code"], "toml");
    let mut many = String::from("name = \"T\"\n");
    for i in 0..65 {
        many.push_str(&format!("[[step]]\nid = \"s{i}\"\nagent = {{ plugin = \"claude\" }}\n"));
    }
    assert_eq!(validate_workflow_text(&many, "{}")["problems"][0]["code"], "too_many");
    // Roles that delegate in a circle end the depth walk.
    let ctx = json!({ "roles": [
        { "role": { "schema": 1, "id": "ping", "name": "Ping", "delegates": ["pong"] } },
        { "role": { "schema": 1, "id": "pong", "name": "Pong", "delegates": ["ping"] } }
    ], "caps": { "codex": { "subagents": "native", "hosts": ["codex"], "limits": { "max_depth": 1 } } } });
    let toml = "name = \"T\"\n[[step]]\nid = \"aa\"\nagent = { plugin = \"codex\" }\nprompt = \"go\"\nsubagents = [\"ping\"]\n";
    let got = validate_workflow_text(toml, &ctx.to_string());
    assert!(got["problems"].to_string().contains("helper_depth_over_limit"), "{got}");
}

// --- The round trip ---

fn golden_cases() -> Vec<String> {
    let mut names = Vec::new();
    for e in std::fs::read_dir(fixtures().join("workflows")).unwrap() {
        let file = e.unwrap().file_name().into_string().unwrap();
        if let Some(name) = file.strip_suffix(".edits.json") {
            names.push(name.to_string());
        }
    }
    names.sort();
    assert!(names.len() >= 3, "{names:?}");
    names
}

fn read(name: &str) -> String {
    std::fs::read_to_string(fixtures().join("workflows").join(name)).unwrap()
}

fn comments(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.find('#').map(|at| l[at..].to_string()))
        .collect()
}

#[test]
fn a_file_nobody_edited_comes_back_byte_for_byte() {
    for name in golden_cases() {
        let text = read(&format!("{name}.toml"));
        let doc: toml_edit::DocumentMut = text.parse().unwrap();
        assert_eq!(doc.to_string(), text, "{name}");
        assert_eq!(edit(&text, &json!([])).unwrap(), text, "{name}");
        // A no-op edit goes through the whole path.
        let same = edit(&text, &json!([{ "op": "unset_top", "key": "no_such_key" }])).unwrap();
        assert_eq!(same, text, "{name}");
    }
}

#[test]
fn edits_match_their_golden_files() {
    for name in golden_cases() {
        let text = read(&format!("{name}.toml"));
        let edits: Value = serde_json::from_str(&read(&format!("{name}.edits.json"))).unwrap();
        let golden = read(&format!("{name}.golden.toml"));
        let out = edit(&text, &edits).unwrap();
        assert_eq!(out, golden, "{name}");
        // The result is a workflow, and it is stable: read and written again, the same bytes.
        let doc: toml_edit::DocumentMut = out.parse().unwrap();
        assert_eq!(doc.to_string(), golden, "{name}");
        assert!(parse(&out).workflow.is_some(), "{name}: {:?}", parse(&out).problems);
    }
}

#[test]
fn the_golden_file_keeps_every_comment_and_unknown_key() {
    let text = read("fanout-judge.toml");
    let golden = read("fanout-judge.golden.toml");
    let kept = comments(&golden);
    for c in comments(&text) {
        assert!(kept.contains(&c), "lost {c}");
    }
    let before = parse(&text).unknown;
    assert!(before.contains(&"owner_note".to_string()), "{before:?}");
    assert!(before.contains(&"future_table".to_string()), "{before:?}");
    assert!(before.contains(&"step.0.notes".to_string()), "{before:?}");
    assert!(before.contains(&"step.0.experiment".to_string()), "{before:?}");
    let after = parse(&golden).unknown;
    for key in ["owner_note", "future_table", "step.0.notes", "step.0.experiment"] {
        assert!(after.contains(&key.to_string()), "lost {key}: {after:?}");
    }
}

#[test]
fn line_endings_and_a_missing_last_newline_survive() {
    let crlf = "name = \"T\"\r\n# a comment\r\n[[step]]\r\nid = \"aa\"\r\nagent = { plugin = \"claude\" }\r\n";
    let out = edit(crlf, &json!([{ "op": "unset_top", "key": "nothing" }])).unwrap();
    assert_eq!(out, crlf);
    let bare = "name = \"T\"";
    assert_eq!(
        edit(bare, &json!([{ "op": "unset_top", "key": "nothing" }])).unwrap(),
        bare
    );
}

#[test]
fn an_edit_that_can_not_apply_changes_nothing() {
    let text = "name = \"T\"\n[[step]]\nid = \"aa\"\nagent = { plugin = \"claude\" }\n";
    for (edits, says) in [
        (
            json!([{ "op": "set_step", "step": "zz", "key": "prompt", "value": "x" }]),
            "no step called",
        ),
        (
            json!([{ "op": "set_top", "key": "name", "value": "U" }, { "op": "remove_step", "step": "zz" }]),
            "no step called",
        ),
        (
            json!([{ "op": "add_step", "fields": { "id": "aa" } }]),
            "already a step",
        ),
        (
            json!([{ "op": "add_step", "fields": { "prompt": "x" } }]),
            "needs an \"id\"",
        ),
        (
            json!([{ "op": "set_top", "key": "step", "value": 1 }]),
            "edits of its own",
        ),
        (
            json!([{ "op": "set_top", "key": "x", "value": null }]),
            "no empty value",
        ),
        (json!([{ "op": "paint" }]), "no \"paint\" edit"),
        (json!({ "op": "not a list" }), "must be a list"),
    ] {
        let got = edit_workflow_text(text, &edits.to_string());
        assert!(got["text"].is_null(), "{edits}");
        let message = got["problems"][0]["message"].as_str().unwrap();
        assert!(message.contains(says), "{edits}: {message}");
    }
    let inline = "name = \"T\"\nstep = [{ id = \"aa\", agent = { plugin = \"claude\" } }]\n";
    assert!(parse(inline).workflow.is_some());
    let got = edit_workflow_text(inline, r#"[{"op":"set_step","step":"aa","key":"prompt","value":"x"}]"#);
    assert!(
        got["problems"][0]["message"].as_str().unwrap().contains("inline list"),
        "{got}"
    );
    let broken = edit_workflow_text("name = ", r#"[{"op":"set_top","key":"x","value":1}]"#);
    assert!(
        broken["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("not valid TOML"),
        "{broken}"
    );
}

#[test]
fn a_value_with_toml_in_it_stays_a_value() {
    let text = "name = \"T\"\n";
    let sneaky = "x\"\n[[step]]\nid = \"evil\"\nagent = { plugin = \"claude\" }\n# ";
    let out = edit(
        text,
        &json!([{ "op": "set_top", "key": "description", "value": sneaky }]),
    )
    .unwrap();
    let p = parse(&out);
    assert!(p.workflow.as_ref().unwrap().steps.is_empty(), "{out}");
    assert_eq!(p.workflow.unwrap().description.as_deref(), Some(sneaky));
    let out = edit(text, &json!([{ "op": "set_top", "key": "a b]\n[x", "value": 1 }])).unwrap();
    assert!(parse(&out).workflow.is_some(), "{out}");
}

const FANOUT: &str = r#"
schema = 1
name = "t"
inputs = { n = { type = "int", default = 2 } }
[[step]]
id = "build"
fanout = "{inputs.n}"
agent = { plugin = "claude" }
prompt = "x"
[[step]]
id = "judge"
after = "build"
agent = { plugin = "claude" }
prompt = "x"
"#;

#[test]
fn the_estimate_is_the_busiest_level_times_one_agent() {
    let wf = parse(FANOUT).workflow.unwrap();
    let mut ctx = Context::from_json(&json!({"inputs": {"n": 3}})).unwrap();
    let e = estimate(&wf, &ctx).unwrap();
    assert_eq!(e.peak_agents, 3);
    assert_eq!(e.peak_bytes, 3 * AGENT_MEMORY_BYTES);
    assert_eq!(e.level(), "unknown", "no machine to compare with");
    for (free, level) in [
        (e.peak_bytes - 1, "over"),
        (e.peak_bytes, "tight"),
        (e.peak_bytes * 100 / 80, "tight"),
        (e.peak_bytes * 2, "ok"),
    ] {
        ctx.machine = Some(tmuxedo_schema::workflow_check::Machine {
            free_bytes: Some(free),
            ..Default::default()
        });
        assert_eq!(estimate(&wf, &ctx).unwrap().level(), level, "{free}");
    }
    assert_eq!(estimate(&wf, &ctx).unwrap().to_json()["cost"], Value::Null);
}

#[test]
fn clients_read_the_estimate_beside_the_problems() {
    let a = validate_workflow_text(FANOUT, "{}");
    assert_eq!(a["estimate"]["peak_agents"], 2);
    assert_eq!(a["estimate"]["level"], "unknown");
    assert_eq!(a["estimate"]["free_bytes"], Value::Null);
    let looped = "schema = 1\nname = \"t\"\n[[step]]\nid = \"aa\"\nafter = \"bb\"\nagent = { plugin = \"claude\" }\nprompt = \"x\"\n[[step]]\nid = \"bb\"\nafter = \"aa\"\nagent = { plugin = \"claude\" }\nprompt = \"x\"\n";
    assert_eq!(validate_workflow_text(looped, "{}")["estimate"], Value::Null);
    assert_eq!(validate_workflow_text("name = 1", "{}")["estimate"], Value::Null);
}

#[test]
fn branches_are_one_per_agent_and_a_gate_has_none() {
    let wf = parse(FANOUT).workflow.unwrap();
    let ctx = Context::default();
    assert_eq!(branches(&wf, &ctx, &wf.steps[0]).len(), 2);
    assert_eq!(branches(&wf, &ctx, &wf.steps[0])[1].index, 2);
    assert_eq!(branches(&wf, &ctx, &wf.steps[1])[0].cli, Some("claude"));
    let g = parse("schema = 1\nname = \"t\"\n[[step]]\nid = \"gg\"\nkind = \"gate\"\nneeds_you = \"approve\"\ntitle = \"Ship?\"\n")
        .workflow
        .unwrap();
    assert!(branches(&g, &ctx, &g.steps[0]).is_empty());
}

#[test]
fn a_problem_about_a_helper_names_it_even_when_the_role_lists_it() {
    let roles = json!({ "roles": [
        { "role": { "schema": 1, "id": "builder", "name": "Builder", "access": "edit", "delegates": ["cl-tester"] } },
        { "role": { "schema": 1, "id": "cl-tester", "name": "Tester", "cli": "claude" } },
    ] });
    let ctx = Context::from_json(&roles).unwrap();
    let text = "name = \"T\"\n\n[[step]]\nid = \"build\"\nrole = \"builder\"\nfanout = 2\nalternate = [\"claude\", \"codex\"]\nworktree = \"w-{i}\"\nprompt = \"x\"\n";
    let wf = parse(text).workflow.unwrap();
    let found = check(&wf, &ctx);
    let p = found.iter().find(|p| p.code == "helper_cli_mismatch").unwrap();
    assert_eq!(p.path, "step.0.role");
    assert_eq!(p.helper.as_deref(), Some("cl-tester"));
    assert_eq!(p.to_json()["helper"], "cl-tester");
}

#[test]
fn a_spend_cap_is_dollars_above_nothing() {
    let team = |cap: &str| {
        format!("schema = 1\nname = \"t\"\n{cap}\n[[step]]\nid = \"build\"\nagent = {{ plugin = \"claude\" }}\nprompt = \"go\"\n")
    };
    let p = parse(&team("spend_cap_usd = 2.5"));
    assert!(p.problems.is_empty(), "{:?}", p.problems);
    let wf = p.workflow.unwrap();
    assert_eq!(wf.spend_cap_usd, Some(2.5));
    assert_eq!(wf.to_json()["spend_cap_usd"], json!(2.5));
    assert_eq!(parse(&team("")).workflow.unwrap().spend_cap_usd, None);
    for bad in [
        "spend_cap_usd = 0",
        "spend_cap_usd = -1",
        "spend_cap_usd = \"5\"",
        "spend_cap_usd = 1000000",
    ] {
        let p = parse(&team(bad));
        assert!(
            p.problems
                .iter()
                .any(|x| x.path == "spend_cap_usd" && x.code == "invalid"),
            "{bad}: {:?}",
            p.problems
        );
    }
}
