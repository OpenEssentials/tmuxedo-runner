//! `tmuxedo automation`: your service accounts (headless tasks) from the
//! terminal, with the CLI's own `tmx_` token.
//!
//! - `tmuxedo automation [list] [--json]`: each account, on or off, tasks running.
//! - `tmuxedo automation show <id|name> [--json]`: its policy in plain words,
//!   its keys (thumbprint, added, last used) and its recent tasks.
//! - `tmuxedo automation stop <id|name> [--yes]`: the kill switch. Every token
//!   of the account ends and its running tasks are cancelled; asks first on a
//!   terminal.
//!
//! The server lets a personal token only read (`read` scope) and turn an
//! account off (`write`). Anything that widens what an account can do (turning
//! it back on, creating one, its policy, its keys) needs a browser session
//! with a fresh passkey, so those verbs print one line pointing at
//! Settings → Automation instead.
//!
//! Everything the server answers is decoded defensively: a wrong type drops
//! the field, and every text reaches the terminal through [`safe`].

use super::tui::browse::safe;
use super::{api, api_error, load_cli_config, parse_args, CliConfig};
use crate::config::http_base;
use serde_json::{json, Value};
use std::io::{BufRead, Write};

const HELP: &str = "tmuxedo automation [list] [--json]       your service accounts: on or off, tasks running
tmuxedo automation show <id|name> [--json] its policy, keys and recent tasks
tmuxedo automation stop <id|name> [--yes]  turn it off: ends its tokens, cancels running tasks
Turning one back on, creating one, its policy and its keys: Settings → Automation on the web.";

/// Most rows printed from any list the server sends.
const ROWS_MAX: usize = 50;

/// Verbs that need a browser session (and a fresh passkey) on the web.
const WEB_ONLY: &[(&str, &str)] = &[
    ("on", "Turning an account back on"),
    ("start", "Turning an account back on"),
    ("enable", "Turning an account back on"),
    ("create", "Creating a service account"),
    ("new", "Creating a service account"),
    ("policy", "Changing a policy"),
    ("keys", "Adding or revoking keys"),
    ("key", "Adding or revoking keys"),
];

#[derive(Debug, PartialEq)]
pub enum Cmd {
    List {
        json: bool,
    },
    Show {
        who: String,
        json: bool,
    },
    Stop {
        who: String,
        yes: bool,
    },
    /// A verb only the web does: what it is, and the account if one was named.
    Web {
        what: &'static str,
        who: Option<String>,
    },
    Help,
}

pub fn parse(rest: &[String]) -> Result<Cmd, String> {
    let a = parse_args(rest);
    if a.has("--help") || a.pos.first().map(String::as_str) == Some("help") {
        return Ok(Cmd::Help);
    }
    let json = a.has("--json");
    let who = || {
        a.pos
            .get(1)
            .cloned()
            .ok_or_else(|| format!("automation {}: name the account (its name or id)", a.pos[0]))
    };
    match a.pos.first().map(String::as_str) {
        None | Some("list" | "ls") => Ok(Cmd::List { json }),
        Some("show" | "get") => Ok(Cmd::Show { who: who()?, json }),
        Some("stop" | "off" | "disable") => Ok(Cmd::Stop {
            who: who()?,
            yes: a.has("--yes"),
        }),
        Some(v) => match WEB_ONLY.iter().find(|(k, _)| *k == v) {
            Some((_, what)) => Ok(Cmd::Web {
                what,
                who: a.pos.get(1).cloned(),
            }),
            None => Err(format!("automation: unknown verb {}\n{HELP}", safe(v))),
        },
    }
}

fn text(v: &Value, max: usize) -> String {
    v.as_str()
        .map(|s| safe(s).chars().take(max).collect::<String>())
        .unwrap_or_default()
}

/// An id from the server, kept only if it is id-shaped (it goes into a URL path).
fn id_of(v: &Value) -> Option<String> {
    v["id"]
        .as_str()
        .filter(|s| {
            !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
        .map(str::to_owned)
}

/// `2026-10-20T08:00:00.000Z` → `2026-10-20 08:00` (UTC); anything else → "".
fn when(v: &Value) -> String {
    let s = text(v, 40);
    match (s.get(..10), s.get(11..16)) {
        (Some(d), Some(t)) if s.as_bytes().get(10) == Some(&b'T') => format!("{d} {t}"),
        _ => String::new(),
    }
}

fn day(v: &Value) -> String {
    when(v).get(..10).unwrap_or("").to_string()
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn is_on(a: &Value) -> bool {
    a["disabledAt"].is_null()
}

fn running(a: &Value) -> u64 {
    a["runningTasks"].as_u64().unwrap_or(0).min(1_000_000)
}

pub fn settings_url(server: &str, id: Option<&str>) -> String {
    match id {
        Some(id) => format!("{}/settings/automation/{id}", http_base(server)),
        None => format!("{}/settings/automation", http_base(server)),
    }
}

/// The list as a table, or the sentence for none.
pub fn render_list(accounts: &[Value], server: &str) -> String {
    let rows: Vec<&Value> = accounts.iter().filter(|a| id_of(a).is_some()).take(ROWS_MAX).collect();
    if rows.is_empty() {
        return format!(
            "No service accounts yet. Create one in Settings → Automation: {}\n",
            settings_url(server, None)
        );
    }
    let mut out = format!("{:<24} {:<6} {:<8} ID\n", "NAME", "STATUS", "RUNNING");
    for a in rows {
        out.push_str(&format!(
            "{:<24} {:<6} {:<8} {}\n",
            text(&a["name"], 64),
            if is_on(a) { "on" } else { "off" },
            running(a),
            id_of(a).unwrap_or_default()
        ));
    }
    out
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .take(ROWS_MAX)
        .map(|s| text(s, 200))
        .filter(|s| !s.is_empty())
        .collect()
}

fn list_or(v: &Value, none: &str) -> String {
    let s = strings(v);
    if s.is_empty() {
        none.into()
    } else {
        s.join(", ")
    }
}

/// The policy in a few plain lines.
pub fn policy_lines(p: &Value) -> Vec<(String, String)> {
    if !p.is_object() {
        return vec![("Policy".into(), "none".into())];
    }
    let mode = match p["agentMode"].as_str() {
        Some("plan_first") => "plan first",
        Some("auto_edit") => "edits on its own",
        _ => "asks first",
    };
    let agents = strings(&p["agents"]);
    let actions: Vec<String> = strings(&p["actions"])
        .iter()
        .map(|a| a.strip_prefix("task.").unwrap_or(a).to_string())
        .collect();
    let l = &p["limits"];
    let mut limits = vec![];
    if let Some(n) = l["maxConcurrent"].as_u64() {
        limits.push(format!("{n} at once"));
    }
    if let Some(s) = l["maxDurationSec"].as_u64() {
        limits.push(if s % 60 == 0 {
            format!("{} min each", s / 60)
        } else {
            format!("{s} s each")
        });
    }
    if let Some(n) = l["tasksPerDay"].as_u64() {
        limits.push(format!("{n} a day"));
    }
    vec![
        (
            "Machines".into(),
            format!("labelled {}", list_or(&p["machineLabels"], "(none)")),
        ),
        (
            "May".into(),
            if actions.is_empty() {
                "nothing".into()
            } else {
                format!("{} tasks", actions.join(", "))
            },
        ),
        ("Programs".into(), list_or(&p["commands"], "none")),
        (
            "Agents".into(),
            if agents.is_empty() {
                "none".into()
            } else {
                format!("{} ({mode})", agents.join(", "))
            },
        ),
        ("Folders".into(), list_or(&p["roots"], "none")),
        (
            "Limits".into(),
            if limits.is_empty() {
                "none".into()
            } else {
                limits.join(" · ")
            },
        ),
    ]
}

/// One account with its activity, for `show`.
pub fn render_show(a: &Value, activity: &Value, server: &str) -> String {
    let id = id_of(a).unwrap_or_default();
    let mut out = format!(
        "{} · {} · {}\n",
        text(&a["name"], 64),
        if is_on(a) { "on" } else { "off" },
        match running(a) {
            0 => "no tasks running".to_string(),
            n => format!("{} running", plural(n, "task", "tasks")),
        }
    );
    out.push_str(&format!("id {id} · created {}\n", day(&a["createdAt"])));
    if !is_on(a) {
        out.push_str(&format!("Turned off {}\n", when(&a["disabledAt"])));
    }
    match a["policyVersion"].as_u64() {
        Some(v) => out.push_str(&format!("\nPolicy v{v}\n")),
        None => out.push_str("\nPolicy\n"),
    }
    for (k, v) in policy_lines(&a["policy"]) {
        out.push_str(&format!("  {k:<9} {v}\n"));
    }
    let keys: Vec<&Value> = a["keys"].as_array().into_iter().flatten().take(ROWS_MAX).collect();
    out.push_str("\nKeys\n");
    if keys.is_empty() {
        out.push_str("  none yet\n");
    }
    for k in keys {
        let mut when_s = format!("added {}", day(&k["createdAt"]));
        let last = day(&k["lastUsedAt"]);
        when_s.push_str(&if last.is_empty() {
            " · never used".to_string()
        } else {
            format!(" · last used {last}")
        });
        let revoked = day(&k["revokedAt"]);
        if !revoked.is_empty() {
            when_s.push_str(&format!(" · revoked {revoked}"));
        }
        out.push_str(&format!(
            "  {:<16} {:<6} {}  {when_s}\n",
            text(&k["name"], 64),
            text(&k["alg"], 8),
            text(&k["thumbprint"], 64)
        ));
    }
    let tasks: Vec<&Value> = activity["tasks"].as_array().into_iter().flatten().take(20).collect();
    out.push_str("\nRecent tasks\n");
    if tasks.is_empty() {
        out.push_str("  none yet\n");
    }
    for t in tasks {
        let machine = text(&t["machineName"], 40);
        let mut line = format!(
            "  {:<10} {:<8} {}",
            text(&t["status"], 16),
            text(&t["kind"], 8),
            when(&t["createdAt"])
        );
        if !machine.is_empty() {
            line.push_str(&format!(" on {machine}"));
        }
        let code = text(&t["reasonCode"], 40);
        if !code.is_empty() {
            line.push_str(&format!(" ({code})"));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out.push_str(&format!(
        "\nChange it on the web: {}\n",
        settings_url(server, Some(&id))
    ));
    out
}

/// What `stop` says once the account is off.
pub fn render_stopped(a: &Value, server: &str) -> String {
    let name = text(&a["name"], 64);
    let s = &a["stopped"];
    let cancelled = s["cancelled"].as_u64().unwrap_or(0).min(1_000_000);
    let unreachable = s["unreachable"].as_u64().unwrap_or(0).min(1_000_000);
    let mut out = format!("Stopped {name}: turned off, every token ended");
    out.push_str(&match cancelled {
        0 => ", no tasks were running".to_string(),
        n => format!(", {} cancelled", plural(n, "task", "tasks")),
    });
    out.push_str(".\n");
    if unreachable > 0 {
        out.push_str(&format!(
            "{} could not be reached to cancel; check those machines.\n",
            plural(unreachable, "task's machine", "tasks' machines")
        ));
    }
    out.push_str(&format!(
        "Turn it back on in Settings → Automation: {}\n",
        settings_url(server, id_of(a).as_deref())
    ));
    out
}

/// Ask before stopping? Err when it cannot ask and was not told to go ahead.
pub fn must_ask(tty: bool, yes: bool, name: &str) -> Result<bool, String> {
    match (yes, tty) {
        (true, _) => Ok(false),
        (false, true) => Ok(true),
        (false, false) => Err(format!("not a terminal: add --yes to stop {name} without asking")),
    }
}

/// The answer to a y/N prompt.
pub fn answered_yes(line: &str) -> bool {
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

fn check(code: u16, v: &Value) -> Result<(), String> {
    match code {
        200 => Ok(()),
        401 => Err("Sign in first: tmuxedo login".into()),
        403 if v["error"]["code"] == "insufficient_scope" => Err(format!(
            "{} Sign in again (tmuxedo login) for a token that can.",
            safe(&api_error(v))
        )),
        _ => Err(safe(&api_error(v))),
    }
}

fn accounts(cfg: &CliConfig) -> Result<Vec<Value>, String> {
    let (code, v) = api(cfg, "GET", "/api/service-accounts", None)?;
    check(code, &v)?;
    Ok(v["accounts"].as_array().cloned().unwrap_or_default())
}

/// An account by its id, else by its exact name.
pub fn resolve(list: &[Value], who: &str) -> Result<Value, String> {
    let by = |k: &str| {
        list.iter()
            .filter(|a| a[k].as_str() == Some(who) && id_of(a).is_some())
            .collect::<Vec<_>>()
    };
    let hits = match by("id").as_slice() {
        [one] => return Ok((*one).clone()),
        _ => by("name"),
    };
    match hits.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(format!(
            "no service account named {}; see `tmuxedo automation`",
            safe(who)
        )),
        _ => Err(format!("{} is ambiguous; use the id", safe(who))),
    }
}

fn stdin_tty() -> bool {
    // SAFETY: isatty only inspects the descriptors.
    unsafe { libc::isatty(0) == 1 && libc::isatty(2) == 1 }
}

pub fn run(rest: &[String]) -> Result<(), String> {
    let cmd = parse(rest)?;
    if cmd == Cmd::Help {
        println!("{HELP}");
        return Ok(());
    }
    let cfg = load_cli_config()?;
    match cmd {
        Cmd::Help => Ok(()),
        Cmd::List { json } => {
            let list = accounts(&cfg)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list).unwrap_or_default());
            } else {
                print!("{}", render_list(&list, &cfg.server));
            }
            Ok(())
        }
        Cmd::Show { who, json } => {
            let a = resolve(&accounts(&cfg)?, &who)?;
            let id = id_of(&a).unwrap_or_default();
            let (code, act) = api(&cfg, "GET", &format!("/api/service-accounts/{id}/activity"), None)?;
            check(code, &act)?;
            if json {
                let both = json!({ "account": a, "activity": act });
                println!("{}", serde_json::to_string_pretty(&both).unwrap_or_default());
            } else {
                print!("{}", render_show(&a, &act, &cfg.server));
            }
            Ok(())
        }
        Cmd::Stop { who, yes } => {
            let a = resolve(&accounts(&cfg)?, &who)?;
            let id = id_of(&a).unwrap_or_default();
            let name = text(&a["name"], 64);
            if !is_on(&a) {
                println!(
                    "{name} is already off. Turn it back on in Settings → Automation: {}",
                    settings_url(&cfg.server, Some(&id))
                );
                return Ok(());
            }
            if must_ask(stdin_tty(), yes, &name)? {
                let tasks = match running(&a) {
                    0 => String::new(),
                    n => format!(" and cancel its {}", plural(n, "running task", "running tasks")),
                };
                eprint!("Turn off {name}{tasks}? Its tokens stop working at once. [y/N] ");
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                std::io::stdin()
                    .lock()
                    .read_line(&mut line)
                    .map_err(|e| e.to_string())?;
                if !answered_yes(&line) {
                    eprintln!("Left on.");
                    return Ok(());
                }
            }
            let (code, v) = api(
                &cfg,
                "PATCH",
                &format!("/api/service-accounts/{id}"),
                Some(json!({ "disabled": true })),
            )?;
            check(code, &v)?;
            print!("{}", render_stopped(&v, &cfg.server));
            Ok(())
        }
        Cmd::Web { what, who } => {
            // Link the account's own page when it can be found; the list page otherwise.
            let id = who
                .and_then(|w| accounts(&cfg).ok().and_then(|l| resolve(&l, &w).ok()))
                .and_then(|a| id_of(&a));
            println!(
                "{what} needs the web (a browser session and your passkey): {}",
                settings_url(&cfg.server, id.as_deref())
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    fn acct() -> Value {
        json!({"id": "a1", "name": "nightly-build", "disabledAt": null, "createdAt": "2026-10-01T10:00:00.000Z",
            "policyVersion": 3, "runningTasks": 2,
            "policy": {"machineLabels": ["ci"], "actions": ["task.start", "task.read", "task.cancel"], "agents": ["claude"],
                "agentMode": "ask_first", "commands": ["/usr/bin/make"], "roots": ["/srv/work"],
                "limits": {"maxConcurrent": 2, "maxDurationSec": 3600, "tasksPerDay": 200}},
            "keys": [
                {"id": "k1", "name": "runner", "alg": "ES256", "thumbprint": "tp-one", "createdAt": "2026-10-01T10:00:00.000Z", "lastUsedAt": "2026-10-20T08:00:00.000Z", "revokedAt": null},
                {"id": "k2", "name": "old", "alg": "EdDSA", "thumbprint": "tp-two", "createdAt": "2026-09-01T10:00:00.000Z", "lastUsedAt": null, "revokedAt": "2026-09-10T00:00:00.000Z"}]})
    }

    #[test]
    fn verbs_parse() {
        assert_eq!(parse(&argv("")).unwrap(), Cmd::List { json: false });
        assert_eq!(parse(&argv("list --json")).unwrap(), Cmd::List { json: true });
        assert_eq!(
            parse(&argv("show ci --json")).unwrap(),
            Cmd::Show {
                who: "ci".into(),
                json: true
            }
        );
        assert_eq!(
            parse(&argv("stop --yes ci")).unwrap(),
            Cmd::Stop {
                who: "ci".into(),
                yes: true
            }
        );
        assert_eq!(
            parse(&argv("stop ci")).unwrap(),
            Cmd::Stop {
                who: "ci".into(),
                yes: false
            }
        );
        assert_eq!(
            parse(&argv("on ci")).unwrap(),
            Cmd::Web {
                what: "Turning an account back on",
                who: Some("ci".into())
            }
        );
        assert_eq!(
            parse(&argv("create")).unwrap(),
            Cmd::Web {
                what: "Creating a service account",
                who: None
            }
        );
        assert_eq!(parse(&argv("--help")).unwrap(), Cmd::Help);
        assert!(parse(&argv("stop")).unwrap_err().contains("name the account"));
        assert!(parse(&argv("frobnicate")).is_err());
    }

    #[test]
    fn list_is_a_table_and_empty_points_at_the_web() {
        let off =
            json!({"id": "a2", "name": "deploy-bot", "disabledAt": "2026-10-22T09:00:00.000Z", "runningTasks": 0});
        let t = render_list(&[acct(), off, json!({"name": "no id"})], "https://example.com/");
        let want = "NAME                     STATUS RUNNING  ID\n\
nightly-build            on     2        a1\n\
deploy-bot               off    0        a2\n";
        assert_eq!(t, want);
        assert_eq!(
            render_list(&[], "wss://example.com/gw"),
            "No service accounts yet. Create one in Settings → Automation: https://example.com/settings/automation\n"
        );
    }

    #[test]
    fn show_has_policy_keys_and_tasks() {
        let act = json!({"tasks": [
            {"id": "t1", "kind": "command", "status": "done", "machineName": "box", "createdAt": "2026-10-20T08:00:00.000Z"},
            {"id": "t2", "kind": "agent", "status": "refused", "machineName": null, "createdAt": "2026-10-20T09:30:00.000Z", "reasonCode": "cwd_not_allowed"}]});
        let t = render_show(&acct(), &act, "https://example.com");
        for want in [
            "nightly-build · on · 2 tasks running\n",
            "id a1 · created 2026-10-01\n",
            "Policy v3\n",
            "  Machines  labelled ci\n",
            "  May       start, read, cancel tasks\n",
            "  Programs  /usr/bin/make\n",
            "  Agents    claude (asks first)\n",
            "  Folders   /srv/work\n",
            "  Limits    2 at once · 60 min each · 200 a day\n",
            "  runner           ES256  tp-one  added 2026-10-01 · last used 2026-10-20\n",
            "  old              EdDSA  tp-two  added 2026-09-01 · never used · revoked 2026-09-10\n",
            "  done       command  2026-10-20 08:00 on box\n",
            "  refused    agent    2026-10-20 09:30 (cwd_not_allowed)\n",
            "Change it on the web: https://example.com/settings/automation/a1\n",
        ] {
            assert!(t.contains(want), "missing {want:?} in\n{t}");
        }
        let none = render_show(
            &json!({"id": "a3", "name": "x", "disabledAt": "2026-10-22T09:00:00.000Z"}),
            &json!({}),
            "https://example.com",
        );
        assert!(none.contains("x · off · no tasks running\n") && none.contains("Turned off 2026-10-22 09:00\n"));
        assert!(
            none.contains("  Policy    none\n") && none.matches("  none yet\n").count() == 2,
            "{none}"
        );
    }

    #[test]
    fn stopped_says_what_was_cancelled() {
        let v = json!({"id": "a1", "name": "nightly-build", "stopped": {"cancelled": 2, "unreachable": 1}});
        assert_eq!(
            render_stopped(&v, "https://example.com"),
            "Stopped nightly-build: turned off, every token ended, 2 tasks cancelled.\n\
1 task's machine could not be reached to cancel; check those machines.\n\
Turn it back on in Settings → Automation: https://example.com/settings/automation/a1\n"
        );
        let v = json!({"id": "a1", "name": "n", "stopped": {"cancelled": 0, "unreachable": 0}});
        assert!(render_stopped(&v, "https://example.com")
            .starts_with("Stopped n: turned off, every token ended, no tasks were running.\n"));
    }

    #[test]
    fn asking_and_resolving() {
        assert_eq!(must_ask(true, false, "x"), Ok(true));
        assert_eq!(must_ask(false, true, "x"), Ok(false));
        assert!(must_ask(false, false, "x").unwrap_err().contains("--yes"));
        assert!(answered_yes(" Y\n") && answered_yes("yes") && !answered_yes("") && !answered_yes("n"));
        let list = vec![
            acct(),
            json!({"id": "nightly-build", "name": "other"}),
            json!({"id": "a/../x", "name": "evil"}),
        ];
        assert_eq!(resolve(&list, "a1").unwrap()["name"], "nightly-build");
        // An id wins over a name that happens to equal it.
        assert_eq!(resolve(&list, "nightly-build").unwrap()["name"], "other");
        assert_eq!(resolve(&list, "other").unwrap()["id"], "nightly-build");
        assert!(resolve(&list, "evil").is_err(), "a path-shaped id is never used");
        assert!(resolve(&list, "nope").is_err());
    }

    #[test]
    fn hostile_answers_are_inert() {
        let a = json!({"id": "a1", "name": "x\u{1b}[2Jy", "disabledAt": null, "runningTasks": "many",
            "policy": {"commands": ["/bin/\u{7}sh", 5], "limits": "no"}, "keys": "none"});
        let t = render_show(
            &a,
            &json!({"tasks": [{"status": "done\u{1b}]52;c;x\u{7}"}]}),
            "https://example.com",
        );
        assert!(!t.contains('\u{1b}') && !t.contains('\u{7}'), "{t}");
        assert!(t.contains("no tasks running"));
        let l = render_list(&[a], "https://example.com");
        assert!(!l.contains('\u{1b}'));
    }
}
