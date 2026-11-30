//! `tmuxedo team list|show|plan|run` (design agent-team-builder.md §5): a team
//! for people at a terminal, in sentences; `tmuxedo workflow` keeps the JSON for
//! scripts. `plan` is also the CI check for a repository's team: it exits non-zero
//! when the team can't run. Teams are read here; the web edits them.

use super::{call_local, parse_args, workflow_inputs, workflow_target, Args};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tmuxedo_schema::workflow::{parse, Workflow};

const USAGE: &str = "team list [--cwd dir] | show <name|file> [--cwd dir] | plan <name|file> [--input k=v] [--cwd dir] | run <name|file> [--input k=v] [--cwd dir]";

fn library() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join(".config/tmuxedo/workflows"))
}

/// The library's teams: (name, text), by name.
fn library_teams(dir: &Path) -> Vec<(String, String)> {
    let mut out = vec![];
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("toml") {
            continue;
        }
        let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(text) = std::fs::read_to_string(&p) {
            out.push((stem.to_string(), text));
        }
    }
    out.sort();
    out
}

/// A team's shape in a few words: "3 steps, needs task".
fn gist(w: &Workflow) -> String {
    let n = w.steps.len();
    let mut s = format!("{n} {}", if n == 1 { "step" } else { "steps" });
    if !w.inputs.is_empty() {
        let names: Vec<&str> = w.inputs.keys().map(String::as_str).collect();
        s.push_str(&format!(", needs {}", names.join(", ")));
    }
    s
}

fn list_line(name: &str, text: &str, note: &str) -> String {
    let parsed = parse(text);
    let what = parsed
        .workflow
        .as_ref()
        .map(gist)
        .unwrap_or_else(|| "has a problem: run tmuxedo team show".to_string());
    if note.is_empty() {
        format!("{name}  {what}")
    } else {
        format!("{name}  {what}  ({note})")
    }
}

/// `tmuxedo team show`: what the team does, for reading.
pub fn show_text(name: &str, text: &str) -> String {
    let parsed = parse(text);
    let Some(w) = parsed.workflow else {
        let mut out = format!("{name} can't be read:\n");
        for p in parsed.problems {
            out.push_str(&format!("  {}\n", p.message));
        }
        return out;
    };
    let mut out = format!("{}\n", w.name);
    if let Some(d) = w.description.as_deref().filter(|d| !d.is_empty()) {
        out.push_str(&format!("{d}\n"));
    }
    if !w.inputs.is_empty() {
        out.push_str("\nIt asks for:\n");
        for k in w.inputs.keys() {
            out.push_str(&format!("  {k}\n"));
        }
    }
    out.push_str("\nSteps:\n");
    for s in &w.steps {
        let title = s.title.as_deref().unwrap_or(&s.id);
        let who = s
            .role
            .as_ref()
            .map(|r| r.id.clone())
            .or_else(|| s.agent.as_ref().map(|a| a.plugin.clone()));
        let mut line = format!("  {title}");
        if let Some(who) = who {
            line.push_str(&format!(" · {who}"));
        }
        if !s.after.is_empty() {
            line.push_str(&format!(" · after {}", s.after.join(", ")));
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

fn gib(bytes: f64) -> String {
    format!("{:.1} GiB", bytes / (1024.0 * 1024.0 * 1024.0))
}

/// `tmuxedo team plan`: the dry run in sentences, from `workflow.plan`'s answer.
pub fn plan_text(p: &Value) -> String {
    let mut out = String::new();
    if let Some(n) = p["name"].as_str() {
        out.push_str(&format!("{n}\n"));
    }
    let panes = p["panes"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if !panes.is_empty() {
        out.push_str(&format!(
            "\nIt would open {} {}:\n",
            panes.len(),
            if panes.len() == 1 { "pane" } else { "panes" }
        ));
        for x in panes {
            let step = x["step"].as_str().unwrap_or("?");
            let branch = x["branch"].as_u64().map(|b| format!(" #{b}")).unwrap_or_default();
            let cli = x["plugin"].as_str().unwrap_or("no CLI ready");
            let at = x["worktree"]
                .as_str()
                .map(|w| format!(" in a new worktree {w}"))
                .unwrap_or_default();
            out.push_str(&format!("  {step}{branch}: {cli}{at}\n"));
        }
    }
    let m = &p["memory"];
    if let Some(peak) = m["peak_bytes"].as_f64() {
        let free = m["free_bytes"]
            .as_f64()
            .map(|f| format!(", {} free", gib(f)))
            .unwrap_or_default();
        out.push_str(&format!("\nMemory: about {} at its busiest{free}.\n", gib(peak)));
    }
    let problems = p["problems"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if !problems.is_empty() {
        out.push_str("\nProblems:\n");
        for x in problems {
            let word = if x["severity"] == "warning" { "Warning" } else { "Error" };
            out.push_str(&format!("  {word}: {}\n", x["message"].as_str().unwrap_or("")));
        }
    }
    let can = p["can_run"] == true;
    out.push_str(if can {
        "\nIt can run.\n"
    } else {
        "\nIt can't run yet.\n"
    });
    out
}

/// `tmuxedo team run`: what started, and where to follow it.
pub fn started_text(s: &Value) -> String {
    let id = s["run"]["id"].as_str().unwrap_or("?");
    let name = s["run"]["name"].as_str().unwrap_or("team");
    let panes = s["panes"].as_array().map_or(0, Vec::len);
    format!(
        "Started run {id} of {name}: {panes} {}. Follow it with prefix T in the terminal, on the web under Agents → Runs, or with tmuxedo workflow show {id}.",
        if panes == 1 { "pane" } else { "panes" }
    )
}

fn answer(method: &str, params: Value) -> Result<Value, String> {
    let v = call_local(method, params)?;
    if let Some(e) = v.get("error") {
        return Err(e["message"].as_str().unwrap_or("the runner refused").to_string());
    }
    Ok(v["result"].clone())
}

fn folder(a: &Args) -> Result<String, String> {
    match a.f("--cwd") {
        Some(c) => Ok(c),
        None => std::env::current_dir()
            .map(|d| d.display().to_string())
            .map_err(|e| e.to_string()),
    }
}

/// A team's text: a file, the library's by name, then the repository's by name.
fn team_text(target: &str, cwd: &str) -> Result<String, String> {
    if target.contains('/') || target.ends_with(".toml") {
        return std::fs::read_to_string(Path::new(cwd).join(target)).map_err(|e| format!("{target}: {e}"));
    }
    if let Some(t) = library().and_then(|d| std::fs::read_to_string(d.join(format!("{target}.toml"))).ok()) {
        return Ok(t);
    }
    let repo = answer("workflow.repo_list", json!({ "cwd": cwd }))?;
    repo["files"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|f| {
            f["path"]
                .as_str()
                .and_then(|p| Path::new(p).file_stem())
                .and_then(|s| s.to_str())
                == Some(target)
        })
        .and_then(|f| f["text"].as_str().map(str::to_string))
        .ok_or_else(|| format!("No team called {target}. tmuxedo team list shows them."))
}

pub fn cli(rest: &[String]) -> Result<(), String> {
    let Some(verb) = rest.first() else {
        return Err(USAGE.into());
    };
    let a = parse_args(&rest[1..]);
    let first = || a.pos.first().cloned().ok_or_else(|| USAGE.to_string());
    match verb.as_str() {
        "list" => {
            let cwd = folder(&a)?;
            let mut lines: Vec<String> = library()
                .map(|d| library_teams(&d))
                .unwrap_or_default()
                .iter()
                .map(|(n, t)| list_line(n, t, ""))
                .collect();
            // Outside a repository, or with the runner down, the library is still an answer.
            if let Ok(repo) = answer("workflow.repo_list", json!({ "cwd": cwd })) {
                for f in repo["files"].as_array().into_iter().flatten() {
                    let path = f["path"].as_str().unwrap_or("?");
                    let name = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or(path);
                    let note = if f["approved"] == true {
                        "from this repository"
                    } else {
                        "from this repository, not approved yet"
                    };
                    lines.push(list_line(name, f["text"].as_str().unwrap_or(""), note));
                }
            }
            if lines.is_empty() {
                println!("No teams yet. Build one on the web under Agents → Teams, or put a file in ~/.config/tmuxedo/workflows.");
            }
            for l in lines {
                println!("{l}");
            }
            Ok(())
        }
        "show" => {
            let name = first()?;
            print!("{}", show_text(&name, &team_text(&name, &folder(&a)?)?));
            Ok(())
        }
        "plan" | "run" => {
            let mut p = json!({ "cwd": folder(&a)?, "inputs": workflow_inputs(&a)? });
            workflow_target(&mut p, &first()?)?;
            if verb == "plan" {
                let r = answer("workflow.plan", p)?;
                print!("{}", plan_text(&r));
                return if r["can_run"] == true {
                    Ok(())
                } else {
                    Err("this team can't run yet".into())
                };
            }
            println!("{}", started_text(&answer("workflow.start", p)?));
            Ok(())
        }
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEAM: &str = r#"
schema = 1
name = "Fan-out then judge"
description = "Three builders and a judge"
[inputs.task]
type = "text"
[[step]]
id = "build"
title = "Build it"
agent = { plugin = "claude" }
prompt = "Do {inputs.task}"
[[step]]
id = "ship"
kind = "gate"
after = ["build"]
needs_you = "approve"
title = "Ship?"
"#;

    #[test]
    fn show_says_what_the_team_does_and_never_its_prompts() {
        let t = show_text("x", TEAM);
        assert!(t.contains("Fan-out then judge") && t.contains("Three builders"), "{t}");
        assert!(t.contains("It asks for:\n  task"), "{t}");
        assert!(t.contains("Build it · claude"), "{t}");
        assert!(t.contains("Ship? · after build"), "{t}");
        assert!(!t.contains("Do {inputs"), "{t}");
    }

    #[test]
    fn a_file_with_a_problem_says_so_in_show_and_list() {
        assert!(show_text("broken", "not = [ toml").contains("broken can't be read"));
        assert!(list_line("broken", "not = [ toml", "").contains("has a problem"));
    }

    #[test]
    fn a_list_line_has_the_shape_and_the_note() {
        assert_eq!(
            list_line("fan", TEAM, "from this repository"),
            "fan  2 steps, needs task  (from this repository)"
        );
    }

    #[test]
    fn a_plan_reads_as_sentences() {
        let t = plan_text(&json!({
            "name": "Fan",
            "panes": [
                {"step": "build", "branch": 1, "plugin": "claude", "worktree": "wf-{run}-1"},
                {"step": "judge", "branch": null, "plugin": null, "worktree": null}
            ],
            "memory": {"peak_bytes": 2147483648u64, "free_bytes": 4294967296u64},
            "problems": [{"severity": "error", "message": "codex isn't installed."}, {"severity": "warning", "message": "Shared folder."}],
            "can_run": false
        }));
        assert!(t.contains("It would open 2 panes:"), "{t}");
        assert!(t.contains("build #1: claude in a new worktree wf-{run}-1"), "{t}");
        assert!(t.contains("judge: no CLI ready"), "{t}");
        assert!(t.contains("about 2.0 GiB at its busiest, 4.0 GiB free"), "{t}");
        assert!(
            t.contains("Error: codex isn't installed.") && t.contains("Warning: Shared folder."),
            "{t}"
        );
        assert!(t.ends_with("It can't run yet.\n"), "{t}");
    }

    #[test]
    fn a_started_run_says_where_to_follow_it() {
        let t = started_text(&json!({"run": {"id": "12", "name": "Fan"}, "panes": [{}]}));
        assert!(t.starts_with("Started run 12 of Fan: 1 pane."), "{t}");
    }

    #[test]
    fn the_library_is_toml_files_by_name() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("b.toml"), TEAM).unwrap();
        std::fs::write(d.path().join("a.toml"), TEAM).unwrap();
        std::fs::write(d.path().join("notes.txt"), "x").unwrap();
        let names: Vec<String> = library_teams(d.path()).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["a", "b"]);
    }
}
