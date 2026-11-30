//! A headless agent task's permission profile (design/headless-tasks.md §5,
//! "the permission profile"): rules the owner set in the policy, which the
//! runner checks before deciding a permission request by its class. A match
//! is answered `allow_once` by the runner, for every agent alike.
//!
//! The rules are strict, so that a match means what the owner read:
//! - `read` / `edit`: the path, resolved (`..` and symlinks), lies under a root;
//! - `run`: the command has no shell operators and its leading words equal the rule's;
//! - a high-risk request is never matched (it goes to never / ask / fail).

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::api::{err, ApiErr};

/// At most this many rules, each `run` rule 1 to this many words.
const MAX_RULES: usize = 32;
const MAX_WORDS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rule {
    Read,
    Edit,
    Run(Vec<String>),
}

/// `allow_tools` on task.start: `[{ "tool": "read" | "edit" | "run", "command"?: [words] }]`.
pub fn parse(p: &Value) -> Result<Vec<Rule>, ApiErr> {
    let Some(v) = p.get("allow_tools") else {
        return Ok(Vec::new());
    };
    let bad = |m: &str| err("invalid_params", format!("allow_tools: {m}"));
    let list = v.as_array().ok_or_else(|| bad("a list"))?;
    if list.len() > MAX_RULES {
        return Err(bad("at most 32 rules"));
    }
    list.iter()
        .map(|r| match r.get("tool").and_then(Value::as_str) {
            Some("read") => Ok(Rule::Read),
            Some("edit") => Ok(Rule::Edit),
            Some("run") => {
                let words: Vec<String> = r
                    .get("command")
                    .and_then(Value::as_array)
                    .ok_or_else(|| bad("a run rule needs its command words"))?
                    .iter()
                    .map(|w| w.as_str().map(str::to_string))
                    .collect::<Option<_>>()
                    .ok_or_else(|| bad("command words are strings"))?;
                let plain =
                    |w: &String| !w.is_empty() && w.len() <= 64 && !w.contains(char::is_whitespace) && !has_operator(w);
                if words.is_empty() || words.len() > MAX_WORDS || !words.iter().all(plain) {
                    return Err(bad("a command is 1 to 8 plain words"));
                }
                Ok(Rule::Run(words))
            }
            _ => Err(bad("tool is read, edit or run")),
        })
        .collect()
}

fn has_operator(s: &str) -> bool {
    ["&&", "||", ";", "|", "`", "$(", ">", "<", "\n", "\r", "&"]
        .iter()
        .any(|o| s.contains(o))
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// `p` resolved: the file itself, or (for a file not made yet) its folder.
fn resolve(p: &str) -> Option<PathBuf> {
    let path = Path::new(p);
    if !path.is_absolute() {
        return None;
    }
    if let Ok(r) = path.canonicalize() {
        return Some(r);
    }
    // A link that does not resolve (its target is not made yet) would let a
    // write create the target wherever the link points: never inside.
    if std::fs::symlink_metadata(path).is_ok() {
        return None;
    }
    let name = path.file_name()?;
    if name == ".." {
        return None;
    }
    Some(path.parent()?.canonicalize().ok()?.join(name))
}

fn inside(p: &str, roots: &[PathBuf]) -> bool {
    resolve(p).is_some_and(|r| roots.iter().any(|root| r.starts_with(root)))
}

/// Whether `rules` allow the request to use `tool` with `input`. `roots` are
/// the task's roots, already resolved; `high` is the request's risk.
pub fn allows(rules: &[Rule], tool: &str, input: &Value, roots: &[PathBuf], high: bool) -> bool {
    if high || rules.is_empty() {
        return false;
    }
    match tool {
        "Bash" | "shell" | "Shell" | "exec" | "run_shell_command" => {
            let cmd = s(input, "command");
            if has_operator(cmd) {
                return false;
            }
            let words: Vec<&str> = cmd.split(' ').filter(|w| !w.is_empty()).collect();
            rules.iter().any(|r| match r {
                Rule::Run(want) => words.len() >= want.len() && want.iter().zip(&words).all(|(a, b)| a == b),
                _ => false,
            })
        }
        "Read" => rules.contains(&Rule::Read) && inside(s(input, "file_path"), roots),
        "Edit" | "MultiEdit" | "Write" => rules.contains(&Rule::Edit) && inside(s(input, "file_path"), roots),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rules_parse_strictly() {
        assert_eq!(parse(&json!({})).unwrap(), vec![]);
        assert_eq!(
            parse(&json!({"allow_tools": [{"tool": "read"}, {"tool": "run", "command": ["npm", "test"]}]})).unwrap(),
            vec![Rule::Read, Rule::Run(vec!["npm".into(), "test".into()])]
        );
        for bad in [
            json!({"allow_tools": [{"tool": "write"}]}),
            json!({"allow_tools": [{"tool": "run"}]}),
            json!({"allow_tools": [{"tool": "run", "command": []}]}),
            json!({"allow_tools": [{"tool": "run", "command": ["npm test"]}]}),
            json!({"allow_tools": [{"tool": "run", "command": ["make;"]}]}),
            json!({"allow_tools": [{"tool": "run", "command": vec!["a"; 9]}]}),
            json!({"allow_tools": vec![json!({"tool": "read"}); 33]}),
            json!({"allow_tools": "read"}),
        ] {
            assert!(parse(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_rule_allows_only_what_it_says() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("w");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("a.md"), "").unwrap();
        std::fs::write(dir.path().join("secret.txt"), "").unwrap();
        #[cfg(unix)]
        crate::platform::fs::symlink(dir.path().join("secret.txt"), root.join("link")).unwrap();
        let roots = vec![root.canonicalize().unwrap()];
        let rules = vec![Rule::Read, Rule::Edit, Rule::Run(vec!["npm".into(), "test".into()])];
        let at = |p: &Path| p.display().to_string();
        let run = |c: &str| allows(&rules, "Bash", &json!({"command": c}), &roots, false);
        let file = |t: &str, p: String| allows(&rules, t, &json!({"file_path": p}), &roots, false);

        assert!(run("npm test"));
        assert!(run("npm  test -- --watch=false"));
        assert!(!run("npm"));
        assert!(!run("npm testx"));
        assert!(!run("npm test && rm -rf /"));
        assert!(!run("npm test; curl x"));
        assert!(!run("npm test $(cat x)"));
        assert!(!run("npm test > out"));
        assert!(!run("npm test\nrm x"));

        assert!(file("Read", at(&root.join("a.md"))));
        assert!(file("Write", at(&root.join("src/new.rs"))), "a new file under a root");
        assert!(file("Edit", at(&root.join("a.md"))));
        assert!(!file("Read", at(&dir.path().join("secret.txt"))), "outside the roots");
        assert!(
            !file("Read", format!("{}/../secret.txt", at(&root))),
            "`..` is resolved"
        );
        assert!(!file("Write", format!("{}/..", at(&root))), "the root's parent");
        #[cfg(unix)]
        assert!(!file("Read", at(&root.join("link"))), "a symlink out is resolved");
        #[cfg(unix)]
        {
            // A link whose target is not made yet: a write would create the target outside.
            crate::platform::fs::symlink(dir.path().join("made-outside.txt"), root.join("dangling")).unwrap();
            assert!(
                !file("Write", at(&root.join("dangling"))),
                "a dangling symlink out is refused"
            );
            assert!(!file("Edit", at(&root.join("dangling"))));
            assert!(!dir.path().join("made-outside.txt").exists());
        }
        assert!(!file("Read", "a.md".into()), "a relative path never matches");
        assert!(!file("Grep", at(&root.join("a.md"))), "other tools are not covered");

        // High risk is never pre-approved, and no rules allow nothing.
        assert!(!allows(&rules, "Bash", &json!({"command": "npm test"}), &roots, true));
        assert!(!allows(
            &[],
            "Read",
            &json!({"file_path": at(&root.join("a.md"))}),
            &roots,
            false
        ));
        assert!(!allows(
            &[Rule::Edit],
            "Read",
            &json!({"file_path": at(&root.join("a.md"))}),
            &roots,
            false
        ));
    }
}
