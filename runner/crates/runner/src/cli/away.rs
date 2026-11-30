//! `tmuxedo away [--json]`: the "While you were away" digest as a one-shot
//! print, from anywhere. The same data as the web's `/away` page and the
//! phone's panel (`GET /api/away`, the CLI token with scope `read`): a
//! group per kind of news (needs you, finished, failed), a line per
//! session with its files (`+2 ~1 −0`), turns and the agent's own line,
//! then scheduled runs and machines that could not be reached. Read only:
//! Mark seen is on the web and in the app.
//!
//! Everything the server answers is hostile until decoded here: a wrong
//! type drops the row, the lists are capped, and every text reaches the
//! terminal through [`safe`].

use super::tui::browse::safe;
use super::{api, api_error, load_cli_config, parse_args};
use serde_json::Value;

const HELP: &str = "tmuxedo away [--json]
  what happened while you were away: finished, waiting on you, failed (read only)
  --json        the answer as JSON";

/// The most cards printed per group (the server caps its own list too).
pub const CARDS_MAX: usize = 40;

const GROUPS: [(&str, &str, &str); 4] = [
    ("needs_you", "Needs you", "!"),
    ("finished", "Finished", "✓"),
    ("failed", "Failed", "✗"),
    ("working", "Still working", "…"),
];

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn text(v: &Value, max: usize) -> String {
    v.as_str()
        .map(|s| safe(s).chars().take(max).collect::<String>())
        .unwrap_or_default()
}

fn card_line(c: &Value, glyph: &str) -> Option<String> {
    c["machineId"].as_str()?;
    c["paneId"].as_str()?;
    let title = text(&c["title"], 60);
    let title = if title.trim().is_empty() {
        "Session".into()
    } else {
        title
    };
    let machine = text(&c["machineName"], 40);
    let mut parts = vec![if machine.is_empty() {
        title
    } else {
        format!("{title} on {machine}")
    }];
    if c["files"].is_object() {
        let n = |k: &str| c["files"][k].as_u64().unwrap_or(0).min(1_000_000);
        let marks: Vec<String> = [("+", n("added")), ("~", n("modified")), ("−", n("removed"))]
            .iter()
            .filter(|(_, n)| *n > 0)
            .map(|(s, n)| format!("{s}{n}"))
            .collect();
        if !marks.is_empty() {
            parts.push(marks.join(" "));
        }
    }
    if let Some(t) = c["turns"].as_u64().filter(|t| *t > 0) {
        parts.push(plural(t.min(1_000_000), "turn", "turns"));
    }
    if c["gone"] == Value::Bool(true) {
        parts.push("closed".into());
    }
    let mut out = format!("  {glyph} {}\n", parts.join(" · "));
    let line = text(&c["line"], 120);
    let line = if line.trim().is_empty() {
        text(&c["said"], 120)
    } else {
        line
    };
    if !line.trim().is_empty() {
        out.push_str(&format!("      \"{}\"\n", line.trim()));
    }
    Some(out)
}

/// The digest answer as lines, or the sentence for "nothing yet".
pub fn render(v: &Value) -> Result<String, String> {
    let d = &v["digest"];
    if !d.is_object() {
        return Err("Couldn't read the digest from the server.".into());
    }
    if !d["window"].is_object() {
        return Ok("Nothing to catch up on yet.\n".into());
    }
    let mut out = String::new();
    let mut any = false;
    for (key, label, glyph) in GROUPS {
        let cards: Vec<String> = d["groups"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|g| g["key"].as_str() == Some(key))
            .flat_map(|g| g["cards"].as_array().into_iter().flatten())
            .filter_map(|c| card_line(c, glyph))
            .take(CARDS_MAX)
            .collect();
        if cards.is_empty() {
            continue;
        }
        any = true;
        out.push_str(&format!("{label} ({})\n", cards.len()));
        cards.iter().for_each(|c| out.push_str(c));
    }
    let runs: Vec<String> = d["automation"]
        .as_array()
        .into_iter()
        .flatten()
        .take(CARDS_MAX)
        .filter_map(|a| {
            let title = text(&a["title"], 60);
            if title.is_empty() {
                return None;
            }
            let n = |k: &str| a[k].as_u64().unwrap_or(0).min(1_000_000);
            let mut p = vec![];
            if n("done") > 0 {
                p.push(format!("{} done", n("done")));
            }
            if n("failed") > 0 {
                p.push(format!("{} failed", n("failed")));
            }
            if n("missed") > 0 {
                p.push(format!("{} missed", n("missed")));
            }
            if n("active") > 0 {
                p.push(format!("{} running", n("active")));
            }
            Some(format!(
                "  {title}{}{}\n",
                if p.is_empty() { "" } else { " · " },
                p.join(", ")
            ))
        })
        .collect();
    if !runs.is_empty() {
        any = true;
        out.push_str(&format!("Scheduled runs ({})\n", runs.len()));
        runs.iter().for_each(|r| out.push_str(r));
    }
    let off: Vec<String> = d["unreachable"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|u| {
            let name = text(&u["name"], 40);
            (!name.is_empty()).then(|| {
                let s = u["sessions"].as_u64().unwrap_or(0).min(1_000_000);
                if s > 0 {
                    format!("{name} ({})", plural(s, "session", "sessions"))
                } else {
                    name
                }
            })
        })
        .collect();
    if !off.is_empty() {
        any = true;
        out.push_str(&format!("Couldn't reach: {}\n", off.join(", ")));
    }
    if !any {
        return Ok("Nothing new while you were away.\n".into());
    }
    if d["truncated"] == Value::Bool(true) {
        out.push_str("More happened than shown here; the web has the rest.\n");
    }
    Ok(out)
}

pub fn run(rest: &[String]) -> Result<(), String> {
    let a = parse_args(rest);
    if a.has("--help") {
        return Err(HELP.into());
    }
    let cfg = load_cli_config()?;
    let (code, v) = api(&cfg, "GET", "/api/away", None)?;
    match code {
        200 => {}
        401 => return Err("Sign in first: tmuxedo login".into()),
        _ => return Err(safe(&api_error(&v))),
    }
    if a.has("--json") {
        println!("{}", serde_json::to_string_pretty(&v["digest"]).unwrap_or_default());
        return Ok(());
    }
    print!("{}", render(&v)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn digest() -> Value {
        json!({"digest": {"window": {"from": "a", "until": "b"}, "hasNews": true, "truncated": false,
            "groups": [
              {"key": "failed", "cards": [{"machineId": "m", "paneId": "p3", "title": "deploy", "machineName": "box", "turns": 1, "line": "tests failed"}]},
              {"key": "needs_you", "cards": [{"machineId": "m", "paneId": "p1", "title": "api", "machineName": "box", "turns": 3, "asked": 1, "line": "Which branch?", "files": {"added": 2, "modified": 1, "removed": 0}}]},
              {"key": "finished", "cards": [
                {"machineId": "m", "paneId": "p2", "title": "build", "machineName": "laptop", "turns": 1, "said": "All done", "gone": true, "files": {"added": 0, "modified": 0, "removed": 0}},
                {"paneId": "x", "title": "no machine id"}]}
            ],
            "automation": [{"title": "Nightly tests", "done": 2, "failed": 1, "missed": 0, "active": 0}],
            "unreachable": [{"name": "old-box", "sessions": 2}]}})
    }

    #[test]
    fn groups_in_order_with_files_turns_and_the_agents_line() {
        let t = render(&digest()).unwrap();
        let want = "Needs you (1)\n  ! api on box · +2 ~1 · 3 turns\n      \"Which branch?\"\n\
Finished (1)\n  ✓ build on laptop · 1 turn · closed\n      \"All done\"\n\
Failed (1)\n  ✗ deploy on box · 1 turn\n      \"tests failed\"\n\
Scheduled runs (1)\n  Nightly tests · 2 done, 1 failed\n\
Couldn't reach: old-box (2 sessions)\n";
        assert_eq!(t, want);
    }

    #[test]
    fn no_window_and_no_news_say_so() {
        assert_eq!(
            render(&json!({"digest": {"window": null}})).unwrap(),
            "Nothing to catch up on yet.\n"
        );
        let d = json!({"digest": {"window": {"from": "a", "until": "b"}, "groups": [], "automation": [], "unreachable": []}});
        assert_eq!(render(&d).unwrap(), "Nothing new while you were away.\n");
    }

    #[test]
    fn hostile_answers_are_inert_or_refused() {
        let d = json!({"digest": {"window": {}, "truncated": true, "groups": [{"key": "finished", "cards": [
            {"machineId": "m", "paneId": "p", "title": "x\u{1b}[2Jy", "line": "a\u{7}b", "turns": "many"}, 7]}]}});
        let t = render(&d).unwrap();
        assert!(!t.contains('\u{1b}') && !t.contains('\u{7}'), "{t}");
        assert!(t.contains("Finished (1)"), "{t}");
        assert!(t.ends_with("More happened than shown here; the web has the rest.\n"));
        assert!(render(&json!({"nope": 1})).is_err());
    }
}
