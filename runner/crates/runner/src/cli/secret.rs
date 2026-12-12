//! `tmuxedo secret …` (docs/design/secrets-and-env.md §4): use a secret
//! without seeing it.
//!
//! - `tmuxedo secret list` — the names this machine may use, and how.
//! - `tmuxedo secret exec NAME… -- cmd …` — run one allowed program with the
//!   values in its environment (the runner starts it; secrets/exec.rs).
//! - `tmuxedo secret exec --mcp <plugin>/<server> NAME… -- cmd …` — the same
//!   for an MCP server a plugin's generated config starts.
//! - `tmuxedo secret exec --drop NAME [--drop NAME2…] -- cmd …` — the same
//!   with a key handed to this pane or chat for a few minutes instead of a
//!   vault secret (docs/design/secret-drop.md §9.2, secrets/drop.rs).
//! - `tmuxedo secret drop NAME --to <pane|chat:ID> [--ttl 5m]` — give a key read
//!   from stdin to one pane or chat for a few minutes (cli/secret_drop.rs).
//! - `tmuxedo secret git-credential get` — git's credential helper protocol
//!   (the runner sets `credential.helper` in panes when a secret is bound to
//!   git hosts).
//! - `tmuxedo secret agent-env <plugin>` — `export` lines for an agent's own
//!   environment, read by that plugin's launch shim.
//! - `tmuxedo secret addon-env <file>` — the same for the variables an
//!   add-on maps to secrets (`addon-env.json` of a generated scope, names
//!   only; crate::addon_gen). The same Agent binding decides.

use super::call_local;
use serde_json::{json, Value};
use std::io::{BufRead, Write};

pub fn run(args: &[String]) -> i32 {
    let res = match args.first().map(String::as_str) {
        Some("list") => list(),
        Some("exec") => return exec(&args[1..]),
        Some("drop") => return super::secret_drop::run(&args[1..]),
        Some("git-credential") => git_credential(args.get(1).map(String::as_str).unwrap_or("")),
        // `--json`: an object of variable → value, for the Windows shim (no `eval` there).
        Some("agent-env") => {
            let (json, rest) = json_flag(&args[1..]);
            agent_env(rest, json)
        }
        Some("addon-env") => {
            let (json, rest) = json_flag(&args[1..]);
            addon_env(rest, json)
        }
        _ => Err("secret list | exec NAME… -- cmd | exec --drop NAME -- cmd | drop NAME --to <pane|chat:ID> [--ttl 5m] < key | git-credential get | agent-env <plugin> | addon-env <file>".into()),
    };
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("tmuxedo: {e}");
            1
        }
    }
}

/// `[--json] <arg>`: whether `--json` was given, and the argument.
fn json_flag(args: &[String]) -> (bool, &str) {
    let json = args.first().is_some_and(|a| a == "--json");
    let rest = args.get(usize::from(json)).map(String::as_str).unwrap_or("");
    (json, rest)
}

/// Print `vars` as one JSON object (only names the shell form would export).
fn print_json(vars: impl Iterator<Item = (String, String)>) {
    let ok = |k: &str| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let m: serde_json::Map<String, Value> = vars.filter(|(k, _)| ok(k)).map(|(k, v)| (k, json!(v))).collect();
    println!("{}", Value::Object(m));
}

fn result(v: Value) -> Result<Value, String> {
    match v.get("error") {
        Some(e) => Err(format!(
            "{}: {}",
            e["code"].as_str().unwrap_or("error"),
            e["message"].as_str().unwrap_or("")
        )),
        None => Ok(v["result"].clone()),
    }
}

/// `secret list`'s lines for the keys handed to this pane or chat (drops),
/// with the time each has left. Never a value: the runner sends none.
pub fn drop_lines(drops: &[Value]) -> Vec<String> {
    if drops.is_empty() {
        return vec![];
    }
    let mut out = vec!["Keys handed to you (use: tmuxedo secret exec --drop NAME -- <program> <args>):".to_string()];
    for d in drops {
        let left = crate::secrets::drop_note::left(std::time::Duration::from_secs(d["leftS"].as_u64().unwrap_or(0)));
        let uses = match d["uses"].as_str() {
            Some("once") => "once".to_string(),
            _ => format!("until expiry, used {}", d["used"].as_u64().unwrap_or(0)),
        };
        let progs: Vec<&str> = d["programs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let progs = if progs.is_empty() {
            "any program".to_string()
        } else {
            progs.join(", ")
        };
        out.push(format!(
            "  {:<24} {left} left, {uses}, {progs}, {} {}",
            d["name"].as_str().unwrap_or("?"),
            d["target"]["kind"].as_str().unwrap_or("?"),
            d["target"]["id"].as_str().unwrap_or("?"),
        ));
    }
    out
}

fn list() -> Result<(), String> {
    let r = result(call_local("secret.list", json!({}))?)?;
    let rows = r["secrets"].as_array().cloned().unwrap_or_default();
    let drops = r["drops"].as_array().cloned().unwrap_or_default();
    for l in drop_lines(&drops) {
        println!("{l}");
    }
    if rows.is_empty() {
        println!("No secrets are bound to this machine (Settings → Secrets).");
    } else if !drops.is_empty() {
        println!("Secrets bound to this machine:");
    }
    for s in rows {
        let uses: Vec<&str> = s["uses"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        println!("{:<24} {}", s["name"].as_str().unwrap_or("?"), uses.join("; "));
    }
    Ok(())
}

/// `[--mcp p/s] NAME… -- cmd …` or `--drop NAME… -- cmd …`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecArgs {
    /// Vault secret names.
    pub names: Vec<String>,
    /// Dropped keys (`--drop NAME`, repeatable).
    pub drops: Vec<String>,
    /// `--file`: the drops as `/dev/fd/N` (`@drop:NAME` in the arguments,
    /// `NAME_FILE` in the env) instead of `NAME` in the env.
    pub file: bool,
    pub argv: Vec<String>,
    /// The MCP server it is for.
    pub mcp: Option<(String, String)>,
}

const EXEC_USAGE: &str = "usage: tmuxedo secret exec NAME… -- command [args…]\n       tmuxedo secret exec --drop NAME [--drop NAME2…] [--file] -- command [args… @drop:NAME …]";

pub fn parse_exec(args: &[String]) -> Result<ExecArgs, String> {
    let Some(dd) = args.iter().position(|a| a == "--") else {
        return Err(EXEC_USAGE.into());
    };
    let mut names = vec![];
    let mut drops = vec![];
    let mut mcp = None;
    let mut file = false;
    let mut it = args[..dd].iter();
    while let Some(a) = it.next() {
        if a == "--mcp" {
            let v = it.next().ok_or("--mcp needs <plugin>/<server>")?;
            let (p, s) = v.split_once('/').ok_or("--mcp needs <plugin>/<server>")?;
            mcp = Some((p.to_string(), s.to_string()));
        } else if a == "--drop" {
            drops.push(it.next().ok_or("--drop needs the key's NAME")?.clone());
        } else if let Some(n) = a.strip_prefix("--drop=") {
            drops.push(n.to_string());
        } else if a == "--file" {
            // The pipe form (§9.3): the runner answers `unknown_field` if it has no `secret_drop_file`.
            file = true;
        } else if a.starts_with('-') {
            return Err(format!("unknown option {a}"));
        } else {
            names.push(a.clone());
        }
    }
    let argv = args[dd + 1..].to_vec();
    if !drops.is_empty() && !names.is_empty() {
        return Err("--drop and vault secret names do not mix in one call; run them separately".into());
    }
    if !drops.is_empty() && mcp.is_some() {
        return Err("--drop is not for --mcp".into());
    }
    if file && drops.is_empty() {
        return Err("--file is for dropped keys: --drop NAME --file".into());
    }
    if file && cfg!(windows) {
        return Err("--file is not supported on Windows; use the key from the environment".into());
    }
    if let Some(d) = drops.iter().find(|d| !tmuxedo_protocol::drop::valid_name(d)) {
        return Err(format!("--drop {d}: not a key name ([A-Z_][A-Z0-9_]*)"));
    }
    if (names.is_empty() && drops.is_empty()) || argv.is_empty() {
        return Err(EXEC_USAGE.into());
    }
    Ok(ExecArgs {
        names,
        drops,
        file,
        argv,
        mcp,
    })
}

/// The words for a failed `secret exec`: a runner from before drops answers
/// a `--drop` call as if no names were given.
pub fn exec_error(e: &str, drops: bool) -> String {
    if drops && e == crate::secrets::exec::OLD_RUNNER_ANSWER {
        return "this machine's runner does not support secret drops; update it".into();
    }
    // A runner with drops but without the file mode reads the request strictly.
    if drops && e == "unknown_field: unknown field: file" {
        return "this machine's runner does not support --file; update it, or use the key from the environment".into();
    }
    e.to_string()
}

fn exec(args: &[String]) -> i32 {
    let a = match parse_exec(args) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("tmuxedo: {e}");
            return 2;
        }
    };
    let drops = !a.drops.is_empty();
    let sock = crate::secrets::exec::socket_path(&super::socket_path());
    match crate::secrets::exec::client(
        &sock,
        if drops { &a.drops } else { &a.names },
        drops,
        a.file,
        &a.argv,
        a.mcp.as_ref().map(|(p, s)| (p.as_str(), s.as_str())),
    ) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("tmuxedo secret exec: {}", exec_error(&e, drops));
            126
        }
    }
}

/// git credential helper: answer `get` for the host git names; ignore
/// `store`/`erase` (the vault is the store).
fn git_credential(op: &str) -> Result<(), String> {
    if op != "get" {
        return Ok(());
    }
    let mut host = String::new();
    let mut protocol = String::new();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("host=") {
            host = v.to_string();
        } else if let Some(v) = line.strip_prefix("protocol=") {
            protocol = v.to_string();
        }
    }
    if protocol != "https" || host.is_empty() {
        return Ok(());
    }
    let host_only = host.split(':').next().unwrap_or("").to_string();
    // Not bound, offline or refused: say nothing, so git tries its next helper.
    let Ok(r) = result(call_local("secret.git_credential", json!({"host": host_only}))?) else {
        return Ok(());
    };
    let Some((_, v)) = r["values"].as_object().and_then(|m| m.iter().next()) else {
        return Ok(());
    };
    let user = if host_only.contains("gitlab") {
        "oauth2"
    } else {
        "x-access-token"
    };
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "username={user}\npassword={}\n", v.as_str().unwrap_or(""));
    Ok(())
}

/// `tmuxedo project-env [--shell]`: the project env for the current folder.
/// With `--shell`: lines for the cd hook to eval (export, unset, and the
/// names it set, kept in `__TMUXEDO_PROJECT_VARS` for the next change).
pub fn project_env(args: &[String]) -> Result<(), String> {
    let shell = args.iter().any(|a| a == "--shell");
    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let previous: Vec<String> = std::env::var("__TMUXEDO_PROJECT_VARS")
        .unwrap_or_default()
        .split_whitespace()
        .map(String::from)
        .collect();
    let r = result(call_local("project.env", json!({"cwd": cwd, "previous": previous}))?)?;
    let mut out = std::io::stdout().lock();
    if !shell {
        let _ = writeln!(out, "{}", serde_json::to_string_pretty(&r).unwrap_or_default());
        return Ok(());
    }
    let ok = |k: &str| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    for (k, v) in r["set"].as_object().into_iter().flatten() {
        if ok(k) {
            let _ = writeln!(out, "export {k}={}", crate::plugin::sh_quote(v.as_str().unwrap_or("")));
        }
    }
    for k in r["unset"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if ok(k) {
            let _ = writeln!(out, "unset {k}");
        }
    }
    let names: Vec<&str> = r["names"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|k| ok(k))
        .collect();
    let _ = writeln!(
        out,
        "__TMUXEDO_PROJECT_VARS={}",
        crate::plugin::sh_quote(&names.join(" "))
    );
    Ok(())
}

fn agent_env(plugin: &str, json: bool) -> Result<(), String> {
    if plugin.is_empty() {
        return Err("agent-env [--json] <plugin>".into());
    }
    let r = match result(call_local("secret.agent_env", json!({"plugin": plugin}))?) {
        Ok(r) => r,
        Err(e) => {
            // The agent starts anyway, without them (the plugin says so).
            eprintln!("tmuxedo: {e}");
            return Ok(());
        }
    };
    if json {
        let values = r["values"].as_object().cloned().unwrap_or_default();
        print_json(
            values
                .into_iter()
                .map(|(k, v)| (k, v.as_str().unwrap_or("").to_string())),
        );
        return Ok(());
    }
    let mut out = std::io::stdout().lock();
    for (k, v) in r["values"].as_object().into_iter().flatten() {
        if !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let _ = writeln!(out, "export {k}={}", crate::plugin::sh_quote(v.as_str().unwrap_or("")));
    }
    Ok(())
}

fn addon_env(file: &str, json: bool) -> Result<(), String> {
    if file.is_empty() {
        return Err("addon-env [--json] <file>".into());
    }
    let doc: Value = std::fs::read_to_string(file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .ok_or("addon-env: unreadable file")?;
    let plugin = doc["plugin"].as_str().unwrap_or("");
    let names = crate::addon_gen::addon_env_names(&doc);
    if plugin.is_empty() || names.is_empty() {
        return Ok(());
    }
    let r = match result(call_local(
        "secret.agent_env",
        json!({"plugin": plugin, "names": names}),
    )?) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("tmuxedo: {e}");
            return Ok(());
        }
    };
    if json {
        print_json(addon_values(&doc, &r["values"]).into_iter());
        return Ok(());
    }
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(addon_exports(&doc, &r["values"]).as_bytes());
    let _ = out.flush();
    Ok(())
}

/// Each variable whose secret came back, with its value; a missing one is
/// named on stderr (the agent starts without it).
pub fn addon_values(doc: &Value, values: &Value) -> Vec<(String, String)> {
    let mut out = vec![];
    for (var, secret) in doc["env"].as_object().into_iter().flatten() {
        let ok = |c: char| c.is_ascii_alphanumeric() || c == '_';
        if var.is_empty() || !var.chars().all(ok) {
            continue;
        }
        match secret.as_str().and_then(|n| values[n].as_str()) {
            Some(v) => out.push((var.clone(), v.to_string())),
            None => eprintln!("tmuxedo: {var} left out: its secret is not available to this agent"),
        }
    }
    out
}

/// `export VAR='value'` for each variable whose secret came back.
pub fn addon_exports(doc: &Value, values: &Value) -> String {
    addon_values(doc, values)
        .into_iter()
        .map(|(var, v)| format!("export {var}={}\n", crate::plugin::sh_quote(&v)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_list_shows_drops_with_the_time_left_proof_secret_drop_tell() {
        let rows = vec![
            json!({"name": "GITHUB_TOKEN", "target": {"kind": "pane", "id": "w1:p2"}, "uses": "once", "used": 0,
                   "programs": ["gh"], "expiresAt": 1, "leftS": 252, "use": "x"}),
            json!({"name": "NPM_TOKEN", "target": {"kind": "chat", "id": "abcdefgh12"}, "uses": "until_expiry",
                   "used": 2, "programs": [], "expiresAt": 1, "leftS": 40, "use": "x"}),
        ];
        let l = drop_lines(&rows);
        assert_eq!(l.len(), 3);
        assert!(l[0].contains("tmuxedo secret exec --drop NAME"), "{l:?}");
        assert!(
            l[1].contains("GITHUB_TOKEN") && l[1].contains("4 min 12 s left, once, gh, pane w1:p2"),
            "{l:?}"
        );
        assert!(
            l[2].contains("40 s left, until expiry, used 2, any program, chat abcdefgh12"),
            "{l:?}"
        );
        assert!(
            drop_lines(&[]).is_empty(),
            "an old runner sends no drops: nothing is printed"
        );
    }

    fn a(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn addon_exports_only_what_came_back() {
        let doc = json!({ "plugin": "claude", "env": { "A_TOKEN": "S1", "B_TOKEN": "S2", "bad name": "S1" } });
        let out = addon_exports(&doc, &json!({ "S1": "v'1" }));
        assert_eq!(out, "export A_TOKEN='v'\\''1'\n");
        assert_eq!(
            addon_values(&doc, &json!({ "S1": "v'1" })),
            [("A_TOKEN".to_string(), "v'1".to_string())]
        );
        assert_eq!(json_flag(&a("--json f")), (true, "f"));
        assert_eq!(json_flag(&a("f")), (false, "f"));
        assert_eq!(json_flag(&[]), (false, ""));
    }

    #[test]
    fn exec_arguments() {
        let e = parse_exec(&a("GH_TOKEN NPM -- gh api user")).unwrap();
        assert_eq!(
            (e.names, e.drops, e.argv, e.mcp),
            (a("GH_TOKEN NPM"), vec![], a("gh api user"), None)
        );
        let e = parse_exec(&a("--mcp claude/github GH_TOKEN -- npx server")).unwrap();
        assert_eq!(e.mcp, Some(("claude".into(), "github".into())));
        assert!(parse_exec(&a("GH_TOKEN gh")).is_err());
        assert!(parse_exec(&a("-- gh")).is_err());
        assert!(parse_exec(&a("X --")).is_err());
        assert!(parse_exec(&a("--mcp nope X -- y")).is_err());
        assert!(parse_exec(&a("--weird X -- y")).is_err());
    }

    // proof:secret-drop/use
    #[test]
    fn exec_drop_file_arguments_proof_secret_drop_use() {
        let e = parse_exec(&a("--drop SA_JSON --file -- gcloud auth --key-file=@drop:SA_JSON")).unwrap();
        assert!(e.file);
        assert_eq!(e.drops, a("SA_JSON"));
        assert_eq!(
            e.argv,
            a("gcloud auth --key-file=@drop:SA_JSON"),
            "the runner rewrites, not the CLI"
        );
        assert!(!parse_exec(&a("--drop SA_JSON -- x")).unwrap().file);
        if cfg!(windows) {
            assert!(parse_exec(&a("--drop A --file -- x")).unwrap_err().contains("Windows"));
        }
        // A runner with drops but no file mode refuses `file` by name: worded as "update it".
        let e = "unknown_field: unknown field: file";
        assert!(exec_error(e, true).contains("does not support --file; update it"));
        assert_eq!(exec_error(e, false), e);
    }

    // proof:secret-drop/use
    #[test]
    fn exec_drop_arguments_and_the_old_runner_answer() {
        let e = parse_exec(&a("--drop API_KEY --drop=OTHER -- curl -H x")).unwrap();
        assert_eq!(e.drops, a("API_KEY OTHER"));
        assert!(e.names.is_empty());
        assert_eq!(e.argv, a("curl -H x"));
        assert!(parse_exec(&a("--drop -- x")).is_err(), "-- is not a name");
        assert!(parse_exec(&a("--drop")).is_err());
        assert!(parse_exec(&a("--drop A GH_TOKEN -- x"))
            .unwrap_err()
            .contains("do not mix"));
        assert!(parse_exec(&a("--drop A --mcp p/s -- x")).is_err());
        assert!(parse_exec(&a("--drop lower -- x"))
            .unwrap_err()
            .contains("not a key name"));
        assert!(parse_exec(&a("A --file -- x"))
            .unwrap_err()
            .contains("--file is for dropped keys"));
        assert!(parse_exec(&a("--drop A --")).is_err());
        // An old runner's answer to `drops` is worded as "update it"; the vault path is untouched.
        let old = crate::secrets::exec::OLD_RUNNER_ANSWER;
        assert!(exec_error(old, true).contains("does not support secret drops; update it"));
        assert_eq!(exec_error(old, false), old);
        assert_eq!(
            exec_error("drop_expired: K expired 2 min ago; ask the owner for a new one", true),
            "drop_expired: K expired 2 min ago; ask the owner for a new one"
        );
    }
}
